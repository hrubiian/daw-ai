//! Bounded audio previews and gain-matched listening pairs from render jobs.
use crate::jobs::JobReport;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher, RandomState};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const FADE_SECONDS: f64 = 0.012;
const TARGET_PEAK_DBTP: f64 = -2.1;

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Meter {
    lufs: f64,
    true_peak_dbtp: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonMode {
    /// Enforce matching provenance (selection, dry/wet, tempo/meter, engine, assets)
    /// unless a single intentional `allowed_variable` is explicitly named.
    #[default]
    Controlled,
    /// Broad rewrite comparison: surfaces all mismatches without blocking preparation.
    Free,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AuditionPair {
    id: String,
    question: String,
    offset_seconds: f64,
    duration_seconds: f64,
    pub audio_a: PathBuf,
    pub audio_b: PathBuf,
    a_measured: Meter,
    b_measured: Meter,
    #[serde(default)]
    pub mode: ComparisonMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_variable: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provenance_notes: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Source {
    job_id: String,
    project_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_project_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_name: Option<String>,
    gain_db: f64,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    pair: AuditionPair,
    a: Source,
    b: Source,
}

#[derive(Clone, Copy, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Preference {
    A,
    B,
    Tie,
    Neither,
}

fn render_wav(report: &JobReport) -> Result<&Path> {
    ensure!(
        report.state == "completed",
        "render {} is not complete",
        report.id
    );
    let wav = report
        .artifacts
        .iter()
        .find(|path| path.file_name().is_some_and(|name| name == "audio.wav"))
        .context("render has no audio artifact")?;
    ensure!(
        fs::symlink_metadata(wav)?.is_file(),
        "render audio must be a regular file"
    );
    Ok(wav)
}

fn excerpt(path: &Path, offset: f64, duration: f64, limit: f64) -> Result<(Vec<f32>, u32)> {
    ensure!(
        offset.is_finite() && offset >= 0.0,
        "offset must be finite and nonnegative"
    );
    ensure!(
        (0.25..=limit).contains(&duration),
        "excerpt duration must be 0.25–{limit} seconds"
    );
    let mut wav = hound::WavReader::open(path).context("open render WAV")?;
    let spec = wav.spec();
    ensure!(
        spec.channels == 2
            && spec.sample_format == hound::SampleFormat::Float
            && spec.bits_per_sample == 32
            && spec.sample_rate == 44_100,
        "expected daw-ai's 44.1 kHz stereo float render"
    );
    let start = (offset * f64::from(spec.sample_rate)).round();
    let frames = (duration * f64::from(spec.sample_rate)).round() as u32;
    ensure!(
        start + f64::from(frames) <= f64::from(wav.duration()),
        "excerpt extends past the render"
    );
    wav.seek(start as u32)?;
    let samples: Vec<f32> = wav
        .samples::<f32>()
        .take(frames as usize * 2)
        .collect::<std::result::Result<_, _>>()?;
    ensure!(
        samples.len() == frames as usize * 2 && samples.iter().all(|s| s.is_finite()),
        "incomplete or invalid WAV samples"
    );
    Ok((samples, spec.sample_rate))
}

/// Small PCM audio block for clients that can receive audio from MCP (mono default).
pub fn preview(report: &JobReport, offset: f64, duration: f64) -> Result<Vec<u8>> {
    preview_with_channels(report, offset, duration, false)
}

/// Small PCM audio block with opt-in stereo (`stereo = false` preserves mono default).
pub fn preview_with_channels(
    report: &JobReport,
    offset: f64,
    duration: f64,
    stereo: bool,
) -> Result<Vec<u8>> {
    let (samples, rate) = excerpt(render_wav(report)?, offset, duration, 6.0)?;
    encode_preview(&samples, rate, stereo)
}

pub(crate) fn encode_preview(samples: &[f32], rate: u32, stereo: bool) -> Result<Vec<u8>> {
    let mut bytes = Cursor::new(Vec::new());
    let spec = hound::WavSpec {
        channels: if stereo { 2 } else { 1 },
        sample_rate: rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::new(&mut bytes, spec)?;
    let (frames, _) = samples.as_chunks::<2>();
    let pcm = |sample: f32| (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
    for &[left, right] in frames {
        if stereo {
            writer.write_sample(pcm(left))?;
            writer.write_sample(pcm(right))?;
        } else {
            writer.write_sample(pcm(left * 0.5 + right * 0.5))?;
        }
    }
    writer.finalize()?;
    Ok(bytes.into_inner())
}

fn measure(path: &Path) -> Result<Meter> {
    let output = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-nostats",
            "-filter_threads",
            "1",
            "-i",
        ])
        .arg(path)
        .args(["-af", "loudnorm=print_format=json", "-f", "null", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .context("install FFmpeg with the loudnorm filter to prepare audition pairs")?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(
        output.status.success(),
        "FFmpeg loudness measurement failed: {}",
        stderr.lines().last().unwrap_or("no diagnostic")
    );
    let (Some(start), Some(end)) = (stderr.rfind('{'), stderr.rfind('}')) else {
        anyhow::bail!("FFmpeg returned no loudness measurements");
    };
    let values: serde_json::Value = serde_json::from_str(
        stderr
            .get(start..=end)
            .context("invalid FFmpeg loudness report")?,
    )?;
    let value = |field: &str| -> Result<f64> {
        let number: f64 = values[field]
            .as_str()
            .with_context(|| format!("missing loudness field {field}"))?
            .parse()?;
        ensure!(
            number.is_finite(),
            "excerpt has no measurable loudness; choose a passage with audio"
        );
        Ok(number)
    };
    Ok(Meter {
        lufs: value("input_i")?,
        true_peak_dbtp: value("input_tp")?,
    })
}

fn fade(samples: &mut [f32], rate: u32) {
    let (stereo_frames, _) = samples.as_chunks_mut::<2>();
    let frames = stereo_frames.len();
    let fade_frames = (f64::from(rate) * FADE_SECONDS).round() as usize;
    for (frame, [left, right]) in stereo_frames.iter_mut().enumerate() {
        let gain = (frame.min(frames - 1 - frame) as f32 / fade_frames as f32).min(1.0);
        *left *= gain;
        *right *= gain;
    }
}

fn audition_root(base: &Path) -> Result<PathBuf> {
    let root = base.canonicalize()?.join("auditions");
    match fs::create_dir(&root) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    ensure!(
        fs::symlink_metadata(&root)?.is_dir(),
        "auditions must be a local directory"
    );
    Ok(root)
}

struct Staging(PathBuf);
impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Inspect provenance differences between two candidate renders without revealing
/// which candidate is assigned to A or B. Returns `(blocking_mismatches, notes)`.
pub fn check_comparison_provenance(
    a: &JobReport,
    b: &JobReport,
    mode: ComparisonMode,
    allowed_variable: Option<&str>,
) -> (Vec<String>, Vec<String>) {
    let mut blocking = Vec::new();
    let mut notes = Vec::new();
    let allowed = allowed_variable.map(|s| s.trim().to_ascii_lowercase());
    let allows = |var: &str| {
        mode == ComparisonMode::Free
            || allowed.as_deref().is_some_and(|v| v == var || (var == "dry_wet" && v == "dry"))
    };

    if a.dry != b.dry {
        let msg = "dry_wet: one render is dry and the other is wet".to_string();
        if allows("dry_wet") {
            notes.push(format!("intentional variable ({msg})"));
        } else {
            blocking.push(msg);
        }
    }

    match (&a.provenance, &b.provenance) {
        (Some(pa), Some(pb)) => {
            if pa.solo_tracks != pb.solo_tracks {
                let msg = "selection: solo track selections differ between candidates".to_string();
                if allows("selection") {
                    notes.push(format!("intentional variable ({msg})"));
                } else {
                    blocking.push(msg);
                }
            }
            if pa.tempo_signature_hash != pb.tempo_signature_hash {
                let msg = "tempo: BPM, meter, or tempo map differs between candidates".to_string();
                if allows("tempo") {
                    notes.push(format!("intentional variable ({msg})"));
                } else {
                    blocking.push(msg);
                }
            }
            if pa.engine_build != pb.engine_build {
                let msg = "engine_build: candidates were rendered with different engine builds".to_string();
                if allows("engine_build") {
                    notes.push(msg);
                } else {
                    blocking.push(msg);
                }
            }
            if pa.asset_manifest_coverage != pb.asset_manifest_coverage {
                let msg = "assets: asset manifest coverage differs between candidates".to_string();
                if allows("assets") {
                    notes.push(msg);
                } else {
                    blocking.push(msg);
                }
            }
        }
        _ => {
            notes.push("unknown: one or both renders predate provenance metadata".into());
        }
    }

    (blocking, notes)
}

pub fn prepare(
    base: &Path,
    a: JobReport,
    b: JobReport,
    offset: f64,
    duration: f64,
    question: String,
) -> Result<AuditionPair> {
    prepare_with_options(base, a, b, offset, duration, question, ComparisonMode::Controlled, None)
}

#[allow(clippy::too_many_arguments)]
pub fn prepare_with_options(
    base: &Path,
    mut a: JobReport,
    mut b: JobReport,
    offset: f64,
    duration: f64,
    question: String,
    mode: ComparisonMode,
    allowed_variable: Option<String>,
) -> Result<AuditionPair> {
    ensure!(a.id != b.id, "choose two different renders");
    ensure!(
        a.range == b.range && a.sample_rate == b.sample_rate && a.normalized == b.normalized,
        "render both candidates over the same bar range with matching settings"
    );
    let (blocking, provenance_notes) =
        check_comparison_provenance(&a, &b, mode, allowed_variable.as_deref());
    ensure!(
        blocking.is_empty(),
        "controlled comparison mismatch ({}); re-render with matching settings, pass allowed_variable (\"dry_wet\", \"tempo\", \"selection\", \"assets\"), or use mode=\"free\"",
        blocking.join("; ")
    );
    ensure!(
        (5.0..=30.0).contains(&duration),
        "audition pairs need 5–30 seconds"
    );
    ensure!(
        !question.trim().is_empty() && question.len() <= 1000,
        "provide a listening question of up to 1000 bytes"
    );
    let id = daw_io::session::operation_id();
    if RandomState::new().hash_one(&id) & 1 != 0 {
        std::mem::swap(&mut a, &mut b);
    }
    let (mut a_audio, rate) = excerpt(render_wav(&a)?, offset, duration, 30.0)?;
    let (mut b_audio, _) = excerpt(render_wav(&b)?, offset, duration, 30.0)?;
    fade(&mut a_audio, rate);
    fade(&mut b_audio, rate);

    let root = audition_root(base)?;
    let dir = root.join(&id);
    let temp = root.join(format!(".{id}"));
    fs::create_dir(&temp)?;
    let staging = Staging(temp);
    let a_path = staging.0.join("a.wav");
    let b_path = staging.0.join("b.wav");
    let write =
        |path: &Path, audio: &[f32]| daw_core::audio::engine::write_wav(path, audio, rate, 2);
    write(&a_path, &a_audio)?;
    write(&b_path, &b_audio)?;
    let a_input = measure(&a_path)?;
    let b_input = measure(&b_path)?;
    let safe_level = |m: &Meter| m.lufs + (TARGET_PEAK_DBTP - m.true_peak_dbtp).min(0.0);
    let target = safe_level(&a_input).min(safe_level(&b_input));
    let attenuate = |audio: &mut [f32], meter: &Meter| {
        let gain_db = (target - meter.lufs).min(0.0);
        let gain = 10f32.powf(gain_db as f32 / 20.0);
        for sample in audio {
            *sample *= gain;
        }
        gain_db
    };
    let a_gain = attenuate(&mut a_audio, &a_input);
    let b_gain = attenuate(&mut b_audio, &b_input);
    write(&a_path, &a_audio)?;
    write(&b_path, &b_audio)?;
    let a_measured = measure(&a_path)?;
    let b_measured = measure(&b_path)?;
    ensure!(
        (a_measured.lufs - b_measured.lufs).abs() <= 0.5,
        "could not match loudness within 0.5 LU using gain alone; choose another passage"
    );
    ensure!(
        [&a_measured, &b_measured]
            .iter()
            .all(|m| m.true_peak_dbtp <= -2.0),
        "audition exceeds the −2 dBTP ceiling"
    );

    let manifest = Manifest {
        pair: AuditionPair {
            id,
            question,
            offset_seconds: offset,
            duration_seconds: duration,
            audio_a: dir.join("a.wav"),
            audio_b: dir.join("b.wav"),
            a_measured,
            b_measured,
            mode,
            allowed_variable,
            provenance_notes,
        },
        a: Source {
            job_id: a.id,
            project_hash: a.project_hash,
            source_project_hash: a.provenance.as_ref().map(|p| p.source_project_hash.clone()),
            project_name: a.provenance.as_ref().map(|p| p.project_name.clone()),
            gain_db: a_gain,
        },
        b: Source {
            job_id: b.id,
            project_hash: b.project_hash,
            source_project_hash: b.provenance.as_ref().map(|p| p.source_project_hash.clone()),
            project_name: b.provenance.as_ref().map(|p| p.project_name.clone()),
            gain_db: b_gain,
        },
    };
    fs::write(
        staging.0.join("mapping.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    fs::rename(&staging.0, &dir)?;
    Ok(manifest.pair)
}

pub fn record_choice(
    base: &Path,
    id: &str,
    preference: Preference,
    reason: &str,
) -> Result<serde_json::Value> {
    ensure!(
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
        "invalid audition id"
    );
    ensure!(
        reason.len() <= 4000,
        "listener comment can contain up to 4000 bytes"
    );
    let dir = audition_root(base)?.join(id);
    ensure!(
        fs::symlink_metadata(&dir)?.is_dir(),
        "audition must be a local directory"
    );
    let manifest_path = dir.join("mapping.json");
    ensure!(
        fs::symlink_metadata(&manifest_path)?.is_file(),
        "invalid audition manifest"
    );
    let manifest: Manifest = serde_json::from_reader(File::open(manifest_path)?.take(64 * 1024))?;
    ensure!(
        manifest.pair.id == id,
        "audition manifest id does not match"
    );
    let result = serde_json::json!({"audition_id": id, "question": manifest.pair.question,
        "listener_preference": preference, "comment": reason, "a": manifest.a, "b": manifest.b});
    let path = dir.join(format!("choice-{}.json", daw_io::session::operation_id()));
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    output.write_all(&serde_json::to_vec_pretty(&result)?)?;
    output.sync_all()?;
    Ok(result)
}

/// Paginated read of `choice-*.json` (under `auditions/`) and `rating-*.json`
/// (under `renders/`) scoped strictly by explicit membership evidence: either
/// matching `project_hash`/`source_project_hash`, matching `project_name`, or
/// referencing one of `covered_render_ids`. Malformed entries are returned in
/// `errors` without hiding valid entries. Read-only and out of playback state.
pub fn list_feedback(
    base: &Path,
    project_hash: Option<&str>,
    project_name: Option<&str>,
    covered_render_ids: &[String],
    offset: usize,
    limit: usize,
) -> Result<serde_json::Value> {
    ensure!((1..=100).contains(&limit), "feedback limit must be 1–100");
    let has_scope = project_hash.is_some()
        || project_name.is_some()
        || !covered_render_ids.is_empty();
    ensure!(
        has_scope,
        "feedback query requires explicit membership scope (project_hash, project_name, or render_ids)"
    );

    let matches_scope = |val: &serde_json::Value| -> bool {
        if let Some(target_hash) = project_hash {
            let direct = val.get("project_hash").and_then(|v| v.as_str()) == Some(target_hash)
                || val.get("source_project_hash").and_then(|v| v.as_str()) == Some(target_hash);
            let pair = ["a", "b"].iter().any(|side| {
                val.get(*side).is_some_and(|s| {
                    s.get("project_hash").and_then(|v| v.as_str()) == Some(target_hash)
                        || s.get("source_project_hash").and_then(|v| v.as_str())
                            == Some(target_hash)
                })
            });
            if direct || pair {
                return true;
            }
        }
        if !covered_render_ids.is_empty() {
            let direct = val
                .get("job_id")
                .and_then(|v| v.as_str())
                .is_some_and(|id| covered_render_ids.iter().any(|c| c == id));
            let pair = ["a", "b"].iter().any(|side| {
                val.get(*side)
                    .and_then(|s| s.get("job_id"))
                    .and_then(|v| v.as_str())
                    .is_some_and(|id| covered_render_ids.iter().any(|c| c == id))
            });
            if direct || pair {
                return true;
            }
        }
        if let Some(target_name) = project_name {
            let direct = val.get("project_name").and_then(|v| v.as_str()) == Some(target_name);
            let pair = ["a", "b"].iter().any(|side| {
                val.get(*side)
                    .and_then(|s| s.get("project_name"))
                    .and_then(|v| v.as_str())
                    == Some(target_name)
            });
            if direct || pair {
                return true;
            }
        }
        false
    };

    let mut files: Vec<(String, &'static str, PathBuf)> = Vec::new();
    for (subdir, prefix, kind) in [
        ("auditions", "choice-", "choice"),
        ("renders", "rating-", "rating"),
    ] {
        let root = base.join(subdir);
        let Ok(dirs) = fs::read_dir(&root) else { continue };
        for dir_ent in dirs.flatten() {
            let Ok(ft) = dir_ent.file_type() else { continue };
            if !ft.is_dir() {
                continue;
            }
            let dir_name = dir_ent.file_name().to_string_lossy().into_owned();
            let Ok(inner) = fs::read_dir(dir_ent.path()) else { continue };
            for file_ent in inner.flatten() {
                let name = file_ent.file_name().to_string_lossy().into_owned();
                if name.starts_with(prefix) && name.ends_with(".json") {
                    let sort_key = format!("{kind}/{dir_name}/{name}");
                    files.push((sort_key, kind, file_ent.path()));
                }
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut matched_entries = Vec::new();
    let mut errors = Vec::new();
    for (sort_key, kind, path) in files {
        let mut raw = Vec::new();
        let read_res = File::open(&path)
            .and_then(|f| f.take(256 * 1024 + 1).read_to_end(&mut raw));
        match read_res {
            Err(e) => {
                errors.push(serde_json::json!({"id": sort_key, "error": e.to_string()}));
            }
            Ok(_) if raw.len() > 256 * 1024 => {
                errors.push(serde_json::json!({"id": sort_key, "error": "feedback file exceeds 256 KiB"}));
            }
            Ok(_) => match serde_json::from_slice::<serde_json::Value>(&raw) {
                Err(e) => {
                    errors.push(serde_json::json!({"id": sort_key, "error": format!("malformed JSON: {e}")}));
                }
                Ok(val) => {
                    if matches_scope(&val) {
                        matched_entries.push(serde_json::json!({
                            "id": sort_key,
                            "kind": kind,
                            "data": val,
                        }));
                    }
                }
            },
        }
    }

    let total = matched_entries.len();
    let page: Vec<_> = matched_entries.into_iter().skip(offset).take(limit).collect();
    let next = offset.saturating_add(limit);
    Ok(serde_json::json!({
        "entries": page,
        "errors": errors,
        "total_matched": total,
        "next_offset": (next < total).then_some(next),
        "note": "Each entry records one explicit listener response; do not generalize one vote into a global preference.",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loudness_pair_keeps_sources_and_records_a_listener_choice() {
        let temp = Staging(std::env::temp_dir().join(format!(
            "daw-audition-test-{}",
            daw_io::session::operation_id()
        )));
        fs::create_dir(&temp.0).unwrap();
        let make_report = |id: &str, amplitude| {
            let folder = temp.0.join(id);
            fs::create_dir(&folder).unwrap();
            let wav = folder.join("audio.wav");
            let mut samples = Vec::new();
            for frame in 0..(44_100 * 5) {
                let sample =
                    amplitude * (std::f32::consts::TAU * 440.0 * frame as f32 / 44_100.0).sin();
                samples.extend([sample, sample]);
            }
            daw_core::audio::engine::write_wav(&wav, &samples, 44_100, 2).unwrap();
            JobReport {
                id: id.into(),
                state: "completed".into(),
                progress: 100,
                project_hash: format!("hash-{id}"),
                session_revision: None,
                document_generation: None,
                engine_version: "test".into(),
                sample_rate: 44_100,
                normalized: false,
                dry: false,
                warmup: "test".into(),
                range: Some((0, 3)),
                artifacts: vec![wav],
                assets: Default::default(),
                analysis: None,
                error: None,
                retry_after_ms: None,
                provenance: None,
            }
        };
        let first = make_report("first", 0.1);
        let second = make_report("second", 0.4);
        let input = fs::read(&second.artifacts[0]).unwrap();
        let excerpt = preview(&first, 1.0, 3.0).unwrap();
        let wav = hound::WavReader::new(Cursor::new(excerpt)).unwrap();
        assert_eq!(wav.spec().channels, 1);
        assert_eq!(wav.duration(), 3 * 44_100);
        assert!(preview(&first, 4.0, 2.0).is_err());

        let pair = prepare(
            &temp.0,
            first,
            second.clone(),
            0.0,
            5.0,
            "Which take works?".into(),
        )
        .unwrap();
        assert!(pair.audio_a.is_file() && pair.audio_b.is_file());
        assert_eq!(fs::read(&second.artifacts[0]).unwrap(), input);
        assert!((pair.a_measured.lufs - pair.b_measured.lufs).abs() <= 0.5);
        let vote = record_choice(&temp.0, &pair.id, Preference::B, "Test fixture comment").unwrap();
        assert_eq!(vote["listener_preference"], "b");
        assert_eq!(vote["comment"], "Test fixture comment");
        let louder = if vote["a"]["job_id"] == "second" {
            "a"
        } else {
            "b"
        };
        assert!(vote[louder]["gain_db"].as_f64().unwrap() < -11.0);
        assert!(record_choice(&temp.0, "../escape", Preference::A, "").is_err());
    }

    #[test]
    fn controlled_mode_flags_mismatches_and_feedback_isolates_songs_and_malformed_files() {
        use crate::jobs::RenderProvenance;

        let dir = std::env::temp_dir().join(format!(
            "daw-g4-test-{}",
            daw_io::session::operation_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let make_report = |id: &str, name: &str, dry: bool, tempo_hash: &str, amp: f32| {
            let folder = dir.join("renders").join(id);
            fs::create_dir_all(&folder).unwrap();
            let wav = folder.join("audio.wav");
            let mut samples = Vec::new();
            for frame in 0..(44_100 * 5) {
                let s = amp * (std::f32::consts::TAU * 440.0 * frame as f32 / 44_100.0).sin();
                samples.extend([s, s]);
            }
            daw_core::audio::engine::write_wav(&wav, &samples, 44_100, 2).unwrap();
            JobReport {
                id: id.into(),
                state: "completed".into(),
                progress: 100,
                project_hash: format!("eff-{id}"),
                session_revision: Some(1),
                document_generation: Some(1),
                engine_version: "0.2.3".into(),
                sample_rate: 44_100,
                normalized: false,
                dry,
                warmup: "test".into(),
                range: Some((0, 3)),
                artifacts: vec![wav],
                assets: Default::default(),
                analysis: None,
                error: None,
                retry_after_ms: None,
                provenance: Some(RenderProvenance {
                    source_project_hash: format!("src-{name}"),
                    effective_render_hash: format!("eff-{id}"),
                    project_name: name.into(),
                    solo_tracks: None,
                    tempo_signature_hash: tempo_hash.into(),
                    engine_build: "daw-mcp-0.2.3".into(),
                    asset_manifest_coverage: "complete".into(),
                }),
            }
        };

        let alpha_wet = make_report("a1", "Alpha", false, "t120", 0.15);
        let alpha_dry = make_report("a2", "Alpha", true, "t120", 0.20);
        let alpha_fast = make_report("a3", "Alpha", false, "t140", 0.15);
        let beta_wet = make_report("b1", "Beta", false, "t120", 0.15);
        let beta_wet2 = make_report("b2", "Beta", false, "t120", 0.25);

        // Controlled mode rejects dry/wet mismatch unless allowed_variable="dry_wet".
        let err = prepare(&dir, alpha_wet.clone(), alpha_dry.clone(), 0.0, 5.0, "Q?".into()).unwrap_err();
        assert!(err.to_string().contains("dry_wet"), "{err}");

        // Naming allowed_variable="dry_wet" succeeds in controlled mode without revealing A/B!
        let pair_alpha = prepare_with_options(
            &dir,
            alpha_wet.clone(),
            alpha_dry.clone(),
            0.0,
            5.0,
            "Dry vs wet attack?".into(),
            ComparisonMode::Controlled,
            Some("dry_wet".into()),
        )
        .unwrap();
        assert!(pair_alpha.provenance_notes.iter().any(|n| n.contains("dry_wet")));
        // Prompt/AuditionPair JSON must never reveal job_id mapping before vote.
        let pair_json = serde_json::to_string(&pair_alpha).unwrap();
        assert!(!pair_json.contains("a1") && !pair_json.contains("a2"), "{pair_json}");

        // Free mode allows tempo mismatch and surfaces it in notes.
        let pair_free = prepare_with_options(
            &dir,
            alpha_wet.clone(),
            alpha_fast,
            0.0,
            5.0,
            "Broad tempo rewrite?".into(),
            ComparisonMode::Free,
            None,
        )
        .unwrap();
        assert_eq!(pair_free.mode, ComparisonMode::Free);
        assert!(pair_free.provenance_notes.iter().any(|n| n.contains("tempo")));

        // Record tie on Alpha and neither on Beta (sharing the same directory!).
        let pair_beta = prepare(&dir, beta_wet, beta_wet2, 0.0, 5.0, "Beta take?".into()).unwrap();
        record_choice(&dir, &pair_alpha.id, Preference::Tie, "Both punchy").unwrap();
        record_choice(&dir, &pair_beta.id, Preference::Neither, "Too dark").unwrap();
        // Add a rating for Alpha and a malformed choice file in the shared directory.
        fs::write(
            dir.join("renders/a1/rating-1.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "job_id": "a1",
                "project_hash": "eff-a1",
                "source_project_hash": "src-Alpha",
                "project_name": "Alpha",
                "score": 5,
                "comment": "Crisp low end"
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(dir.join("auditions").join(&pair_alpha.id).join("choice-bad.json"), b"{broken").unwrap();

        // Move directory to test moved-directory resilience.
        let moved = dir.with_extension("moved");
        fs::rename(&dir, &moved).unwrap();

        // Alpha query returns ONLY Alpha's 2 entries (choice + rating), isolates Beta, and reports the malformed file!
        let fb_alpha = list_feedback(&moved, Some("src-Alpha"), None, &[], 0, 1).unwrap();
        assert_eq!(fb_alpha["total_matched"], 2, "{fb_alpha}");
        assert_eq!(fb_alpha["entries"].as_array().unwrap().len(), 1);
        assert_eq!(fb_alpha["next_offset"], 1);
        assert_eq!(fb_alpha["errors"].as_array().unwrap().len(), 1);

        let fb_alpha_all = list_feedback(&moved, Some("src-Alpha"), None, &[], 0, 20).unwrap();
        let alpha_text = serde_json::to_string(&fb_alpha_all["entries"]).unwrap();
        assert!(alpha_text.contains("Both punchy") && alpha_text.contains("Crisp low end"));
        assert!(!alpha_text.contains("Too dark"), "Beta feedback leaked into Alpha: {alpha_text}");

        // Beta query returns ONLY Beta's entry (`neither`, "Too dark").
        let fb_beta = list_feedback(&moved, Some("src-Beta"), None, &[], 0, 20).unwrap();
        assert_eq!(fb_beta["total_matched"], 1);
        assert_eq!(fb_beta["entries"][0]["data"]["listener_preference"], "neither");
        assert_eq!(fb_beta["entries"][0]["data"]["comment"], "Too dark");

        // Unknown song sees 0 entries cleanly.
        let fb_none = list_feedback(&moved, Some("src-Gamma"), None, &[], 0, 20).unwrap();
        assert_eq!(fb_none["total_matched"], 0);
        assert!(fb_none["next_offset"].is_null());

        let _ = fs::remove_dir_all(&moved);
    }
}
