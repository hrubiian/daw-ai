//! "AI ears": per-track spectral profiling + frequency-masking detection.
//!
//! `listen` gives one averaged whole-mix spectrum; this solo-renders each track
//! so the agent can see *where each track lives* and *where tracks collide*.

use crate::evidence::{EvidenceSource, ScopedEvidence};
use daw_core::project::{format, Instrument, Project, Track};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

fn db(x: f32) -> f32 {
    if x <= 1e-9 { -120.0 } else { 20.0 * x.log10() }
}

/// One solo-rendered track's spectral fingerprint.
#[derive(Clone)]
pub struct TrackProfile {
    pub id: String,
    pub name: String,
    /// Overall loudness of the solo render over its active bars, dBFS.
    pub rms_db: f32,
    /// Per-band level (name, dB), low band -> high band.
    pub bands: Vec<(&'static str, f32)>,
    /// First 0-based bar represented in the per-bar vectors (`0` for whole-song
    /// profiles, `start_bar` for windowed profiles).
    pub bar_start: u32,
    /// 0-based bars where the track had audible energy (> -65 dBFS).
    pub active_bars: Vec<u32>,
    /// Linear energy in the focal presence range (500..6000 Hz) per bar from `bar_start`.
    pub bar_focal_energy: Vec<f32>,
    /// Overall RMS loudness (dBFS) per bar from `bar_start`.
    pub bar_rms_db: Vec<f32>,
    /// Linear energy in the upper-presence/glare range (2000..6000 Hz) per bar from `bar_start`.
    pub bar_high_mid_energy: Vec<f32>,
    /// L/R correlation across the track's active bars (`+1` mono, `-1` opposite polarity).
    pub stereo_correlation: f32,
    /// True when the track is audible in stereo but cancels in mono.
    pub mono_cancellation: bool,
}

impl TrackProfile {
    fn bar_slot(&self, bar: u32) -> Option<usize> {
        bar.checked_sub(self.bar_start).map(|i| i as usize)
    }

    pub fn bar_rms(&self, bar: u32) -> Option<f32> {
        self.bar_slot(bar).and_then(|i| self.bar_rms_db.get(i).copied())
    }

    pub fn bar_focal(&self, bar: u32) -> Option<f32> {
        self.bar_slot(bar)
            .and_then(|i| self.bar_focal_energy.get(i).copied())
    }

    pub fn bar_high_mid(&self, bar: u32) -> Option<f32> {
        self.bar_slot(bar)
            .and_then(|i| self.bar_high_mid_energy.get(i).copied())
    }
}

/// A band where two or more audible tracks pile up — a masking risk.
pub struct MaskingFinding {
    pub band: &'static str,
    /// The contending tracks and their in-band level, loudest first.
    pub tracks: Vec<(String, f32)>,
}

/// A track quieter than this (dBFS) is treated as inaudible for masking.
const AUDIBLE_DB: f32 = -50.0;
/// A solo render this quiet (dBFS) is effectively silent — no meaningful spectrum.
const SILENT_DB: f32 = -80.0;
/// A band within this many dB of a track's own loudest band is one it "lives" in.
const LIVES_WITHIN_DB: f32 = 6.0;
/// A living band must also be within this many band-slots of the track's spectral
/// centroid — this rejects the phantom low-frequency floor that envelope/gate
/// leakage puts in the `sub` band even for high-pitched material.
const CENTROID_SPREAD: f32 = 2.0;
/// A band only counts as a real collision if its level is within this many dB of
/// the mix's loudest band — cuts noise-floor overlaps between quiet tracks.
const MASK_WINDOW_DB: f32 = 24.0;

/// Energy-weighted centre of a track's spectrum, as a fractional band index.
fn centroid_index(p: &TrackProfile) -> f32 {
    let (mut num, mut den) = (0.0f64, 0.0f64);
    for (i, (_, d)) in p.bands.iter().enumerate() {
        let e = 10f64.powf(*d as f64 / 10.0); // dB -> linear energy
        num += i as f64 * e;
        den += e;
    }
    if den > 0.0 { (num / den) as f32 } else { 0.0 }
}

/// The band a track's energy is centred on (robust to low-frequency floor noise).
pub fn dominant_band(p: &TrackProfile) -> &'static str {
    if p.bands.is_empty() {
        return "sub";
    }
    let idx = centroid_index(p).round().clamp(0.0, (p.bands.len() - 1) as f32) as usize;
    p.bands[idx].0
}

/// The bands a track "lives" in: within `LIVES_WITHIN_DB` of its loudest band
/// AND within `CENTROID_SPREAD` slots of its centroid (drops the phantom sub).
fn living_bands(p: &TrackProfile) -> Vec<bool> {
    let cen = centroid_index(p);
    let own_max = p.bands.iter().map(|(_, v)| *v).fold(f32::MIN, f32::max);
    p.bands
        .iter()
        .enumerate()
        .map(|(j, (_, lvl))| *lvl >= own_max - LIVES_WITHIN_DB && (j as f32 - cen).abs() <= CENTROID_SPREAD)
        .collect()
}

/// Bands where >= 2 audible tracks both live (and overlap in time) — ordered low band -> high.
pub fn detect_masking(profiles: &[TrackProfile]) -> Vec<MaskingFinding> {
    let Some(first) = profiles.first() else { return Vec::new() };
    let n_bands = first.bands.len();
    let living: Vec<Vec<bool>> = profiles.iter().map(living_bands).collect();
    // The mix's loudest band across all tracks — the reference for "audible" energy.
    let global_max = profiles
        .iter()
        .flat_map(|p| p.bands.iter().map(|(_, v)| *v))
        .fold(f32::MIN, f32::max);
    let bars_overlap = |a: &TrackProfile, b: &TrackProfile| -> bool {
        a.active_bars.is_empty()
            || b.active_bars.is_empty()
            || a.active_bars.iter().any(|bar| b.active_bars.contains(bar))
    };
    let mut findings = Vec::new();
    for j in 0..n_bands {
        let mut candidates: Vec<usize> = Vec::new();
        for (pi, p) in profiles.iter().enumerate() {
            if p.rms_db <= AUDIBLE_DB {
                continue; // inaudible track can't mask anything
            }
            // Real collision only if this band carries near-peak energy, not floor noise.
            if living[pi][j] && p.bands[j].1 >= global_max - MASK_WINDOW_DB {
                candidates.push(pi);
            }
        }
        let mut contenders: Vec<(String, f32)> = candidates
            .iter()
            .copied()
            .filter(|&pi| {
                candidates
                    .iter()
                    .any(|&pj| pi != pj && bars_overlap(&profiles[pi], &profiles[pj]))
            })
            .map(|pi| (profiles[pi].name.clone(), profiles[pi].bands[j].1))
            .collect();
        if contenders.len() >= 2 {
            contenders.sort_by(|a, b| b.1.total_cmp(&a.1)); // loudest first
            findings.push(MaskingFinding { band: first.bands[j].0, tracks: contenders });
        }
    }
    findings
}

fn focal_band_energy(bands: &[(&'static str, f32)]) -> f32 {
    bands
        .iter()
        .filter(|(name, _)| matches!(*name, "mid" | "high-mid"))
        .map(|(_, d)| 10f32.powf(*d / 10.0))
        .sum()
}

fn high_mid_band_energy(bands: &[(&'static str, f32)]) -> f32 {
    bands
        .iter()
        .find(|(name, _)| *name == "high-mid")
        .map(|(_, d)| 10f32.powf(*d / 10.0))
        .unwrap_or(0.0)
}

fn track_uses_clap(track: &Track) -> bool {
    matches!(track.instrument, Instrument::Clap(_)) || !track.clap_fx.is_empty()
}

fn profile_one_track(
    project: &Project,
    sf2: &Path,
    track_index: usize,
    range: Option<(u32, u32)>,
    control: &daw_core::render_control::RenderControl,
) -> anyhow::Result<Option<TrackProfile>> {
    let t = &project.tracks[track_index];
    let bpm = project.project.bpm.max(1.0);
    let song_bars = project.song_bars();
    let (bar_start, bar_end, samples, sr) = match range {
        Some((start_bar, end_bar)) => {
            let (samples, sr) = daw_core::audio::export::render_track_samples(
                project,
                sf2,
                track_index,
                (start_bar, end_bar),
                control,
            )?;
            (start_bar, end_bar, samples, sr)
        }
        None => {
            let (samples, sr) =
                daw_core::audio::export::render_track_full_samples(project, sf2, track_index, control)?;
            (0, song_bars, samples, sr)
        }
    };
    let frames = samples.len() / 2;
    if frames == 0 {
        return Ok(None);
    }
    let origin = if bar_start == 0 {
        0
    } else {
        daw_core::musical_time::bar_sample_map(
            bar_start,
            bpm,
            project.project.time_signature,
            &project.tempo_changes,
            sr,
        )
    };
    let (left, right): (Vec<f32>, Vec<f32>) = samples
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[l, r]| (l, r))
        .unzip();
    let bar_count = bar_end.saturating_sub(bar_start) as usize;
    let mut active_bars = Vec::new();
    let mut active_acc: Vec<f64> = Vec::new();
    let mut active_wins = 0usize;
    let mut active_sq_sum = 0.0f64;
    let mut active_samples = 0usize;
    let mut active_dot = 0.0f64;
    let mut active_l_sq = 0.0f64;
    let mut active_r_sq = 0.0f64;
    let mut bar_focal_energy = Vec::with_capacity(bar_count);
    let mut bar_rms_db = Vec::with_capacity(bar_count);
    let mut bar_high_mid_energy = Vec::with_capacity(bar_count);
    for bi in bar_start..bar_end {
        let lo = (daw_core::musical_time::bar_sample_map(
            bi,
            bpm,
            project.project.time_signature,
            &project.tempo_changes,
            sr,
        )
        .saturating_sub(origin) as usize)
            .min(frames);
        let hi = (daw_core::musical_time::bar_sample_map(
            bi + 1,
            bpm,
            project.project.time_signature,
            &project.tempo_changes,
            sr,
        )
        .saturating_sub(origin) as usize)
            .min(frames);
        if hi <= lo {
            bar_focal_energy.push(0.0);
            bar_rms_db.push(-120.0);
            bar_high_mid_energy.push(0.0);
            continue;
        }
        let bar_frames = hi - lo;
        let sq_sum = daw_core::dsp::stereo_energy_sum(&samples[lo * 2..hi * 2]);
        let bar_rms = (sq_sum / bar_frames as f64).sqrt() as f32;
        let bar_db = db(bar_rms);
        let (bar_acc, bar_wins) = crate::analysis::spectral_stereo_sum(&left[lo..hi], &right[lo..hi], sr);
        let bar_bands = crate::analysis::spectral_stereo_bands_from_sum(&bar_acc, bar_wins);
        bar_focal_energy.push(focal_band_energy(&bar_bands));
        bar_rms_db.push(bar_db);
        bar_high_mid_energy.push(high_mid_band_energy(&bar_bands));
        if bar_db > -65.0 {
            active_bars.push(bi);
            if active_acc.is_empty() {
                active_acc = bar_acc;
            } else {
                for (a, b) in active_acc.iter_mut().zip(&bar_acc) {
                    *a += *b;
                }
            }
            active_wins += bar_wins;
            active_sq_sum += sq_sum;
            active_samples += bar_frames;
            for idx in lo..hi {
                let (l, r) = (f64::from(left[idx]), f64::from(right[idx]));
                active_dot += l * r;
                active_l_sq += l * l;
                active_r_sq += r * r;
            }
        }
    }
    let (rms, bands, stereo_correlation) = if active_samples == 0 {
        let rms = daw_core::dsp::stereo_rms(&samples);
        let corr = daw_core::dsp::stereo_correlation(&samples);
        (rms, crate::analysis::spectral_stereo_bands(&left, &right, sr), corr)
    } else {
        let rms = (active_sq_sum / active_samples.max(1) as f64).sqrt() as f32;
        let corr = if active_l_sq > 1e-12 && active_r_sq > 1e-12 {
            (active_dot / (active_l_sq.sqrt() * active_r_sq.sqrt())).clamp(-1.0, 1.0) as f32
        } else if active_l_sq > 1e-12 || active_r_sq > 1e-12 {
            0.0
        } else {
            1.0
        };
        (
            rms,
            crate::analysis::spectral_stereo_bands_from_sum(&active_acc, active_wins),
            corr,
        )
    };
    let rms_db = db(rms);
    Ok(Some(TrackProfile {
        id: t.id.clone(),
        name: t.name.clone(),
        rms_db,
        bands,
        bar_start,
        active_bars,
        bar_focal_energy,
        bar_rms_db,
        bar_high_mid_energy,
        stereo_correlation,
        mono_cancellation: rms_db > SILENT_DB && stereo_correlation < -0.5,
    }))
}

/// Solo-render every unmuted track across the whole song and profile its
/// active-bar loudness + 7-band spectrum.
pub fn track_profiles(project: &Project, sf2: &Path) -> anyhow::Result<Vec<TrackProfile>> {
    track_profiles_in_range(project, sf2, None)
}

/// Solo-render every unmuted track across `range` (or the whole song when
/// `range` is `None`). Windowed renders warm up from bar 0 through `end_bar`
/// via `render_track_samples` so sustained notes, returns, automation, and
/// plugin state match a full render, while only analyzing frames inside the
/// requested bar window with absolute 0-based bar indices.
pub fn track_profiles_in_range(
    project: &Project,
    sf2: &Path,
    range: Option<(u32, u32)>,
) -> anyhow::Result<Vec<TrackProfile>> {
    project.validate()?;
    if let Some((start_bar, end_bar)) = range {
        anyhow::ensure!(
            start_bar < end_bar,
            "analyze_mix range requires start_bar < end_bar (got {start_bar}..{end_bar})"
        );
    }
    let active_indices: Vec<usize> = project
        .tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| !t.muted)
        .map(|(i, _)| i)
        .collect();
    let mut slots: Vec<Option<anyhow::Result<Option<TrackProfile>>>> =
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

    let control = daw_core::render_control::RenderControl::default();
    if !par_jobs.is_empty() {
        let budget = crate::render_budget::global();
        let bytes_per_worker =
            crate::render_budget::estimate_render_bytes(project, range, false);
        let extra = budget.try_acquire_extra_workers(
            par_jobs.len().saturating_sub(1),
            bytes_per_worker,
        );
        let workers = (1 + extra.workers()).min(par_jobs.len());
        let next = AtomicUsize::new(0);
        let par_results: Vec<std::sync::Mutex<Option<anyhow::Result<Option<TrackProfile>>>>> =
            (0..par_jobs.len()).map(|_| std::sync::Mutex::new(None)).collect();
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    while let Some(job_idx) = {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        (i < par_jobs.len()).then_some(i)
                    } {
                        let (_, track_index) = par_jobs[job_idx];
                        let res = profile_one_track(project, sf2, track_index, range, &control);
                        *par_results[job_idx].lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                    }
                });
            }
        });
        drop(extra);
        for (job_idx, (slot, _)) in par_jobs.into_iter().enumerate() {
            slots[slot] = par_results[job_idx].lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }
    if !clap_jobs.is_empty() {
        let _clap_guard = crate::render_budget::global().lock_clap();
        for (slot, track_index) in clap_jobs {
            slots[slot] = Some(profile_one_track(project, sf2, track_index, range, &control));
        }
    }

    let mut out = Vec::with_capacity(slots.len());
    for item in slots.into_iter().flatten() {
        if let Some(profile) = item? {
            out.push(profile);
        }
    }
    Ok(out)
}

/// Human/agent-readable mix report: per-track active-bar spectral home + masking findings.
pub fn mix_report(project: &Project, sf2: &Path) -> anyhow::Result<String> {
    mix_report_with_lead(project, sf2, None, None, None)
}

/// Mix report plus optional foreground Lead-to-Accompaniment Ratio (LAR) in 500..6000 Hz.
/// When `start_bar` or `end_bar` is provided, renders only through `end_bar` (warming up
/// from bar 0) and analyzes the requested window; omitting both keeps the whole-song default.
pub fn mix_report_with_lead(
    project: &Project,
    sf2: &Path,
    lead_track_id: Option<&str>,
    start_bar: Option<u32>,
    end_bar: Option<u32>,
) -> anyhow::Result<String> {
    project.validate()?;
    if let Some(lid) = lead_track_id {
        anyhow::ensure!(
            project.tracks.iter().any(|t| t.id == lid),
            "unknown lead_track_id '{lid}'"
        );
    }
    let song_bars = project.song_bars();
    let range = if start_bar.is_some() || end_bar.is_some() {
        let s = start_bar.unwrap_or(0);
        let e = end_bar.unwrap_or(song_bars);
        anyhow::ensure!(
            s < e,
            "analyze_mix range requires start_bar < end_bar (got {s}..{e})"
        );
        anyhow::ensure!(
            s < song_bars,
            "analyze_mix start_bar {s} is past song end ({song_bars} bars)"
        );
        Some((s, e))
    } else {
        None
    };
    let profiles = track_profiles_in_range(project, sf2, range)?;
    if profiles.is_empty() {
        return Ok("no audible tracks to analyze.".into());
    }
    let mut s = match range {
        Some((start, end)) => {
            format!("per-track spectral profile (bars {start}..{end}, active bars):\n")
        }
        None => String::from("per-track spectral profile (active bars):\n"),
    };
    for p in &profiles {
        // A silent solo render has an all-floor spectrum, whose centroid is a
        // meaningless middle band — label it "silent" instead of a bogus home.
        let home = if p.rms_db <= SILENT_DB {
            "silent".to_string()
        } else {
            let phase_warn = if p.mono_cancellation {
                format!(" [WARNING: mono cancellation, corr {:+.2}]", p.stereo_correlation)
            } else {
                String::new()
            };
            format!("lives in {} ({} active bars){phase_warn}", dominant_band(p), p.active_bars.len())
        };
        s.push_str(&format!("  {:<22} {:>6.1} dBFS  {}\n", p.name, p.rms_db, home));
    }
    let findings = detect_masking(&profiles);
    if findings.is_empty() {
        s.push_str("\nno shared band overlap detected across active tracks.\n");
    } else {
        let (sb, eb) = range.unwrap_or((0, song_bars));
        s.push_str(&format!(
            "\nband overlaps to audition (bars {}–{} — compare soloed vs in-mix by ear before carving EQ or dropping layers):\n",
            sb + 1,
            eb
        ));
        for f in &findings {
            let who = f
                .tracks
                .iter()
                .map(|(n, d)| format!("{n} ({d:.0} dB)"))
                .collect::<Vec<_>>()
                .join(", ");
            s.push_str(&format!(
                "  {}: {} — audition bars {}–{} to judge whether overlap adds warmth or reduces clarity\n",
                f.band,
                who,
                sb + 1,
                eb
            ));
        }
    }

    if let Some(lid) = lead_track_id {
        s.push_str(&foreground_lar_report(
            &profiles,
            lid,
            start_bar.unwrap_or(0),
            end_bar.unwrap_or_else(|| project.song_bars()),
        ));
    }
    Ok(s)
}

pub fn foreground_lar_report(
    profiles: &[TrackProfile],
    lead_track_id: &str,
    start_bar: u32,
    end_bar: u32,
) -> String {
    const ACCOMP_SILENCE_ENERGY: f32 = 1e-8; // -80 dBFS floor; never compute ratio against silence
    let Some(lead) = profiles.iter().find(|p| p.id == lead_track_id) else {
        return format!(
            "\nforeground check ({lead_track_id} in bars {start_bar}..{end_bar}): missing evidence (lead track is muted or silent).\n"
        );
    };
    let tail_floor = (lead.rms_db - 18.0).max(-55.0);
    let mut bars_lar: Vec<(u32, f32)> = Vec::new();
    let mut solo_bars: Vec<u32> = Vec::new();
    let mut hm_deltas: Vec<f32> = Vec::new();
    for &b in &lead.active_bars {
        if b < start_bar || b >= end_bar {
            continue;
        }
        if !lead.bar_rms_db.is_empty() && lead.bar_rms(b).unwrap_or(-120.0) < tail_floor {
            continue;
        }
        let Some(lead_e) = lead.bar_focal(b) else { continue };
        let any_accomp_audible = profiles.iter().any(|p| {
            p.id != lead_track_id
                && (p.bar_rms(b).is_some_and(|db| db > SILENT_DB)
                    || p.bar_focal(b).is_some_and(|e| e > ACCOMP_SILENCE_ENERGY))
        });
        if !any_accomp_audible {
            solo_bars.push(b);
            continue;
        }
        let accomp_e: f32 = profiles
            .iter()
            .filter(|p| p.id != lead_track_id)
            .filter_map(|p| p.bar_focal(b))
            .sum();
        let lar_db = 10.0 * (lead_e.max(1e-12) / accomp_e.max(1e-12)).log10();
        bars_lar.push((b, lar_db));

        if let Some(lead_hm) = lead.bar_high_mid(b) {
            let accomp_hm: f32 = profiles
                .iter()
                .filter(|p| p.id != lead_track_id)
                .filter_map(|p| p.bar_high_mid(b))
                .sum();
            if accomp_hm > ACCOMP_SILENCE_ENERGY {
                let delta = 10.0 * (lead_hm.max(1e-12) / accomp_hm).log10();
                hm_deltas.push(delta);
            }
        }
    }
    if bars_lar.is_empty() && solo_bars.is_empty() {
        return format!(
            "\nforeground Lead-to-Accompaniment Ratio ({} in bars {start_bar}..{end_bar}): missing evidence — no active lead bars.\n",
            lead.name
        );
    }
    if bars_lar.is_empty() {
        let solo_list = solo_bars
            .iter()
            .map(|b| (b + 1).to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return format!(
            "\nforeground Lead-to-Accompaniment Ratio ({} in bars {start_bar}..{end_bar}): solo bars [{solo_list}] have no accompaniment (ratio omitted against silence); audition bars {}–{} in context.\n",
            lead.name,
            start_bar + 1,
            end_bar
        );
    }
    let solo_note = if solo_bars.is_empty() {
        String::new()
    } else {
        format!(
            " (excluding solo bar(s) {} with no accompaniment)",
            solo_bars.iter().map(|b| (b + 1).to_string()).collect::<Vec<_>>().join(", ")
        )
    };
    let mean_lar = bars_lar.iter().map(|(_, v)| *v).sum::<f32>() / bars_lar.len() as f32;
    let &(min_bar, min_lar) = bars_lar
        .iter()
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .expect("non-empty");
    let &(max_bar, max_lar) = bars_lar
        .iter()
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .expect("non-empty");
    let hm_delta = if hm_deltas.is_empty() {
        0.0
    } else {
        hm_deltas.iter().sum::<f32>() / hm_deltas.len() as f32
    };
    let mut out = format!(
        "\nforeground Lead-to-Accompaniment Ratio (500–6000 Hz) for \"{}\" (bars {start_bar}..{end_bar}{solo_note}): mean LAR {mean_lar:+.1} dB (min {min_lar:+.1} dB @ bar {}, max {max_lar:+.1} dB @ bar {}); upper-presence (2–6 kHz) delta {hm_delta:+.1} dB\n",
        lead.name,
        min_bar + 1,
        max_bar + 1
    );
    out.push_str(&format!(
        "  audition suggestion: listen to bar {} (lowest LAR) vs bar {} (highest LAR) to judge lead clarity by ear.\n",
        min_bar + 1,
        max_bar + 1
    ));
    out
}

/// G2 · Structured rendered mix evidence (source = Rendered, bar-specific
/// audition suggestions, no definitive taste verdicts).
pub fn mix_evidence(
    project: &Project,
    sf2: &Path,
    lead_track_id: Option<&str>,
    start_bar: Option<u32>,
    end_bar: Option<u32>,
    revision: Option<u64>,
) -> anyhow::Result<Vec<ScopedEvidence>> {
    let song_bars = project.song_bars();
    let sb = start_bar.unwrap_or(0);
    let eb = end_bar.unwrap_or(song_bars).max(sb + 1);
    let profiles = track_profiles_in_range(project, sf2, Some((sb, eb)))?;
    let project_hash = format::project_revision(project)?;
    let findings = detect_masking(&profiles);
    let mut out = Vec::new();
    for f in findings {
        let track_ids: Vec<String> = f
            .tracks
            .iter()
            .filter_map(|(name, _)| profiles.iter().find(|p| p.name == *name).map(|p| p.id.clone()))
            .collect();
        let who = f
            .tracks
            .iter()
            .map(|(n, d)| format!("{n} ({d:.0} dB)"))
            .collect::<Vec<_>>()
            .join(", ");
        out.push(ScopedEvidence {
            source: EvidenceSource::Rendered,
            project_hash: project_hash.clone(),
            revision,
            range: [sb, eb],
            track_ids,
            observation: format!("Shared {} band energy across {}", f.band, who),
            limitation: Some("Solo-track spectral overlap does not by itself prove unwanted masking; harmonic blend vs clash must be judged by ear.".into()),
            audition_suggestion: Some(format!("Audition bars {}–{} with these tracks soloed vs in the mix.", sb + 1, eb)),
        });
    }
    if let Some(lid) = lead_track_id {
        let report = foreground_lar_report(&profiles, lid, sb, eb);
        out.push(ScopedEvidence {
            source: EvidenceSource::Rendered,
            project_hash,
            revision,
            range: [sb, eb],
            track_ids: vec![lid.to_string()],
            observation: report.trim().to_string(),
            limitation: Some("Rendered per-bar 500–6000 Hz energy excludes listener taste and lyrical intelligibility.".into()),
            audition_suggestion: Some(format!("Audition bars {}–{} in full stereo mix to verify foreground balance.", sb + 1, eb)),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: [&str; 7] = ["sub", "bass", "low-mid", "mid", "high-mid", "presence", "air"];

    /// Build a profile: bands listed in `peaks` get that level, the rest sit at -80.
    fn profile(name: &str, rms_db: f32, peaks: &[(&'static str, f32)]) -> TrackProfile {
        let bands = NAMES
            .iter()
            .map(|n| (*n, peaks.iter().find(|(b, _)| b == n).map(|(_, v)| *v).unwrap_or(-80.0)))
            .collect();
        TrackProfile {
            id: name.to_lowercase(),
            name: name.into(),
            rms_db,
            bands,
            bar_start: 0,
            active_bars: Vec::new(),
            bar_focal_energy: Vec::new(),
            bar_rms_db: Vec::new(),
            bar_high_mid_energy: Vec::new(),
            stereo_correlation: 1.0,
            mono_cancellation: false,
        }
    }

    #[test]
    fn dominant_band_is_the_loudest() {
        let p = profile("Bass", -10.0, &[("bass", -6.0), ("sub", -18.0)]);
        assert_eq!(dominant_band(&p), "bass");
    }

    #[test]
    fn two_tracks_in_same_band_are_flagged() {
        let a = profile("Bass", -8.0, &[("bass", -5.0)]);
        let b = profile("Sub Drone", -10.0, &[("bass", -6.0)]);
        let f = detect_masking(&[a, b]);
        assert_eq!(f.len(), 1, "one masking band expected");
        assert_eq!(f[0].band, "bass");
        let names: Vec<&str> = f[0].tracks.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"Bass") && names.contains(&"Sub Drone"), "{names:?}");
    }

    #[test]
    fn tracks_in_disjoint_bands_are_not_flagged() {
        let a = profile("Bass", -8.0, &[("bass", -5.0)]);
        let b = profile("Cymbal", -9.0, &[("air", -4.0)]);
        assert!(detect_masking(&[a, b]).is_empty());
    }

    #[test]
    fn near_floor_overlap_is_not_masking() {
        // A loud lead sets the mix's spectral peak; two audible-but-quiet tracks
        // share 'bass' only ~45 dB below that peak — noise-floor overlap, not a
        // real collision, so it must not be flagged.
        let lead = profile("Lead", -8.0, &[("high-mid", -5.0)]);
        let a = profile("Pad A", -40.0, &[("bass", -50.0)]);
        let b = profile("Pad B", -42.0, &[("bass", -51.0)]);
        let f = detect_masking(&[lead, a, b]);
        assert!(f.iter().all(|x| x.band != "bass"), "near-floor 'bass' shouldn't be flagged: {:?}",
            f.iter().map(|x| x.band).collect::<Vec<_>>());
    }

    #[test]
    fn inaudible_track_does_not_cause_masking() {
        let loud = profile("Bass", -8.0, &[("bass", -5.0)]);
        let quiet = profile("Ghost", -70.0, &[("bass", -6.0)]); // below AUDIBLE_DB
        assert!(detect_masking(&[loud, quiet]).is_empty());
    }

    fn band_index(name: &str) -> usize {
        NAMES.iter().position(|n| *n == name).unwrap()
    }

    #[test]
    #[ignore] // needs assets/GeneralUser.sf2; run with --ignored
    fn track_profiles_separate_bass_from_high_lead() {
        // Two melodic tracks: a low bass note and a high, bright lead note.
        let json = r#"{
          "version":"0.1",
          "project":{"name":"t","bpm":120.0,"time_signature":[4,4],"key":"E","scale":"minor"},
          "tracks":[
            {"id":"bass","name":"Bass","type":"melodic",
             "instrument":{"type":"soundfont","preset":38,"bank":0},
             "volume":0.9,"pan":0.0,"muted":false,"patterns":["pb"]},
            {"id":"lead","name":"Lead","type":"melodic",
             "instrument":{"type":"soundfont","preset":81,"bank":0},
             "volume":0.9,"pan":0.0,"muted":false,"patterns":["pl"]}
          ],
          "patterns":[
            {"type":"piano_roll","id":"pb","name":"b","bars":1,"ticks_per_bar":480,
             "notes":[{"pitch":28,"tick":0,"duration":460,"vel":110}]},
            {"type":"piano_roll","id":"pl","name":"l","bars":1,"ticks_per_bar":480,
             "notes":[{"pitch":88,"tick":0,"duration":460,"vel":110}]}
          ],
          "arrangement":[
            {"track":"bass","pattern":"pb","bar":0},
            {"track":"lead","pattern":"pl","bar":0}
          ]
        }"#;
        let proj: Project = serde_json::from_str(json).expect("parse");
        let sf2 = Path::new("../../assets/GeneralUser.sf2");
        let profiles = track_profiles(&proj, sf2).expect("render");
        assert_eq!(profiles.len(), 2);
        let bass = profiles.iter().find(|p| p.name == "Bass").unwrap();
        let lead = profiles.iter().find(|p| p.name == "Lead").unwrap();
        let (bb, lb) = (dominant_band(bass), dominant_band(lead));
        eprintln!("bass lives in {bb}, lead lives in {lb}");
        // The bass sits in the low third; the lead's energy sits clearly higher.
        assert!(band_index(bb) <= band_index("low-mid"), "bass should be low, got {bb}");
        assert!(band_index(lb) > band_index(bb), "lead should be higher than bass, got {lb} vs {bb}");
    }

    #[test]
    fn non_overlapping_active_bars_do_not_collide_and_lar_flags_burial() {
        let mut a = profile("Flute", -32.0, &[("mid", -28.0)]);
        a.active_bars = vec![0, 1];
        a.bar_focal_energy = vec![0.002, 0.002, 0.0, 0.0];
        let mut b = profile("Horn", -32.0, &[("mid", -28.0)]);
        b.active_bars = vec![2, 3];
        b.bar_focal_energy = vec![0.0, 0.0, 0.005, 0.005];
        assert!(detect_masking(&[a.clone(), b.clone()]).is_empty(), "non-overlapping bars do not mask");

        let mut pad = profile("Pad", -24.0, &[("mid", -20.0)]);
        pad.active_bars = vec![0, 1];
        pad.bar_focal_energy = vec![0.010, 0.010, 0.0, 0.0];
        let lar = foreground_lar_report(&[a, pad], "flute", 0, 2);
        assert!(lar.contains("mean LAR -7.0 dB"), "{lar}");
        assert!(lar.contains("audition suggestion:"), "{lar}");
        assert!(!lar.contains("BURIAL"), "G2 replaces definitive masking verdicts with audition suggestions: {lar}");
    }

    #[test]
    fn lar_reports_high_lead_delta_and_solo_bars_without_ratio_against_silence() {
        let mut lead = profile("Violin", -20.0, &[("high-mid", -16.0)]);
        lead.active_bars = vec![0, 1];
        lead.bar_rms_db = vec![-20.0, -20.0];
        lead.bar_focal_energy = vec![0.020, 0.020];
        lead.bar_high_mid_energy = vec![0.015, 0.015];

        let mut piano = profile("Piano", -32.0, &[("low-mid", -28.0)]);
        piano.active_bars = vec![0, 1];
        piano.bar_rms_db = vec![-32.0, -32.0];
        piano.bar_focal_energy = vec![0.002, 0.002];
        piano.bar_high_mid_energy = vec![0.0005, 0.0005];

        let lar = foreground_lar_report(&[lead.clone(), piano], "violin", 0, 2);
        assert!(lar.contains("mean LAR +10.0 dB") && lar.contains("delta +14.8 dB"), "{lar}");
        assert!(lar.contains("audition suggestion:"), "{lar}");
        assert!(!lar.contains("OVERPOWERING LEAD") && !lar.contains("HARSH / DETACHED LEAD"), "{lar}");

        // Truly solo bar (no accompaniment energy): never computes a bogus ratio against silence!
        let mut silent_bed = profile("Bed", -120.0, &[]);
        silent_bed.bar_focal_energy = vec![0.0, 0.0];
        let solo_lar = foreground_lar_report(&[lead.clone(), silent_bed], "violin", 0, 2);
        assert!(solo_lar.contains("no accompaniment") && !solo_lar.contains("mean LAR"), "{solo_lar}");

        // Absent lead in range: explicitly reports missing evidence.
        let absent = foreground_lar_report(&[lead], "violin", 2, 4);
        assert!(absent.contains("missing evidence"), "{absent}");
    }

    #[test]
    fn lar_ignores_quiet_reverb_tail_bars() {
        let mut lead = profile("Violin", -28.0, &[("mid", -26.0)]);
        lead.active_bars = vec![0, 1];
        lead.bar_rms_db = vec![-28.0, -54.0]; // bar 1 is a -26 dB reverb tail
        lead.bar_focal_energy = vec![0.016, 0.0001];
        lead.bar_high_mid_energy = vec![0.002, 0.00001];

        let mut piano = profile("Piano", -30.0, &[("mid", -28.0)]);
        piano.active_bars = vec![0, 1];
        piano.bar_rms_db = vec![-30.0, -30.0];
        piano.bar_focal_energy = vec![0.010, 0.010]; // +2.04 dB on bar 0
        piano.bar_high_mid_energy = vec![0.001, 0.001];

        let lar = foreground_lar_report(&[lead, piano], "violin", 0, 2);
        assert!(lar.contains("mean LAR +2.0 dB"), "{lar}");
        assert!(lar.contains("bar 1") && !lar.contains("bar 2"), "tail bar 2 ignored: {lar}");
    }

    #[test]
    fn windowed_profile_matches_full_render_slice_with_pickup_and_tail() {
        let dir = std::env::temp_dir().join(format!(
            "daw_mix_window_{}",
            daw_io::session::operation_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let write_sine = |name: &str, freq: f32, amp: f32, secs: f32| {
            let path = dir.join(name);
            let sr = 44_100u32;
            let mut w = hound::WavWriter::create(
                &path,
                hound::WavSpec {
                    channels: 2,
                    sample_rate: sr,
                    bits_per_sample: 32,
                    sample_format: hound::SampleFormat::Float,
                },
            )
            .unwrap();
            let frames = (secs * sr as f32) as usize;
            for i in 0..frames {
                let s = (std::f32::consts::TAU * freq * i as f32 / sr as f32).sin() * amp;
                w.write_sample(s).unwrap();
                w.write_sample(s).unwrap();
            }
            w.finalize().unwrap();
            path
        };

        let lead_wav = write_sine("lead.wav", 1200.0, 0.35, 2.5);
        let pad_wav = write_sine("pad.wav", 400.0, 0.15, 12.0);

        let mut proj = Project::default_project();
        proj.project.bpm = 120.0; // 2.0 s per bar
        proj.tracks.clear();
        proj.patterns.clear();
        proj.arrangement.clear();
        proj.add_track(daw_core::project::TrackType::Audio);
        proj.add_track(daw_core::project::TrackType::Audio);
        proj.tracks[0].id = "lead".into();
        proj.tracks[0].name = "Lead".into();
        proj.tracks[0].effects.reverb = 0.6;
        proj.tracks[1].id = "pad".into();
        proj.tracks[1].name = "Pad".into();
        proj.returns.reverb.muted = false;
        proj.returns.reverb.gain = 0.8;
        proj.returns.reverb.room_size = 0.85;

        // Pickup starts at 3.5 s (bar 1.75), sustains through bar 2 (4..6 s),
        // and its reverb tail rings into bar 3 (6..8 s).
        proj.audio_clips.push(daw_core::project::AudioClip {
            track: "lead".into(),
            path: lead_wav.to_string_lossy().into_owned(),
            start_sec: 3.5,
            offset_sec: 0.0,
            len_sec: 2.5,
            gain: 1.0,
            ..Default::default()
        });
        proj.audio_clips.push(daw_core::project::AudioClip {
            track: "pad".into(),
            path: pad_wav.to_string_lossy().into_owned(),
            start_sec: 0.0,
            offset_sec: 0.0,
            len_sec: 12.0,
            gain: 1.0,
            ..Default::default()
        });

        let sf2 = dir.join("unused.sf2");
        let full = track_profiles(&proj, &sf2).unwrap();
        let windowed = track_profiles_in_range(&proj, &sf2, Some((2, 4))).unwrap();
        assert_eq!(full.len(), 2);
        assert_eq!(windowed.len(), 2);

        for (f, w) in full.iter().zip(windowed.iter()) {
            assert_eq!(f.id, w.id);
            assert_eq!(w.bar_start, 2);
            assert_eq!(w.bar_rms_db.len(), 2);
            // Active bars must carry absolute 0-based indices (2, 3), not (0, 1).
            assert!(
                w.active_bars.iter().all(|&b| (2..4).contains(&b)),
                "expected absolute bar indices in 2..4, got {:?}",
                w.active_bars
            );
            let expected_active: Vec<u32> = f
                .active_bars
                .iter()
                .copied()
                .filter(|&b| (2..4).contains(&b))
                .collect();
            assert_eq!(w.active_bars, expected_active, "track {} active bars mismatch", f.id);
            for b in 2..4 {
                assert!(
                    (f.bar_rms(b).unwrap() - w.bar_rms(b).unwrap()).abs() < 1e-4,
                    "track {} bar {b} rms mismatch: full={:?} win={:?}",
                    f.id,
                    f.bar_rms(b),
                    w.bar_rms(b)
                );
                assert!(
                    (f.bar_focal(b).unwrap() - w.bar_focal(b).unwrap()).abs() < 1e-5,
                    "track {} bar {b} focal mismatch",
                    f.id
                );
                assert!(
                    (f.bar_high_mid(b).unwrap() - w.bar_high_mid(b).unwrap()).abs() < 1e-5,
                    "track {} bar {b} high-mid mismatch",
                    f.id
                );
            }
        }

        // Bar 3 on lead must capture the reverb tail (not silence) thanks to warmup from bar 0.
        let win_lead = windowed.iter().find(|p| p.id == "lead").unwrap();
        assert!(
            win_lead.bar_rms(3).unwrap() > -65.0,
            "expected reverb tail in bar 3, got {:?}",
            win_lead.bar_rms(3)
        );
        assert!(win_lead.active_bars.contains(&2) && win_lead.active_bars.contains(&3));

        // Windowed report header and LAR match expectations.
        let report = mix_report_with_lead(&proj, &sf2, Some("lead"), Some(2), Some(4)).unwrap();
        assert!(report.contains("bars 2..4"), "{report}");
        assert!(report.contains("Lead-to-Accompaniment Ratio"), "{report}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mix_report_validates_lead_id_and_range_before_rendering() {
        let mut proj = Project::default_project();
        proj.tracks.clear();
        proj.patterns.clear();
        proj.arrangement.clear();
        proj.add_track(daw_core::project::TrackType::Audio);
        let sf2 = Path::new("/nonexistent.sf2");

        let err = mix_report_with_lead(&proj, sf2, Some("missing_lead"), Some(0), Some(2)).unwrap_err();
        assert!(err.to_string().contains("unknown lead_track_id"), "{err}");

        let err = mix_report_with_lead(&proj, sf2, None, Some(2), Some(2)).unwrap_err();
        assert!(err.to_string().contains("start_bar < end_bar"), "{err}");

        let err = mix_report_with_lead(&proj, sf2, None, Some(99), Some(100)).unwrap_err();
        assert!(err.to_string().contains("past song end"), "{err}");
    }
}
