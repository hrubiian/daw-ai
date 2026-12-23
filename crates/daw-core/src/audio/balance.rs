//! Auto-balance: equalize per-track loudness to the median, measured from
//! unnormalized solo renders over each track's active bars. Pure planning —
//! callers apply the returned volumes via `Project::set_track_volume`.

use crate::project::{Instrument, Project, Track};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, Clone)]
pub struct BalanceResult {
    pub track_id: String,
    pub name: String,
    /// Active-bar RMS dBFS measured at the old volume (`NEG_INFINITY` when
    /// the track produced no active bars — left unchanged).
    pub rms_db: f32,
    pub old_volume: f32,
    pub new_volume: f32,
    /// L/R correlation over the track's active bars (`+1` mono, `-1` opposite polarity).
    pub stereo_correlation: f32,
    /// True when the track is audible in stereo but suffers severe mono cancellation.
    pub mono_cancellation: bool,
}

fn db(x: f32) -> f32 {
    20.0 * x.max(1e-7).log10()
}

/// Pure math half: (track_id, rms_db, old_volume) → results targeting the
/// median loudness, new volumes clamped 0.05..=2.0.
pub fn compute_balance(measured: &[(String, f32, f32)]) -> Vec<BalanceResult> {
    let mut sorted: Vec<f32> = measured.iter().map(|(_, r, _)| *r).collect();
    sorted.sort_by(|a, b| a.total_cmp(b));
    if sorted.is_empty() {
        return Vec::new();
    }
    let target = sorted[sorted.len() / 2];
    measured
        .iter()
        .map(|(id, rms, old)| {
            let new = (old * 10f32.powf((target - rms) / 20.0)).clamp(0.05, 2.0);
            BalanceResult {
                track_id: id.clone(),
                name: String::new(),
                rms_db: *rms,
                old_volume: *old,
                new_volume: new,
                stereo_correlation: 1.0,
                mono_cancellation: false,
            }
        })
        .collect()
}

fn track_uses_clap(track: &Track) -> bool {
    matches!(track.instrument, Instrument::Clap(_)) || !track.clap_fx.is_empty()
}

struct MeasuredTrack {
    id: String,
    rms_db: f32,
    volume: f32,
    stereo_correlation: f32,
    mono_cancellation: bool,
}

fn measure_track_balance(
    project: &Project,
    sf2: &Path,
    track_index: usize,
    control: &crate::render_control::RenderControl,
) -> anyhow::Result<Result<MeasuredTrack, (String, String, f32)>> {
    let bpm = project.project.bpm;
    let ts = project.project.time_signature;
    let t = &project.tracks[track_index];
    let (samples, sr) = super::export::render_track_full_samples(project, sf2, track_index, control)?;
    let frames = samples.len() / 2;
    let mut active: Vec<f32> = Vec::new();
    let mut active_dot = 0.0f64;
    let mut active_l_sq = 0.0f64;
    let mut active_r_sq = 0.0f64;
    let mut bar = 0u32;
    loop {
        let lo = (crate::musical_time::bar_sample_map(bar, bpm, ts, &project.tempo_changes, sr) as usize).min(frames);
        if lo >= frames {
            break;
        }
        let hi = (crate::musical_time::bar_sample_map(bar + 1, bpm, ts, &project.tempo_changes, sr) as usize).min(frames);
        if hi <= lo {
            bar += 1;
            continue;
        }
        let slice = &samples[lo * 2..hi * 2];
        let rms = crate::dsp::stereo_rms(slice);
        if db(rms) > -60.0 {
            active.push(rms);
            for &[l, r] in slice.as_chunks::<2>().0 {
                let (l, r) = (f64::from(l), f64::from(r));
                active_dot += l * r;
                active_l_sq += l * l;
                active_r_sq += r * r;
            }
        }
        bar += 1;
    }
    if active.is_empty() {
        Ok(Err((t.id.clone(), t.name.clone(), t.volume)))
    } else {
        let avg = active.iter().sum::<f32>() / active.len() as f32;
        let corr = if active_l_sq > 1e-12 && active_r_sq > 1e-12 {
            (active_dot / (active_l_sq.sqrt() * active_r_sq.sqrt())).clamp(-1.0, 1.0) as f32
        } else if active_l_sq > 1e-12 || active_r_sq > 1e-12 {
            0.0
        } else {
            1.0
        };
        Ok(Ok(MeasuredTrack {
            id: t.id.clone(),
            rms_db: db(avg),
            volume: t.volume,
            stereo_correlation: corr,
            mono_cancellation: corr < -0.5,
        }))
    }
}

/// Measure every unmuted track solo (unnormalized render) and balance to
/// the median active-bar loudness.
pub fn auto_balance(project: &Project, sf2: &Path) -> anyhow::Result<Vec<BalanceResult>> {
    let active_indices: Vec<usize> = project
        .tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| !t.muted)
        .map(|(i, _)| i)
        .collect();
    let mut slots: Vec<Option<anyhow::Result<Result<MeasuredTrack, (String, String, f32)>>>> =
        (0..active_indices.len()).map(|_| None).collect();
    let mut par_jobs = Vec::new();
    let mut clap_jobs = Vec::new();
    for (slot, &track_index) in active_indices.iter().enumerate() {
        if track_uses_clap(&project.tracks[track_index]) {
            clap_jobs.push((slot, track_index));
        } else {
            par_jobs.push((slot, track_index));
        }
    }

    let control = crate::render_control::RenderControl::default();
    if !par_jobs.is_empty() {
        let workers = par_jobs
            .len()
            .min(std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).max(1));
        let next = AtomicUsize::new(0);
        let par_results: Vec<std::sync::Mutex<Option<anyhow::Result<Result<MeasuredTrack, (String, String, f32)>>>>> =
            (0..par_jobs.len()).map(|_| std::sync::Mutex::new(None)).collect();
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    while let Some(job_idx) = {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        (i < par_jobs.len()).then_some(i)
                    } {
                        let (_, track_index) = par_jobs[job_idx];
                        let res = measure_track_balance(project, sf2, track_index, &control);
                        *par_results[job_idx].lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                    }
                });
            }
        });
        for (job_idx, (slot, _)) in par_jobs.into_iter().enumerate() {
            slots[slot] = par_results[job_idx].lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }
    for (slot, track_index) in clap_jobs {
        slots[slot] = Some(measure_track_balance(project, sf2, track_index, &control));
    }

    let mut measured_meta: Vec<MeasuredTrack> = Vec::new();
    let mut silent: Vec<(String, String, f32)> = Vec::new();
    for item in slots.into_iter().flatten() {
        match item? {
            Ok(m) => measured_meta.push(m),
            Err(s) => silent.push(s),
        }
    }
    let measured: Vec<(String, f32, f32)> = measured_meta
        .iter()
        .map(|m| (m.id.clone(), m.rms_db, m.volume))
        .collect();
    let mut out = compute_balance(&measured);
    for (r, meta) in out.iter_mut().zip(&measured_meta) {
        r.stereo_correlation = meta.stereo_correlation;
        r.mono_cancellation = meta.mono_cancellation;
        if let Some(t) = project.tracks.iter().find(|t| t.id == r.track_id) {
            r.name = t.name.clone();
        }
    }
    for (id, name, vol) in silent {
        out.push(BalanceResult {
            track_id: id,
            name,
            rms_db: f32::NEG_INFINITY,
            old_volume: vol,
            new_volume: vol,
            stereo_correlation: 1.0,
            mono_cancellation: false,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balance_math_targets_median_and_clamps() {
        let measured = vec![
            ("a".to_string(), -10.0f32, 0.8f32),
            ("b".to_string(), -20.0, 0.8),
            ("c".to_string(), -30.0, 0.8),
        ];
        let out = compute_balance(&measured);
        let v: std::collections::HashMap<_, _> =
            out.iter().map(|r| (r.track_id.clone(), r.new_volume)).collect();
        assert!(v["a"] < 0.8 && v["c"] > 0.8);
        assert!((v["b"] - 0.8).abs() < 1e-6);
        assert!((v["a"] - 0.253).abs() < 0.01, "got {}", v["a"]);
        let out = compute_balance(&[
            ("q".into(), -60.0, 1.0),
            ("l".into(), -10.0, 1.0),
            ("m".into(), -12.0, 1.0),
        ]);
        assert_eq!(out.iter().find(|r| r.track_id == "q").unwrap().new_volume, 2.0);
    }

    #[test]
    fn balance_shrinks_solo_spread_on_default_project() {
        let sf2 = std::path::Path::new("../../assets/GeneralUser.sf2");
        if !sf2.exists() {
            assert!(std::env::var_os("DAW_REQUIRE_TEST_ASSETS").is_none(), "required audio test assets missing"); eprintln!("skip: no soundfont");
            return;
        }
        let mut p = Project::default_project();
        // Skew it: drums quiet, bass loud.
        p.set_track_volume("t1", 0.2);
        p.set_track_volume("t2", 1.0);
        let plan = auto_balance(&p, sf2).unwrap();
        for r in &plan {
            assert!((0.05..=2.0).contains(&r.new_volume), "{r:?}");
            p.set_track_volume(&r.track_id, r.new_volume);
        }
        let after = auto_balance(&p, sf2).unwrap();
        let dbs: Vec<f32> = after
            .iter()
            .filter(|r| r.rms_db.is_finite())
            .map(|r| r.rms_db)
            .collect();
        let spread = dbs.iter().cloned().fold(f32::MIN, f32::max)
            - dbs.iter().cloned().fold(f32::MAX, f32::min);
        assert!(spread < 1.5, "post-balance spread {spread} dB ({dbs:?})");
    }

    #[test]
    fn balance_measures_opposite_polarity_stereo_and_pins_dual_mono() {
        let dir = std::env::temp_dir().join(format!("daw_core_b3_bal_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sr = 44_100u32;
        let inv_wav = dir.join("inverted.wav");
        let dm_wav = dir.join("dual_mono.wav");
        for (path, invert) in [(&inv_wav, true), (&dm_wav, false)] {
            let mut w = hound::WavWriter::create(
                path,
                hound::WavSpec { channels: 2, sample_rate: sr, bits_per_sample: 16, sample_format: hound::SampleFormat::Int },
            ).unwrap();
            for i in 0..(4 * sr) {
                let x = (8192.0 * (std::f64::consts::TAU * 440.0 * i as f64 / sr as f64).sin()).round() as i16;
                w.write_sample(x).unwrap();
                w.write_sample(if invert { -x } else { x }).unwrap();
            }
            w.finalize().unwrap();
        }
        let orig_bytes = std::fs::read(&inv_wav).unwrap();

        let mut p = Project::default_project();
        p.patterns.clear();
        p.arrangement.clear();
        p.tracks = vec![
            Track {
                id: "wide".into(), name: "Wide".into(), track_type: crate::project::TrackType::Audio,
                instrument: Instrument::AudioFile { path: inv_wav.to_string_lossy().into_owned() },
                volume: 1.0, pan: 0.0, muted: false, patterns: vec![], effects: Default::default(),
                comments: vec![], volume_automation: vec![], modulators: vec![], clap_fx: vec![],
                tuning_cents: 0.0, pitch_bend_range_semitones: 2, input: None, freeze: None, sidechain_source: None,
            },
            Track {
                id: "mono".into(), name: "Mono".into(), track_type: crate::project::TrackType::Audio,
                instrument: Instrument::AudioFile { path: dm_wav.to_string_lossy().into_owned() },
                volume: 1.0, pan: 0.0, muted: false, patterns: vec![], effects: Default::default(),
                comments: vec![], volume_automation: vec![], modulators: vec![], clap_fx: vec![],
                tuning_cents: 0.0, pitch_bend_range_semitones: 2, input: None, freeze: None, sidechain_source: None,
            },
        ];

        let plan = auto_balance(&p, &dm_wav).unwrap();
        let wide = plan.iter().find(|r| r.track_id == "wide").unwrap();
        let mono = plan.iter().find(|r| r.track_id == "mono").unwrap();
        assert!((wide.rms_db - (-15.06)).abs() < 0.1, "wide rms: {}", wide.rms_db);
        assert!((mono.rms_db - (-15.06)).abs() < 0.1, "dual-mono rms: {}", mono.rms_db);
        assert!((wide.rms_db - mono.rms_db).abs() < 0.05);
        assert!(wide.stereo_correlation < -0.99 && wide.mono_cancellation);
        assert!(mono.stereo_correlation > 0.99 && !mono.mono_cancellation);
        assert_eq!(std::fs::read(&inv_wav).unwrap(), orig_bytes, "original audio untouched");
        std::fs::remove_dir_all(&dir).ok();
    }
}
