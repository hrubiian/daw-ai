//! Per-track listening on an immutable snapshot of the open or saved song.

use crate::{analysis, audition, tools::DawTools};
use anyhow::{ensure, Context, Result};
use daw_core::audio::{export::render_track_samples, wav_duration_sec};
use daw_core::project::{format, Instrument, Project};
use daw_core::render_control::RenderControl;
use daw_core::sequencer::engine::arranged_track_patterns;
use serde::Serialize;
use std::{
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::Duration,
};

const QUIET_DBFS: f32 = -80.0;

struct Snapshot {
    project: Project,
    project_hash: String,
    session_revision: Option<u64>,
}

#[derive(Serialize)]
struct Review {
    project_hash: String,
    session_revision: Option<u64>,
    start_bar: u32,
    end_bar: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_duration_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actual_duration_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<bool>,
    tracks: Vec<TrackReview>,
}

#[derive(Serialize)]
struct TrackReview {
    track_id: String,
    name: String,
    saved_muted: bool,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    measurements: Option<Measurements>,
}

#[derive(Serialize)]
struct Measurements {
    duration_seconds: f64,
    peak_dbfs: f32,
    rms_dbfs: f32,
    near_full_scale_frames: usize,
    stereo_correlation: f32,
    bands_db: Vec<(&'static str, f32)>,
    stereo_bands_db: Vec<(&'static str, f32)>,
    bars: Vec<BarReview>,
}

#[derive(Serialize)]
struct BarReview {
    bar: u32,
    has_clip: bool,
    rms_dbfs: f32,
    quiet: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    change_from_previous_db: Option<f32>,
}

impl Snapshot {
    fn load(tools: &DawTools) -> Result<Self> {
        let (project, session_revision, directory) = if tools.store.live_socket.is_some() {
            let state = tools.store.inspect_live().map_err(anyhow::Error::msg)?;
            let dir = state
                .project_directory
                .context("live session has no project directory")?;
            (state.project, Some(state.revision), dir)
        } else {
            let project = tools.store.load().map_err(anyhow::Error::msg)?;
            let dir = tools
                .store
                .path
                .parent()
                .unwrap_or(Path::new("."))
                .to_owned();
            (project, None, dir)
        };
        let project_hash = format::project_revision(&project)?;
        let project = format::resolve_assets(&project, &directory, &std::env::current_dir()?);
        Ok(Self {
            project,
            project_hash,
            session_revision,
        })
    }

    fn track_index(&self, track_id: &str) -> Result<usize> {
        self.project
            .tracks
            .iter()
            .position(|track| track.id == track_id)
            .with_context(|| {
                format!("unknown track '{track_id}'; use project_summary for track IDs")
            })
    }

    fn report(self, (start_bar, end_bar): (u32, u32), tracks: Vec<TrackReview>) -> Result<String> {
        self.report_with_excerpt((start_bar, end_bar), tracks, None, None, None)
    }

    fn report_with_excerpt(
        self,
        (start_bar, end_bar): (u32, u32),
        tracks: Vec<TrackReview>,
        requested_duration_seconds: Option<f64>,
        actual_duration_seconds: Option<f64>,
        truncated: Option<bool>,
    ) -> Result<String> {
        Ok(serde_json::to_string(&Review {
            project_hash: self.project_hash,
            session_revision: self.session_revision,
            start_bar,
            end_bar,
            requested_duration_seconds,
            actual_duration_seconds,
            truncated,
            tracks,
        })?)
    }
}

fn pattern_has_events(pat: &daw_core::project::Pattern) -> bool {
    match pat {
        daw_core::project::Pattern::Step(sp) => sp.rows.iter().any(|r| r.steps.iter().any(|&v| v > 0)),
        daw_core::project::Pattern::PianoRoll(pr) => !pr.notes.is_empty(),
    }
}

/// Half-open intervals on `track`: pattern placements in ticks and audio intervals in seconds.
struct TrackIntervals {
    pattern_ticks: Vec<(u32, u32)>,
    audio_secs: Vec<(f64, f64)>,
    loop_playable: bool,
}

fn clip_spans(project: &Project, index: usize) -> TrackIntervals {
    let track = &project.tracks[index];
    let pattern_ticks: Vec<(u32, u32)> = arranged_track_patterns(project, &track.id)
        .into_iter()
        .filter(|clip| clip.gain > 0.0 && clip.end > clip.start && pattern_has_events(clip.pattern))
        .map(|clip| (clip.start, clip.end))
        .collect();
    let mut audio_secs: Vec<(f64, f64)> = project
        .audio_clips
        .iter()
        .filter(|clip| clip.track == track.id && clip.gain > 0.0 && clip.len_sec > 0.0)
        .map(|clip| (clip.start_sec.max(0.0), clip.start_sec.max(0.0) + clip.len_sec))
        .collect();
    if let Instrument::AudioFile { path } = &track.instrument {
        if !path.is_empty() {
            if let Ok(seconds) = wav_duration_sec(Path::new(path)) {
                if seconds > 0.0 {
                    audio_secs.push((0.0, seconds));
                }
            }
        }
    }
    let loop_playable = project.arrangement.is_empty()
        && track
            .patterns
            .first()
            .and_then(|pid| project.patterns.iter().find(|p| p.id() == pid))
            .is_some_and(pattern_has_events);
    TrackIntervals {
        pattern_ticks,
        audio_secs,
        loop_playable,
    }
}

impl TrackIntervals {
    fn covers_bar(&self, project: &Project, bar: u32) -> bool {
        if self.loop_playable {
            return true;
        }
        let tpb = project.ticks_per_bar();
        let bar_lo_tick = bar.saturating_mul(tpb);
        let bar_hi_tick = bar.saturating_add(1).saturating_mul(tpb);
        if self
            .pattern_ticks
            .iter()
            .any(|&(lo, hi)| lo < bar_hi_tick && hi > bar_lo_tick)
        {
            return true;
        }
        if !self.audio_secs.is_empty() {
            let bar_lo_sec = daw_core::musical_time::tick_to_seconds(
                project.project.bpm,
                &project.tempo_changes,
                bar_lo_tick,
            );
            let bar_hi_sec = daw_core::musical_time::tick_to_seconds(
                project.project.bpm,
                &project.tempo_changes,
                bar_hi_tick,
            );
            if self
                .audio_secs
                .iter()
                .any(|&(lo, hi)| lo < bar_hi_sec && hi > bar_lo_sec)
            {
                return true;
            }
        }
        false
    }
}

fn measure(
    project: &Project,
    index: usize,
    samples: &[f32],
    rate: u32,
    start_bar: u32,
) -> Result<Measurements> {
    ensure!(
        samples.iter().all(|sample| sample.is_finite()),
        "render produced non-finite audio"
    );
    let report = analysis::analyze_interleaved_from_bar_with_timing(
        samples,
        rate,
        project.project.bpm,
        project.project.time_signature,
        &project.tempo_changes,
        start_bar,
    );
    let spans = clip_spans(project, index);
    let mut previous = None;
    let bars = report
        .bar_rms_db
        .into_iter()
        .map(|(bar_one_based, rms_dbfs)| {
            let bar = bar_one_based - 1;
            let quiet = rms_dbfs < QUIET_DBFS;
            let change_from_previous_db = previous.filter(|_| !quiet).map(|last| rms_dbfs - last);
            previous = (!quiet).then_some(rms_dbfs);
            let has_clip = spans.covers_bar(project, bar);
            BarReview {
                bar,
                has_clip,
                rms_dbfs,
                quiet,
                change_from_previous_db,
            }
        })
        .collect();
    Ok(Measurements {
        duration_seconds: report.duration_sec,
        peak_dbfs: report.peak_db,
        rms_dbfs: report.rms_db,
        near_full_scale_frames: report.clipped_samples,
        stereo_correlation: report.stereo_correlation,
        bands_db: report.bands,
        stereo_bands_db: report.stereo_bands,
        bars,
    })
}

impl TrackReview {
    fn new(project: &Project, index: usize) -> Self {
        let track = &project.tracks[index];
        Self {
            track_id: track.id.clone(),
            name: track.name.clone(),
            saved_muted: track.muted,
            status: "muted",
            error: None,
            measurements: None,
        }
    }

    fn measured(&mut self, measurements: Measurements) {
        self.status = if measurements.bars.iter().all(|bar| bar.quiet) {
            "quiet"
        } else {
            "audible"
        };
        self.measurements = Some(measurements);
    }
}

impl DawTools {
    pub fn check_tracks(
        &self,
        track_ids: Option<Vec<String>>,
        start_bar: Option<u32>,
        end_bar: Option<u32>,
    ) -> Result<String, String> {
        (|| -> Result<_> {
            let start = start_bar.unwrap_or(0);
            let end = end_bar.unwrap_or_else(|| start.saturating_add(8));
            ensure!(
                start < end && end - start <= 32,
                "check range must span 1–32 bars"
            );
            let snapshot = Snapshot::load(self)?;
            let selected = match track_ids {
                Some(ids) => {
                    ensure!(
                        !ids.is_empty(),
                        "provide a track ID or omit track_ids to check all tracks"
                    );
                    let mut selected = ids
                        .iter()
                        .map(|id| snapshot.track_index(id))
                        .collect::<Result<Vec<_>>>()?;
                    selected.sort_unstable();
                    selected.dedup();
                    selected
                }
                None => (0..snapshot.project.tracks.len()).collect(),
            };
            let control = RenderControl::new(Duration::from_secs(60));
            let mut tracks: Vec<TrackReview> = selected
                .iter()
                .map(|&index| TrackReview::new(&snapshot.project, index))
                .collect();
            let mut par_jobs = Vec::new();
            let mut clap_jobs = Vec::new();
            for (slot, &index) in selected.iter().enumerate() {
                if tracks[slot].saved_muted {
                    continue;
                }
                let tr = &snapshot.project.tracks[index];
                if matches!(tr.instrument, Instrument::Clap(_)) || !tr.clap_fx.is_empty() {
                    clap_jobs.push((slot, index));
                } else {
                    par_jobs.push((slot, index));
                }
            }

            let eval_track = |index: usize| {
                render_track_samples(
                    &snapshot.project,
                    &self.sf2_path,
                    index,
                    (start, end),
                    &control,
                )
                .and_then(|(samples, rate)| measure(&snapshot.project, index, &samples, rate, start))
            };

            if !par_jobs.is_empty() {
                let budget = crate::render_budget::global();
                let bytes_per_worker = crate::render_budget::estimate_render_bytes(
                    &snapshot.project,
                    Some((start, end)),
                    false,
                );
                let extra = budget.try_acquire_extra_workers(
                    par_jobs.len().saturating_sub(1),
                    bytes_per_worker,
                );
                let workers = (1 + extra.workers()).min(par_jobs.len());
                let next = AtomicUsize::new(0);
                let par_results: Vec<Mutex<Option<Result<Measurements>>>> =
                    (0..par_jobs.len()).map(|_| Mutex::new(None)).collect();
                std::thread::scope(|scope| {
                    for _ in 0..workers {
                        scope.spawn(|| {
                            while let Some(job_idx) = {
                                let i = next.fetch_add(1, Ordering::Relaxed);
                                (i < par_jobs.len()).then_some(i)
                            } {
                                let (_, index) = par_jobs[job_idx];
                                let res = eval_track(index);
                                *par_results[job_idx].lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                            }
                        });
                    }
                });
                drop(extra);
                for (job_idx, (slot, _)) in par_jobs.into_iter().enumerate() {
                    if let Some(rendered) =
                        par_results[job_idx].lock().unwrap_or_else(|e| e.into_inner()).take()
                    {
                        match rendered {
                            Ok(measurements) => tracks[slot].measured(measurements),
                            Err(error) => {
                                tracks[slot].status = "render_error";
                                tracks[slot].error = Some(error.to_string());
                            }
                        }
                    }
                }
            }
            if !clap_jobs.is_empty() {
                let _clap_guard = crate::render_budget::global().lock_clap();
                for (slot, index) in clap_jobs {
                    match eval_track(index) {
                        Ok(measurements) => tracks[slot].measured(measurements),
                        Err(error) => {
                            tracks[slot].status = "render_error";
                            tracks[slot].error = Some(error.to_string());
                        }
                    }
                }
            }
            snapshot.report((start, end), tracks)
        })()
        .map_err(|error| error.to_string())
    }

    pub fn listen_track(
        &self,
        track_id: String,
        start_bar: Option<u32>,
        duration_seconds: Option<f64>,
    ) -> Result<(String, Vec<u8>), String> {
        (|| -> Result<_> {
            let duration = duration_seconds.unwrap_or(3.0);
            ensure!(
                duration.is_finite() && (0.25..=6.0).contains(&duration),
                "duration_seconds must be 0.25–6"
            );
            let snapshot = Snapshot::load(self)?;
            let index = snapshot.track_index(&track_id)?;
            let start = start_bar.unwrap_or(0);
            let (end, target_frames_44k) =
                end_bar_for_duration(&snapshot.project, start, duration, 44_100)?;
            let control = RenderControl::new(Duration::from_secs(60));
            let tr = &snapshot.project.tracks[index];
            let _clap_guard = (matches!(tr.instrument, Instrument::Clap(_))
                || !tr.clap_fx.is_empty())
            .then(|| crate::render_budget::global().lock_clap());
            let (mut samples, rate) = render_track_samples(
                &snapshot.project,
                &self.sf2_path,
                index,
                (start, end),
                &control,
            )?;
            let target_frames = if rate == 44_100 {
                target_frames_44k
            } else {
                (duration * f64::from(rate)).round() as u64
            };
            samples.truncate((target_frames as usize).saturating_mul(2));
            let actual_frames = (samples.len() / 2) as u64;
            let actual_duration = actual_frames as f64 / f64::from(rate.max(1));
            let truncated = actual_frames < target_frames;
            let mut review = TrackReview::new(&snapshot.project, index);
            review.measured(measure(&snapshot.project, index, &samples, rate, start)?);
            let bytes = audition::encode_preview(&samples, rate, true)?;
            Ok((
                snapshot.report_with_excerpt(
                    (start, end),
                    vec![review],
                    Some(duration),
                    Some(actual_duration),
                    Some(truncated),
                )?,
                bytes,
            ))
        })()
        .map_err(|error| error.to_string())
    }
}

/// Bounded lookup of the first end bar covering `duration_seconds` from `start_bar`
/// under the project's meter and tempo map. Returns `(end_bar, target_frames)`.
pub(crate) fn end_bar_for_duration(
    project: &Project,
    start_bar: u32,
    duration_seconds: f64,
    sample_rate: u32,
) -> Result<(u32, u64)> {
    const MAX_EXCERPT_BARS: u32 = 512;
    ensure!(
        duration_seconds.is_finite() && (0.25..=6.0).contains(&duration_seconds),
        "duration_seconds must be 0.25–6"
    );
    ensure!(sample_rate > 0, "sample_rate must be positive");
    let tpb = project.ticks_per_bar();
    ensure!(
        start_bar.checked_mul(tpb).is_some(),
        "start_bar is too large"
    );
    let bpm = project.project.bpm;
    let ts = project.project.time_signature;
    let tc = &project.tempo_changes;
    let target_frames = (duration_seconds * f64::from(sample_rate)).round() as u64;
    let start_frame = daw_core::musical_time::bar_sample_map(start_bar, bpm, ts, tc, sample_rate);
    let target_end = start_frame
        .checked_add(target_frames)
        .context("requested excerpt exceeds timeline limit")?;
    for bars in 1..=MAX_EXCERPT_BARS {
        let end = start_bar
            .checked_add(bars)
            .context("start_bar is too large")?;
        ensure!(
            end.checked_mul(tpb).is_some(),
            "requested range exceeds tick limit"
        );
        let end_frame = daw_core::musical_time::bar_sample_map(end, bpm, ts, tc, sample_rate);
        if end_frame >= target_end {
            return Ok((end, target_frames));
        }
    }
    anyhow::bail!("requested duration exceeds bounded bar lookup")
}

#[cfg(test)]
mod tests {
    use super::*;
    use daw_core::project::TempoPoint;

    #[test]
    fn end_bar_for_duration_handles_speedups_slowdowns_and_invalid_ranges() {
        let mut p = Project::default_project();
        p.project.bpm = 120.0;
        p.project.time_signature = [4, 4];

        // Speedup 120 -> 240 BPM at tick 1920 (bar 4): each bar from 4 is 1.0 s,
        // so 3.0 s needs 3 bars [4, 7) and exactly 132,300 frames at 44.1 kHz.
        p.tempo_changes = vec![TempoPoint { tick: 1920, bpm: 240.0, ramp: false }];
        let (end, frames) = end_bar_for_duration(&p, 4, 3.0, 44_100).unwrap();
        assert_eq!((end, frames), (7, 132_300));

        // Slowdown 120 -> 60 BPM at tick 1920 (bar 4): each bar from 4 is 4.0 s,
        // so 3.0 s needs only 1 bar [4, 5).
        p.tempo_changes = vec![TempoPoint { tick: 1920, bpm: 60.0, ramp: false }];
        let (end, frames) = end_bar_for_duration(&p, 4, 3.0, 44_100).unwrap();
        assert_eq!((end, frames), (5, 132_300));

        // Invalid durations and huge start_bar rejected before rendering.
        assert!(end_bar_for_duration(&p, 0, 0.1, 44_100).is_err());
        assert!(end_bar_for_duration(&p, 0, 7.0, 44_100).is_err());
        assert!(end_bar_for_duration(&p, 0, f64::NAN, 44_100).is_err());
        assert!(end_bar_for_duration(&p, u32::MAX / 2, 3.0, 44_100).is_err());
    }

    #[test]
    fn listen_track_returns_exact_frames_on_speedup_and_reports_song_end_truncation() {
        let dir = std::env::temp_dir().join(format!("daw_mcp_b2_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav_path = dir.join("tone.wav");
        // Write 14 seconds of 44.1 kHz stereo audio (covers bars 0..7 at 120->240 BPM = 11 s).
        let sr = 44_100u32;
        {
            let mut w = hound::WavWriter::create(
                &wav_path,
                hound::WavSpec { channels: 2, sample_rate: sr, bits_per_sample: 16, sample_format: hound::SampleFormat::Int },
            ).unwrap();
            for i in 0..(14 * sr) {
                let s = (8000.0 * (2.0 * std::f64::consts::PI * 220.0 * i as f64 / sr as f64).sin()) as i16;
                w.write_sample(s).unwrap();
                w.write_sample(s).unwrap();
            }
            w.finalize().unwrap();
        }
        let song_path = dir.join("song.daw.json");
        let mut p = Project::default_project();
        p.project.bpm = 120.0;
        p.project.time_signature = [4, 4];
        p.tempo_changes = vec![TempoPoint { tick: 1920, bpm: 240.0, ramp: false }];
        p.patterns.clear();
        p.arrangement.clear();
        p.tracks = vec![daw_core::project::Track {
            id: "audio".into(), name: "audio".into(), track_type: daw_core::project::TrackType::Audio,
            instrument: Instrument::AudioFile { path: "tone.wav".into() },
            volume: 1.0, pan: 0.0, muted: false, patterns: vec![], effects: Default::default(),
            comments: vec![], volume_automation: vec![], modulators: vec![], clap_fx: vec![],
            tuning_cents: 0.0, pitch_bend_range_semitones: 2, input: None, freeze: None, sidechain_source: None,
        }];
        daw_core::project::format::save(&p, &song_path).unwrap();
        let tools = DawTools::new(song_path);

        // Request 3.0 s from bar 4 (120->240 BPM): exact 132,300 stereo frames, not truncated.
        let (json_text, wav_bytes) = tools.listen_track("audio".into(), Some(4), Some(3.0)).unwrap();
        let report: serde_json::Value = serde_json::from_str(&json_text).unwrap();
        assert_eq!(report["start_bar"], 4);
        assert_eq!(report["end_bar"], 7);
        assert_eq!(report["truncated"], false);
        assert!((report["actual_duration_seconds"].as_f64().unwrap() - 3.0).abs() < 1e-6);
        let reader = hound::WavReader::new(std::io::Cursor::new(&wav_bytes)).unwrap();
        assert_eq!(reader.spec().channels, 2);
        assert_eq!(reader.duration(), 132_300);

        // Request 6.0 s near the real song end (bar 10 = 14.0 s, plus 2 s tail = 16.0 s -> only 2 s left):
        // reports actual duration and truncated == true.
        let (json_end, wav_end) = tools.listen_track("audio".into(), Some(10), Some(6.0)).unwrap();
        let end_report: serde_json::Value = serde_json::from_str(&json_end).unwrap();
        assert_eq!(end_report["truncated"], true, "{end_report}");
        assert!(end_report["actual_duration_seconds"].as_f64().unwrap() < 6.0);
        let end_reader = hound::WavReader::new(std::io::Cursor::new(&wav_end)).unwrap();
        assert!(end_reader.duration() < (6 * sr));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn clip_spans_respects_tempo_map_offsets_gain_empty_notes_and_half_open_bounds() {
        use daw_core::project::{ArrangementSlot, Note, Pattern, PianoRollPattern, TempoPoint};
        let mut p = Project::default_project();
        p.project.bpm = 120.0;
        p.project.time_signature = [4, 4];
        // Step 120 -> 60 BPM at tick 1920 (bar 4 = 8.0 s; bar 5 = 12.0 s; bar 6 = 16.0 s).
        p.tempo_changes = vec![TempoPoint { tick: 1920, bpm: 60.0, ramp: false }];
        p.patterns.push(Pattern::PianoRoll(PianoRollPattern {
            id: "empty".into(), name: "Empty".into(), bars: 2, ticks_per_bar: 480,
            notes: vec![], legato: false, cc_events: vec![], pitch_bends: vec![],
            legato_overlap_ticks: 0, legato_max_gap_ticks: None, swing: None,
        }));
        p.patterns.push(Pattern::PianoRoll(PianoRollPattern {
            id: "note1".into(), name: "Note1".into(), bars: 1, ticks_per_bar: 480,
            notes: vec![Note { pitch: 60, tick: 0, duration: 120, vel: 90 }],
            legato: false, cc_events: vec![], pitch_bends: vec![],
            legato_overlap_ticks: 0, legato_max_gap_ticks: None, swing: None,
        }));
        let t2 = p.tracks.iter_mut().find(|t| t.id == "t2").unwrap();
        t2.patterns.extend(["empty".into(), "note1".into()]);
        p.arrangement = vec![
            // Empty pattern at bar 0 -> NOT playable.
            ArrangementSlot { track: "t2".into(), pattern: "empty".into(), bar: 0, offset_ticks: 0, len_bars: Some(2), gain: 1.0 },
            // Zero-gain clip at bar 2 -> NOT playable.
            ArrangementSlot { track: "t2".into(), pattern: "note1".into(), bar: 2, offset_ticks: 0, len_bars: Some(1), gain: 0.0 },
            // Sub-bar offset clip at bar 3+120t (1 bar -> covers bar 3 AND bar 4, NOT bar 5).
            ArrangementSlot { track: "t2".into(), pattern: "note1".into(), bar: 3, offset_ticks: 120, len_bars: Some(1), gain: 1.0 },
        ];
        let audio_id = p.add_track(daw_core::project::TrackType::Audio);
        // Audio clip [8.0, 12.0) -> exactly bar 4 under 120->60 BPM step (NOT bar 3 and NOT bar 5!).
        p.add_audio_clip(&audio_id, "clip.wav", 8.0, 4.0);

        let t2_idx = p.tracks.iter().position(|t| t.id == "t2").unwrap();
        let t2_iv = clip_spans(&p, t2_idx);
        assert!(!t2_iv.covers_bar(&p, 0), "empty pattern has no playable events");
        assert!(!t2_iv.covers_bar(&p, 2), "zero-gain placement is excluded");
        assert!(t2_iv.covers_bar(&p, 3), "sub-bar clip starts in bar 3");
        assert!(t2_iv.covers_bar(&p, 4), "sub-bar clip spills into bar 4");
        assert!(!t2_iv.covers_bar(&p, 5), "half-open end does not reach bar 5");

        let a_idx = p.tracks.iter().position(|t| t.id == audio_id).unwrap();
        let a_iv = clip_spans(&p, a_idx);
        assert!(!a_iv.covers_bar(&p, 3), "clip starting exactly at bar 4 boundary does not cover bar 3");
        assert!(a_iv.covers_bar(&p, 4), "[8.0, 12.0) covers bar 4 under 120->60 BPM step");
        assert!(!a_iv.covers_bar(&p, 5), "clip ending exactly at bar 5 boundary does not cover bar 5");
    }
}
