//! Bounded offline listening jobs with immutable revision-linked artifacts.
use crate::render_budget::{self, RenderBudget};
use daw_core::{
    project::{format, Project},
    render_control::RenderControl,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        atomic::Ordering,
        Arc, Condvar, Mutex, OnceLock,
    },
    time::Duration,
};
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderProvenance {
    /// Hash of the source project before dry/solo render transformations.
    pub source_project_hash: String,
    /// Hash of the effective project actually rendered (after dry/solo).
    pub effective_render_hash: String,
    /// Project title for human provenance and multi-song directory disambiguation.
    pub project_name: String,
    /// Track IDs explicitly soloed for this render (`None` = full mix).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solo_tracks: Option<Vec<String>>,
    /// Deterministic hash of `(bpm, time_signature, tempo_changes)`.
    pub tempo_signature_hash: String,
    /// Engine build identifier (`package-version`).
    pub engine_build: String,
    /// Asset manifest coverage (`"complete"`, `"empty"`, or `"unknown"`).
    pub asset_manifest_coverage: String,
}

impl RenderProvenance {
    pub fn build(
        source_project: &Project,
        effective_project: &Project,
        solo_tracks: Option<Vec<String>>,
    ) -> Result<Self, String> {
        let source_project_hash =
            format::project_revision(source_project).map_err(|e| e.to_string())?;
        let effective_render_hash =
            format::project_revision(effective_project).map_err(|e| e.to_string())?;
        let tempo_signature_hash = tempo_signature_digest(effective_project);
        Ok(Self {
            source_project_hash,
            effective_render_hash,
            project_name: source_project.project.name.clone(),
            solo_tracks,
            tempo_signature_hash,
            engine_build: format!("daw-mcp-{}", env!("CARGO_PKG_VERSION")),
            asset_manifest_coverage: "pending".into(),
        })
    }
}

fn tempo_signature_digest(project: &Project) -> String {
    let mut buf = Vec::with_capacity(16 + project.tempo_changes.len() * 13);
    buf.extend_from_slice(&project.project.bpm.to_bits().to_le_bytes());
    buf.extend_from_slice(&project.project.time_signature);
    for tp in &project.tempo_changes {
        buf.extend_from_slice(&tp.tick.to_le_bytes());
        buf.extend_from_slice(&tp.bpm.to_bits().to_le_bytes());
        buf.push(u8::from(tp.ramp));
    }
    format::digest(&buf)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobReport {
    pub id: String,
    pub state: String,
    pub progress: u32,
    pub project_hash: String,
    pub session_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_generation: Option<u64>,
    pub engine_version: String,
    pub sample_rate: u32,
    pub normalized: bool,
    #[serde(default)]
    pub dry: bool,
    pub warmup: String,
    pub range: Option<(u32, u32)>,
    pub artifacts: Vec<PathBuf>,
    pub assets: BTreeMap<String, String>,
    pub analysis: Option<serde_json::Value>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<RenderProvenance>,
}
struct Job {
    directory: PathBuf,
    report: JobReport,
    control: Arc<RenderControl>,
    /// True while `write_report` fsyncs the finalized report outside the `jobs` mutex.
    /// While `publishing` is true, `report.state` remains `"running"` so completion
    /// strictly follows durable publication and callers never observe a premature
    /// `"completed"` state or stall behind disk I/O.
    publishing: bool,
}
pub struct Jobs {
    jobs: Mutex<BTreeMap<String, Job>>,
    notify: Condvar,
    budget: Arc<RenderBudget>,
}
pub fn manager() -> &'static Jobs {
    static JOBS: OnceLock<Jobs> = OnceLock::new();
    JOBS.get_or_init(|| Jobs {
        jobs: Mutex::new(BTreeMap::new()),
        notify: Condvar::new(),
        budget: Arc::clone(render_budget::global()),
    })
}
// Publish reports atomically: interrupted writes leave the previous report readable.
fn write_report(directory: &Path, report: &JobReport) -> Result<(), String> {
    use std::io::Write;
    let temporary = directory.join(format!(".report-{}.tmp", daw_io::session::operation_id()));
    let result = (|| -> anyhow::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&serde_json::to_vec_pretty(report)?)?;
        file.sync_all()?;
        std::fs::rename(&temporary, directory.join("report.json"))?;
        std::fs::File::open(directory)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result.map_err(|e| e.to_string())
}

fn render_directory(base: &Path, id: &str) -> Result<PathBuf, String> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("invalid render id".into());
    }
    let root = base
        .join("renders")
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let directory = root.join(id).canonicalize().map_err(|e| e.to_string())?;
    if directory.parent() != Some(root.as_path()) {
        return Err("render directory escapes history".into());
    }
    Ok(directory)
}

fn bypass_effects(project: &mut Project) {
    use daw_core::project::ModDest;
    for track in &mut project.tracks {
        track.effects = Default::default();
        track.clap_fx.clear();
        track.modulators.retain(|modulator| matches!(modulator.dest, ModDest::Volume | ModDest::Pan));
    }
    project.returns.reverb.muted = true;
    project.returns.delay.muted = true;
}

impl Jobs {
    pub fn submit(
        &'static self,
        project: Project,
        revision: Option<u64>,
        base: PathBuf,
        sf2: PathBuf,
        range: Option<(u32, u32)>,
    ) -> Result<String, String> {
        self.submit_with_dry(project, revision, base, sf2, range, false)
    }

    pub fn submit_with_dry(
        &'static self,
        project: Project,
        revision: Option<u64>,
        base: PathBuf,
        sf2: PathBuf,
        range: Option<(u32, u32)>,
        dry: bool,
    ) -> Result<String, String> {
        self.submit_with_options(project, revision, None, base, sf2, range, dry)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit_with_options(
        &'static self,
        project: Project,
        revision: Option<u64>,
        document_generation: Option<u64>,
        base: PathBuf,
        sf2: PathBuf,
        range: Option<(u32, u32)>,
        dry: bool,
    ) -> Result<String, String> {
        let source_hash = format::project_revision(&project).map_err(|e| e.to_string())?;
        self.submit_with_provenance(
            project,
            source_hash,
            None,
            revision,
            document_generation,
            base,
            sf2,
            range,
            dry,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit_with_provenance(
        &'static self,
        mut project: Project,
        source_project_hash: String,
        solo_tracks: Option<Vec<String>>,
        revision: Option<u64>,
        document_generation: Option<u64>,
        base: PathBuf,
        sf2: PathBuf,
        range: Option<(u32, u32)>,
        dry: bool,
    ) -> Result<String, String> {
        project.validate().map_err(|e| e.to_string())?;
        if let Some((a, b)) = range {
            if a >= b {
                return Err("range requires start < end".into());
            }
        }
        if dry {
            bypass_effects(&mut project);
        }
        let hash = format::project_revision(&project).map_err(|e| e.to_string())?;
        let provenance = RenderProvenance {
            source_project_hash,
            effective_render_hash: hash.clone(),
            project_name: project.project.name.clone(),
            solo_tracks,
            tempo_signature_hash: tempo_signature_digest(&project),
            engine_build: format!("daw-mcp-{}", env!("CARGO_PKG_VERSION")),
            asset_manifest_coverage: "pending".into(),
        };
        let estimated_bytes = render_budget::estimate_render_bytes(&project, range, true);
        let permit = self.budget.try_acquire_bg_job(estimated_bytes)?;
        let id = daw_io::session::operation_id();
        let control = Arc::new(RenderControl::new(Duration::from_secs(300)));
        let report = JobReport {
            id: id.clone(),
            state: "running".into(),
            progress: 0,
            project_hash: hash,
            session_revision: revision,
            document_generation,
            engine_version: env!("CARGO_PKG_VERSION").into(),
            sample_rate: 44100,
            normalized: false,
            dry,
            warmup: "from song start; fixed 1024-frame blocks".into(),
            range,
            artifacts: vec![],
            assets: BTreeMap::new(),
            analysis: None,
            error: None,
            retry_after_ms: None,
            provenance: Some(provenance),
        };
        let directory = (|| -> Result<PathBuf, String> {
            let root = base.join("renders");
            std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
            let directory = root.join(&id);
            std::fs::create_dir(&directory).map_err(|e| e.to_string())?;
            let directory = directory.canonicalize().map_err(|e| e.to_string())?;
            write_report(&directory, &report)?;
            Ok(directory)
        })()?;
        {
            let mut jobs = self.jobs.lock().unwrap();
            if jobs.len() >= 32 {
                if let Some(key) = jobs
                    .iter()
                    .find(|(_, j)| !j.publishing && j.report.state != "running")
                    .map(|(k, _)| k.clone())
                {
                    jobs.remove(&key);
                }
            }
            jobs.insert(
                id.clone(),
                Job {
                    directory: directory.clone(),
                    report,
                    control: control.clone(),
                    publishing: false,
                },
            );
        }
        let job_id = id.clone();
        let budget = Arc::clone(&self.budget);
        std::thread::spawn(move || {
            let _permit = permit;
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> anyhow::Result<(Vec<PathBuf>, BTreeMap<String,String>, serde_json::Value)> {
                control.check()?;
                let runtime = format::resolve_assets(&project, &base, &std::env::current_dir()?);
                let assets = format::asset_fingerprints(&runtime, &sf2)?;
                let first_bar = range.map(|(start, _)| start).unwrap_or(0);
                let sr = 44_100u32;
                let dir = &directory;
                let wav = dir.join("audio.wav");
                let tmp_wav = dir.join(format!(".audio-{}.tmp", daw_io::session::operation_id()));
                struct TempCleanup(Option<PathBuf>);
                impl Drop for TempCleanup {
                    fn drop(&mut self) {
                        if let Some(path) = self.0.take() {
                            let _ = std::fs::remove_file(path);
                        }
                    }
                }
                let mut cleanup = TempCleanup(Some(tmp_wav.clone()));
                let tmp_file = std::fs::File::create(&tmp_wav)?;
                let mut writer = hound::WavWriter::new(
                    std::io::BufWriter::new(tmp_file),
                    hound::WavSpec {
                        channels: 2,
                        sample_rate: sr,
                        bits_per_sample: 32,
                        sample_format: hound::SampleFormat::Float,
                    },
                )?;
                let mut analyzer = crate::analysis::ChunkedAnalyzer::new(
                    sr,
                    runtime.project.bpm,
                    runtime.project.time_signature,
                    &runtime.tempo_changes,
                    first_bar,
                );
                let _clap_guard = render_budget::project_uses_clap(&runtime)
                    .then(|| budget.lock_clap());
                let rendered_sr = daw_core::audio::export::render_range_to_sink(
                    &runtime,
                    &sf2,
                    range,
                    &control,
                    |chunk| {
                        analyzer.push_interleaved(chunk);
                        for &sample in chunk {
                            writer.write_sample(sample)?;
                        }
                        Ok(())
                    },
                )?;
                drop(_clap_guard);
                anyhow::ensure!(rendered_sr == sr, "unexpected render sample rate {rendered_sr}");
                control.check()?;
                anyhow::ensure!(
                    assets == format::asset_fingerprints(&runtime, &sf2)?,
                    "assets changed during render; retry with stable inputs"
                );
                let analysis = serde_json::to_value(analyzer.finish())?;
                control.check()?;
                writer.finalize()?;
                std::fs::rename(&tmp_wav, &wav)?;
                cleanup.0 = None;
                let snapshot = dir.join("project.json");
                std::fs::write(&snapshot, serde_json::to_vec_pretty(&project)?)?;
                Ok((vec![wav, snapshot], assets, analysis))
            }));
            // Transition into the publishing phase and construct the final candidate
            // report under the mutex, then release the mutex before disk I/O + fsync.
            let candidate = {
                let mut jobs = self.jobs.lock().unwrap();
                let job = jobs.get_mut(&job_id).unwrap();
                job.publishing = true;
                let mut next = job.report.clone();
                match outcome {
                    Ok(Ok((artifacts, assets, analysis))) => {
                        next.state = "completed".into();
                        if let Some(prov) = next.provenance.as_mut() {
                            prov.asset_manifest_coverage = if assets.is_empty() {
                                "none".into()
                            } else {
                                "complete".into()
                            };
                        }
                        next.artifacts = artifacts;
                        next.assets = assets;
                        next.analysis = Some(analysis);
                        next.progress = 100;
                    }
                    result => {
                        next.state = if control.cancelled.load(Ordering::Relaxed) {
                            "cancelled"
                        } else {
                            "failed"
                        }
                        .into();
                        next.error = Some(match result {
                            Ok(Err(e)) => e.to_string(),
                            _ => "render worker panicked".into(),
                        });
                    }
                }
                next
            };
            // Durable publication happens completely outside `self.jobs`.
            let published = write_report(&directory, &candidate);
            {
                let mut jobs = self.jobs.lock().unwrap();
                let job = jobs.get_mut(&job_id).unwrap();
                job.publishing = false;
                match published {
                    Ok(()) => job.report = candidate,
                    Err(e) => {
                        job.report.error = Some(format!("report write failed: {e}"));
                        job.report.state = "failed".into();
                    }
                }
                self.notify.notify_all();
            }
            drop(_permit);
        });
        Ok(id)
    }
    pub fn status(&self, id: &str) -> Result<JobReport, String> {
        let jobs = self.jobs.lock().unwrap();
        let job = jobs.get(id).ok_or("unknown job")?;
        let mut report = job.report.clone();
        if report.state == "running" {
            report.progress = job.control.progress.load(Ordering::Relaxed).min(99);
        }
        Ok(report)
    }
    /// Read current-process state or a durable report scoped to this project directory.
    pub fn status_in(&self, base: &Path, id: &str) -> Result<JobReport, String> {
        self.status_in_wait(base, id, None)
    }

    /// Like [`Self::status_in`], but optionally waits up to `wait_seconds` (0–30s)
    /// for an active in-process job to finish durable publication. Never holds a
    /// project lock while waiting; returns progress plus `retry_after_ms` on timeout.
    pub fn status_in_wait(
        &self,
        base: &Path,
        id: &str,
        wait_seconds: Option<f64>,
    ) -> Result<JobReport, String> {
        const MAX_WAIT_SECONDS: f64 = 30.0;
        const TIMEOUT_RETRY_AFTER_MS: u64 = 500;
        let wait_dur = match wait_seconds {
            None => None,
            Some(secs) => {
                if !secs.is_finite() || !(0.0..=MAX_WAIT_SECONDS).contains(&secs) {
                    return Err(format!("wait_seconds must be finite and in 0–{MAX_WAIT_SECONDS}"));
                }
                (secs > 0.0).then(|| Duration::from_secs_f64(secs))
            }
        };
        let directory = render_directory(base, id)?;
        {
            let mut jobs = self.jobs.lock().unwrap();
            let deadline = wait_dur.map(|d| std::time::Instant::now() + d);
            loop {
                if let Some(job) = jobs.get(id).filter(|j| j.directory == directory) {
                    let in_flight = job.publishing || job.report.state == "running";
                    if !in_flight {
                        return Ok(job.report.clone());
                    }
                    if let Some(dl) = deadline {
                        let now = std::time::Instant::now();
                        if now < dl {
                            let remaining = dl.saturating_duration_since(now);
                            let (guard, _) = self.notify.wait_timeout(jobs, remaining).unwrap();
                            jobs = guard;
                            continue;
                        }
                        let mut report = job.report.clone();
                        report.progress = if job.publishing {
                            99
                        } else {
                            job.control.progress.load(Ordering::Relaxed).min(99)
                        };
                        report.retry_after_ms = Some(TIMEOUT_RETRY_AFTER_MS);
                        return Ok(report);
                    }
                    let mut report = job.report.clone();
                    report.progress = if job.publishing {
                        99
                    } else {
                        job.control.progress.load(Ordering::Relaxed).min(99)
                    };
                    return Ok(report);
                }
                break;
            }
        }
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(directory.join("report.json"))
            .map_err(|e| e.to_string())?
            .take(4 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() > 4 * 1024 * 1024 {
            return Err("render report exceeds 4 MiB".into());
        }
        let mut report: JobReport =
            serde_json::from_slice(&bytes).map_err(|e| format!("invalid render report: {e}"))?;
        if report.id != id {
            return Err("render report id does not match directory".into());
        }
        if report.state == "running" {
            report.state = "unavailable".into();
            report.error = Some("Job is not owned by this process; it may still run elsewhere or have been interrupted.".into());
        }
        // Stored absolute paths can be stale after moving a project. Never trust them for writes.
        for artifact in &mut report.artifacts {
            let name = artifact.file_name().ok_or("invalid artifact path")?;
            if name != "audio.wav" && name != "project.json" {
                return Err("unexpected render artifact".into());
            }
            *artifact = directory.join(name);
        }
        Ok(report)
    }
    /// Find an already-completed render in `base/renders/` matching the exact
    /// effective `project_hash`, `range`, `dry`, `sample_rate`, and current
    /// `expected_assets` fingerprints whose `audio.wav` artifact still exists.
    pub fn find_reusable_in(
        &self,
        base: &Path,
        project_hash: &str,
        range: Option<(u32, u32)>,
        dry: bool,
        expected_assets: &BTreeMap<String, String>,
    ) -> Option<JobReport> {
        // Check in-memory jobs first (fast path).
        {
            let jobs = self.jobs.lock().unwrap();
            for job in jobs.values() {
                if !job.publishing
                    && job.report.state == "completed"
                    && job.report.project_hash == project_hash
                    && job.report.range == range
                    && job.report.dry == dry
                    && !job.report.normalized
                    && &job.report.assets == expected_assets
                    && job.directory.join("audio.wav").is_file()
                {
                    return Some(job.report.clone());
                }
            }
        }
        // Fall back to durable reports on disk (survives restart).
        let entries = std::fs::read_dir(base.join("renders")).ok()?;
        let mut ids: Vec<String> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        ids.sort();
        for id in ids.into_iter().rev() {
            let Ok(report) = self.status_in(base, &id) else { continue };
            if report.state == "completed"
                && report.project_hash == project_hash
                && report.range == range
                && report.dry == dry
                && !report.normalized
                && &report.assets == expected_assets
                && report
                    .artifacts
                    .iter()
                    .any(|p| p.file_name().is_some_and(|n| n == "audio.wav") && p.is_file())
            {
                return Some(report);
            }
        }
        None
    }

    pub fn history(
        &self,
        base: &Path,
        offset: usize,
        limit: usize,
    ) -> Result<serde_json::Value, String> {
        if !(1..=100).contains(&limit) {
            return Err("history limit must be 1–100".into());
        }
        let entries = match std::fs::read_dir(base.join("renders")) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(serde_json::json!({"renders": [], "errors": [], "next_offset": null}))
            }
            Err(e) => return Err(e.to_string()),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                ids.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        ids.sort();
        let mut reports = Vec::new();
        let mut errors = Vec::new();
        for id in ids.iter().skip(offset).take(limit) {
            match self.status_in(base, id) {
                Ok(report) => reports.push(report),
                Err(error) => errors.push(serde_json::json!({"id": id, "error": error})),
            }
        }
        let next = offset.saturating_add(limit);
        Ok(
            serde_json::json!({"renders": reports, "errors": errors, "next_offset": (next < ids.len()).then_some(next)}),
        )
    }
    pub fn rate_in(
        &self,
        base: &Path,
        id: &str,
        score: u8,
        comment: &str,
    ) -> Result<PathBuf, String> {
        Self::rate_report(self.status_in(base, id)?, score, comment)
    }
    pub fn compare_in(&self, base: &Path, a: &str, b: &str) -> Result<serde_json::Value, String> {
        Self::compare_reports(self.status_in(base, a)?, self.status_in(base, b)?)
    }
    /// Store musician feedback alongside the immutable render, as a new event.
    pub fn rate(&self, id: &str, score: u8, comment: &str) -> Result<PathBuf, String> {
        Self::rate_report(self.status(id)?, score, comment)
    }
    fn rate_report(report: JobReport, score: u8, comment: &str) -> Result<PathBuf, String> {
        let id = &report.id;
        if !(1..=5).contains(&score) || comment.len() > 4000 {
            return Err("rating requires score 1–5 and at most 4000 comment bytes".into());
        }
        if report.state != "completed" {
            return Err("only completed renders can be rated".into());
        }
        let dir = report
            .artifacts
            .first()
            .and_then(|p| p.parent())
            .ok_or("render artifacts unavailable")?;
        let path = dir.join(format!("rating-{}.json", daw_io::session::operation_id()));
        let source_project_hash = report
            .provenance
            .as_ref()
            .map(|p| p.source_project_hash.clone());
        let project_name = report.provenance.as_ref().map(|p| p.project_name.clone());
        let value = serde_json::json!({
            "job_id": id,
            "project_hash": report.project_hash,
            "source_project_hash": source_project_hash,
            "project_name": project_name,
            "session_revision": report.session_revision,
            "score": score,
            "comment": comment,
        });
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&value).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        Ok(path)
    }
    pub fn compare(&self, a: &str, b: &str) -> Result<serde_json::Value, String> {
        Self::compare_reports(self.status(a)?, self.status(b)?)
    }
    fn compare_reports(a: JobReport, b: JobReport) -> Result<serde_json::Value, String> {
        if a.state != "completed" || b.state != "completed" {
            return Err("A/B comparison requires two completed renders".into());
        }
        if a.range != b.range || a.sample_rate != b.sample_rate || a.normalized != b.normalized {
            return Err("A/B render settings differ; render both with identical settings".into());
        }
        Ok(
            serde_json::json!({"a": a, "b": b, "guidance": "Audition the audio artifacts. Measurements describe differences, not musical quality."}),
        )
    }
    pub fn cancel(&self, id: &str) -> Result<String, String> {
        let jobs = self.jobs.lock().unwrap();
        let job = jobs.get(id).ok_or("unknown job")?;
        if job.report.state == "running" {
            job.control.cancel();
        } else {
            return Ok(format!(
                "job already {}; no running work to cancel",
                job.report.state
            ));
        }
        Ok("cancellation requested; native plugin calls must return before cancellation can complete".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_third_concurrent_render_is_refused_without_taking_a_slot() {
        let budget = RenderBudget::new(4, render_budget::DEFAULT_MAX_BYTES, 2, 2);
        let _p1 = budget.try_acquire_bg_job(render_budget::BASELINE_WORKER_BYTES).unwrap();
        let _p2 = budget.try_acquire_bg_job(render_budget::BASELINE_WORKER_BYTES).unwrap();
        let jobs: &'static Jobs = Box::leak(Box::new(Jobs {
            jobs: Mutex::new(BTreeMap::new()),
            notify: Condvar::new(),
            budget: Arc::clone(&budget),
        }));
        let base = std::env::temp_dir().join(format!("daw_jobs_busy_{}", std::process::id()));
        let err = jobs
            .submit(Project::default_project(), None, base, PathBuf::from("missing.sf2"), None)
            .unwrap_err();
        assert!(err.contains("render queue busy"), "{err}");
        assert_eq!(
            budget.snapshot().active_bg_jobs,
            2,
            "a refused job must not reserve a slot"
        );
        assert!(jobs.jobs.lock().unwrap().is_empty());
    }

    #[test]
    fn cancellation_is_not_a_failed_render() {
        let mut project = Project::default_project();
        project.tracks.clear();
        project.patterns.clear();
        project.arrangement.clear();
        let base =
            std::env::temp_dir().join(format!("daw-cancel-{}", daw_io::session::operation_id()));
        let id = manager()
            .submit(project, None, base.clone(), base.join("unused.sf2"), None)
            .unwrap();
        manager().cancel(&id).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let report = manager().status(&id).unwrap();
            if report.state != "running" {
                assert!(
                    matches!(report.state.as_str(), "cancelled" | "completed"),
                    "{} {:?}",
                    report.state,
                    report.error
                );
                assert!(manager().cancel(&id).unwrap().starts_with("job already"));
                let saved: JobReport = serde_json::from_slice(
                    &std::fs::read(base.join("renders").join(&id).join("report.json")).unwrap(),
                )
                .unwrap();
                assert_eq!(saved.state, report.state);
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        if base.exists() {
            std::fs::remove_dir_all(base).unwrap();
        }
    }
    #[test]
    fn render_artifacts_provenance_and_rating() {
        let mut project = Project::default_project();
        project.tracks.clear();
        project.patterns.clear();
        project.arrangement.clear();
        let base =
            std::env::temp_dir().join(format!("daw-jobs-{}", daw_io::session::operation_id()));
        let id = manager()
            .submit(
                project.clone(),
                Some(4),
                base.clone(),
                base.join("absent.sf2"),
                Some((0, 1)),
            )
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let report = loop {
            let report = manager().status(&id).unwrap();
            if report.state != "running" {
                break report;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(report.state, "completed", "{:?}", report.error);
        assert_eq!(
            report.project_hash,
            format::project_revision(&project).unwrap()
        );
        assert_eq!(report.session_revision, Some(4));
        assert!(report.artifacts.iter().all(|p| p.exists()));
        assert!(report.analysis.is_some());
        let rating = manager().rate(&id, 4, "Useful starting point").unwrap();
        assert!(rating.exists());
        assert!(manager().rate(&id, 6, "invalid").is_err());
        assert!(manager().compare(&id, &id).is_ok());
        // A fresh manager represents a restarted server; moved projects must keep working.
        let restarted = Jobs {
            jobs: Mutex::new(BTreeMap::new()),
            notify: Condvar::new(),
            budget: RenderBudget::new(4, render_budget::DEFAULT_MAX_BYTES, 2, 2),
        };
        let moved = base.with_extension("moved");
        std::fs::rename(&base, &moved).unwrap();
        let restored = restarted.status_in(&moved, &id).unwrap();
        assert_eq!(restored.project_hash, report.project_hash);
        assert!(restored
            .artifacts
            .iter()
            .all(|p| p.exists() && p.starts_with(&moved)));
        assert!(restarted
            .rate_in(&moved, &id, 5, "After restarting")
            .unwrap()
            .starts_with(&moved));
        assert!(restarted.compare_in(&moved, &id, &id).is_ok());
        assert!(restarted.status_in(&moved, "../escape").is_err());
        assert!(restarted.status_in(&base, &id).is_err());

        let root = moved.join("renders");
        std::fs::create_dir(root.join("bad")).unwrap();
        std::fs::write(root.join("bad/report.json"), b"{truncated").unwrap();
        let history = restarted.history(&moved, 0, 100).unwrap();
        assert_eq!(history["renders"].as_array().unwrap().len(), 1);
        assert_eq!(history["errors"].as_array().unwrap().len(), 1);
        let first = restarted.history(&moved, 0, 1).unwrap();
        assert_eq!(first["next_offset"], 1);
        assert!(restarted.history(&moved, 1, 1).unwrap()["next_offset"].is_null());
        assert!(restarted.history(&moved, 0, 101).is_err());

        let directory = root.join(&id);
        let mut saved = restored.clone();
        saved.state = "running".into();
        write_report(&directory, &saved).unwrap();
        assert_eq!(
            restarted.status_in(&moved, &id).unwrap().state,
            "unavailable"
        );
        assert!(restarted.rate_in(&moved, &id, 3, "").is_err());
        // Reads never rewrite another process's report.
        let disk: JobReport =
            serde_json::from_slice(&std::fs::read(directory.join("report.json")).unwrap()).unwrap();
        assert_eq!(disk.state, "running");
        saved.id = "wrong-id".into();
        write_report(&directory, &saved).unwrap();
        assert!(restarted
            .status_in(&moved, &id)
            .unwrap_err()
            .contains("id does not match"));
        std::fs::remove_dir_all(moved).unwrap();
    }

    #[test]
    fn two_concurrent_jobs_and_track_check_finish_with_zero_leaked_permits() {
        let dir = std::env::temp_dir().join(format!(
            "daw_jobs_concurrent_{}",
            daw_io::session::operation_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let song_path = dir.join("song.daw.json");
        let mut proj = Project::default_project();
        proj.tracks.clear();
        proj.patterns.clear();
        proj.arrangement.clear();
        proj.add_track(daw_core::project::TrackType::Audio);
        proj.add_track(daw_core::project::TrackType::Audio);
        daw_core::project::format::save(&proj, &song_path).unwrap();

        let budget = RenderBudget::new(4, render_budget::DEFAULT_MAX_BYTES, 2, 2);
        let jobs: &'static Jobs = Box::leak(Box::new(Jobs {
            jobs: Mutex::new(BTreeMap::new()),
            notify: Condvar::new(),
            budget: Arc::clone(&budget),
        }));
        let sf2 = dir.join("unused.sf2");
        let id1 = jobs
            .submit(proj.clone(), Some(1), dir.clone(), sf2.clone(), Some((0, 1)))
            .unwrap();
        let id2 = jobs
            .submit(proj.clone(), Some(2), dir.clone(), sf2.clone(), Some((0, 1)))
            .unwrap();

        let tools = crate::tools::DawTools::new(song_path);
        let check_out = tools.check_tracks(None, Some(0), Some(1)).unwrap();
        assert!(check_out.contains("\"tracks\""), "{check_out}");

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        for id in [&id1, &id2] {
            loop {
                let st = jobs.status(id).unwrap();
                if st.state != "running" {
                    assert_eq!(st.state, "completed", "{:?}", st.error);
                    break;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // Wait briefly for worker threads to finish dropping their permits.
        let permit_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while budget.snapshot().active_workers > 0
            && std::time::Instant::now() < permit_deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let after = budget.snapshot();
        assert_eq!(after.active_bg_jobs, 0);
        assert_eq!(after.active_workers, 0);
        assert_eq!(after.active_bytes, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_report_publication_marks_job_failed_and_releases_permits() {
        let dir = std::env::temp_dir().join(format!(
            "daw_jobs_pub_fail_{}",
            daw_io::session::operation_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let budget = RenderBudget::new(4, render_budget::DEFAULT_MAX_BYTES, 2, 2);
        let jobs: &'static Jobs = Box::leak(Box::new(Jobs {
            jobs: Mutex::new(BTreeMap::new()),
            notify: Condvar::new(),
            budget: Arc::clone(&budget),
        }));
        let mut proj = Project::default_project();
        proj.tracks.clear();
        proj.patterns.clear();
        proj.arrangement.clear();
        proj.add_track(daw_core::project::TrackType::Audio);
        // Force render failure (missing audio clip) AND remove directory so
        // `write_report` outside the mutex also fails cleanly.
        proj.audio_clips.push(daw_core::project::AudioClip {
            track: proj.tracks[0].id.clone(),
            path: dir.join("missing.wav").to_string_lossy().into_owned(),
            start_sec: 0.0,
            offset_sec: 0.0,
            len_sec: 1.0,
            gain: 1.0,
            ..Default::default()
        });
        let id = jobs
            .submit(proj, None, dir.clone(), dir.join("unused.sf2"), Some((0, 1)))
            .unwrap();
        let _ = std::fs::remove_dir_all(dir.join("renders").join(&id));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let st = jobs.status(&id).unwrap();
            if st.state != "running" {
                assert_eq!(st.state, "failed");
                assert!(st.error.is_some());
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        let permit_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while budget.snapshot().active_workers > 0 && std::time::Instant::now() < permit_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let snap = budget.snapshot();
        assert_eq!(snap.active_bg_jobs, 0);
        assert_eq!(snap.active_workers, 0);
        assert_eq!(snap.active_bytes, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn streaming_job_matches_batch_samples_and_analysis_and_leaves_no_partial_wav_on_failure() {
        let dir = std::env::temp_dir().join(format!(
            "daw_jobs_stream_{}",
            daw_io::session::operation_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let src_wav = dir.join("tone.wav");
        let sr = 44_100u32;
        {
            let mut w = hound::WavWriter::create(
                &src_wav,
                hound::WavSpec {
                    channels: 2,
                    sample_rate: sr,
                    bits_per_sample: 32,
                    sample_format: hound::SampleFormat::Float,
                },
            )
            .unwrap();
            for i in 0..sr as usize * 4 {
                let t = i as f32 / sr as f32;
                let l = (std::f32::consts::TAU * 330.0 * t).sin() * 0.35;
                let r = (std::f32::consts::TAU * 660.0 * t).cos() * 0.25;
                w.write_sample(l).unwrap();
                w.write_sample(r).unwrap();
            }
            w.finalize().unwrap();
        }
        let mut proj = Project::default_project();
        proj.tracks.clear();
        proj.patterns.clear();
        proj.arrangement.clear();
        proj.add_track(daw_core::project::TrackType::Audio);
        proj.tracks[0].instrument = daw_core::project::Instrument::AudioFile {
            path: src_wav.to_string_lossy().into_owned(),
        };

        let budget = RenderBudget::new(4, render_budget::DEFAULT_MAX_BYTES, 2, 2);
        let jobs: &'static Jobs = Box::leak(Box::new(Jobs {
            jobs: Mutex::new(BTreeMap::new()),
            notify: Condvar::new(),
            budget: Arc::clone(&budget),
        }));
        let sf2 = dir.join("unused.sf2");
        let id = jobs
            .submit(proj.clone(), Some(9), dir.clone(), sf2.clone(), Some((0, 2)))
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let report = loop {
            let st = jobs.status(&id).unwrap();
            if st.state != "running" {
                break st;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(report.state, "completed", "{:?}", report.error);

        // Exact sample match against batch render_range_samples.
        let (expected_samples, expected_sr) = daw_core::audio::export::render_range_samples(
            &proj,
            &sf2,
            false,
            Some((0, 2)),
            &Default::default(),
        )
        .unwrap();
        assert_eq!(expected_sr, sr);
        let wav_path = dir.join("renders").join(&id).join("audio.wav");
        let mut reader = hound::WavReader::open(&wav_path).unwrap();
        let actual_samples: Vec<f32> = reader.samples::<f32>().map(|s| s.unwrap()).collect();
        assert_eq!(actual_samples.len(), expected_samples.len());
        assert_eq!(actual_samples, expected_samples, "streamed WAV samples must match exactly");

        // Analysis report agrees within <= 0.01 dB.
        let (el, er): (Vec<f32>, Vec<f32>) = expected_samples
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[l, r]| (l, r))
            .unzip();
        let expected_analysis = crate::analysis::analyze_from_bar_with_timing(
            &el,
            &er,
            sr,
            proj.project.bpm,
            proj.project.time_signature,
            &proj.tempo_changes,
            0,
        );
        let got_analysis = report.analysis.as_ref().unwrap();
        assert!(
            (got_analysis["rms_db"].as_f64().unwrap() - f64::from(expected_analysis.rms_db)).abs()
                <= 0.01
        );
        assert!(
            (got_analysis["peak_db"].as_f64().unwrap() - f64::from(expected_analysis.peak_db))
                .abs()
                <= 0.01
        );
        // No leftover temp WAV files.
        for entry in std::fs::read_dir(dir.join("renders").join(&id)).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(".audio-"), "lingering temp file: {name}");
        }

        // Failure leaves no audio.wav and no .audio-*.tmp.
        let mut bad = proj.clone();
        bad.tracks[0].instrument = daw_core::project::Instrument::AudioFile {
            path: dir.join("nope.wav").to_string_lossy().into_owned(),
        };
        let fail_id = jobs
            .submit(bad, None, dir.clone(), sf2, Some((0, 2)))
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let st = jobs.status(&fail_id).unwrap();
            if st.state != "running" {
                assert_eq!(st.state, "failed");
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        let fail_dir = dir.join("renders").join(&fail_id);
        assert!(!fail_dir.join("audio.wav").exists(), "failed job must not publish audio.wav");
        for entry in std::fs::read_dir(&fail_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(".audio-"), "failed job leaked temp file: {name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_in_wait_returns_promptly_on_completion_and_reports_retry_on_timeout() {
        let dir = std::env::temp_dir().join(format!(
            "daw_jobs_wait_{}",
            daw_io::session::operation_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let budget = RenderBudget::new(4, render_budget::DEFAULT_MAX_BYTES, 2, 2);
        let jobs: &'static Jobs = Box::leak(Box::new(Jobs {
            jobs: Mutex::new(BTreeMap::new()),
            notify: Condvar::new(),
            budget: Arc::clone(&budget),
        }));
        let mut proj = Project::default_project();
        proj.tracks.clear();
        proj.patterns.clear();
        proj.arrangement.clear();
        proj.add_track(daw_core::project::TrackType::Audio);
        let id = jobs
            .submit_with_options(
                proj,
                Some(3),
                Some(7),
                dir.clone(),
                dir.join("unused.sf2"),
                Some((0, 1)),
                false,
            )
            .unwrap();

        // Invalid wait_seconds rejected immediately.
        assert!(jobs.status_in_wait(&dir, &id, Some(-1.0)).is_err());
        assert!(jobs.status_in_wait(&dir, &id, Some(31.0)).is_err());
        assert!(jobs.status_in_wait(&dir, &id, Some(f64::NAN)).is_err());

        // Bounded wait wakes up immediately upon durable completion.
        let report = jobs.status_in_wait(&dir, &id, Some(10.0)).unwrap();
        assert_eq!(report.state, "completed", "{:?}", report.error);
        assert_eq!(report.session_revision, Some(3));
        assert_eq!(report.document_generation, Some(7));
        assert!(report.retry_after_ms.is_none());

        // Simulate a still-running job to verify timeout returns progress + retry_after_ms.
        let fake_id = "timeout-test".to_string();
        let fake_dir = dir.join("renders").join(&fake_id);
        std::fs::create_dir_all(&fake_dir).unwrap();
        let fake_dir = fake_dir.canonicalize().unwrap();
        let control = Arc::new(RenderControl::new(Duration::from_secs(60)));
        control.progress.store(42, Ordering::Relaxed);
        let mut fake_report = report.clone();
        fake_report.id = fake_id.clone();
        fake_report.state = "running".into();
        fake_report.progress = 0;
        jobs.jobs.lock().unwrap().insert(
            fake_id.clone(),
            Job {
                directory: fake_dir,
                report: fake_report,
                control,
                publishing: false,
            },
        );
        let timed = jobs.status_in_wait(&dir, &fake_id, Some(0.05)).unwrap();
        assert_eq!(timed.state, "running");
        assert_eq!(timed.progress, 42);
        assert_eq!(timed.retry_after_ms, Some(500));

        // Zero wait returns immediately without retry_after_ms.
        let immediate = jobs.status_in_wait(&dir, &fake_id, Some(0.0)).unwrap();
        assert_eq!(immediate.state, "running");
        assert!(immediate.retry_after_ms.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
