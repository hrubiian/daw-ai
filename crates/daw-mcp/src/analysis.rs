//! Deterministic "listening": numeric analysis of rendered audio.
//! LLMs can't hear — this turns a WAV into peak/RMS/clipping, a per-bar
//! loudness map, stereo width, and a 7-band spectral balance.

#[derive(serde::Serialize)]
pub struct AnalysisReport {
    pub duration_sec: f64,
    pub peak_db: f32,
    pub rms_db: f32,
    pub clipped_samples: usize,
    /// (bar number starting at 1, RMS dBFS) — empty/overloaded bars at a glance.
    pub bar_rms_db: Vec<(u32, f32)>,
    /// L/R correlation: +1 mono … 0 wide … −1 phase trouble.
    pub stereo_correlation: f32,
    /// (band name, average dB) — 7 bands, sub → air.
    pub bands: Vec<(&'static str, f32)>,
}

fn db(x: f32) -> f32 {
    20.0 * x.max(1e-7).log10()
}

const SPEC_FLOOR_DB: f32 = -90.0;
/// The 7 spectral bands (name, low Hz, high Hz), sub -> air.
pub const BANDS: [(&str, f32, f32); 7] = [
    ("sub", 20.0, 60.0),
    ("bass", 60.0, 150.0),
    ("low-mid", 150.0, 500.0),
    ("mid", 500.0, 2_000.0),
    ("high-mid", 2_000.0, 6_000.0),
    ("presence", 6_000.0, 10_000.0),
    ("air", 10_000.0, 16_000.0),
];

use std::sync::OnceLock;

/// Accumulate raw 64-bin spectrum sums and window count across `mono`.
pub fn spectral_sum(mono: &[f32], sample_rate: u32) -> (Vec<f32>, usize) {
    daw_core::dsp::spectrum_sum(mono, sample_rate, SPEC_BINS, SPEC_F_LO, SPEC_F_HI, SPEC_FLOOR_DB)
}

fn band_bin_slots() -> &'static Vec<Vec<usize>> {
    static SLOTS: OnceLock<Vec<Vec<usize>>> = OnceLock::new();
    SLOTS.get_or_init(|| {
        BANDS
            .iter()
            .map(|&(_, lo, hi)| {
                (0..SPEC_BINS)
                    .filter(|&i| {
                        let frac = (i as f32 + 0.5) / SPEC_BINS as f32;
                        let f = SPEC_F_LO * (SPEC_F_HI / SPEC_F_LO).powf(frac);
                        f >= lo && f < hi
                    })
                    .collect()
            })
            .collect()
    })
}

/// Convert accumulated `spectral_sum` bins into the 7-band dB balance (sub -> air).
pub fn spectral_bands_from_sum(acc: &[f32], windows: usize) -> Vec<(&'static str, f32)> {
    let inv_win = if windows > 0 { 1.0 / windows as f32 } else { 0.0 };
    BANDS
        .iter()
        .zip(band_bin_slots())
        .map(|((name, _, _), indices)| {
            if indices.is_empty() {
                (*name, SPEC_FLOOR_DB)
            } else {
                let sum_db: f32 = indices
                    .iter()
                    .map(|&i| {
                        let v = acc.get(i).copied().unwrap_or(0.0) * inv_win;
                        v * -SPEC_FLOOR_DB + SPEC_FLOOR_DB
                    })
                    .sum();
                (*name, sum_db / indices.len() as f32)
            }
        })
        .collect()
}

/// Average per-window `daw_core::dsp::spectrum` of a mono signal into a 7-band
/// dB balance (sub -> air). Shared by whole-mix [`analyze`] and per-track
/// profiling in `mix_analysis`. Empty input yields the spectral floor.
pub fn spectral_bands(mono: &[f32], sample_rate: u32) -> Vec<(&'static str, f32)> {
    let (acc, windows) = spectral_sum(mono, sample_rate);
    spectral_bands_from_sum(&acc, windows)
}
const SPEC_BINS: usize = 64;
const SPEC_F_LO: f32 = 20.0;
const SPEC_F_HI: f32 = 16_000.0;

pub fn analyze(l: &[f32], r: &[f32], sample_rate: u32, bpm: f64) -> AnalysisReport {
    analyze_from_bar_with_timing(l, r, sample_rate, bpm, [4, 4], &[], 0)
}

pub fn analyze_with_timing(
    l: &[f32],
    r: &[f32],
    sample_rate: u32,
    bpm: f64,
    time_signature: [u8; 2],
    tempo_changes: &[daw_core::project::TempoPoint],
) -> AnalysisReport {
    analyze_from_bar_with_timing(l, r, sample_rate, bpm, time_signature, tempo_changes, 0)
}

pub(crate) fn analyze_from_bar_with_timing(
    l: &[f32],
    r: &[f32],
    sample_rate: u32,
    bpm: f64,
    time_signature: [u8; 2],
    tempo_changes: &[daw_core::project::TempoPoint],
    first_bar: u32,
) -> AnalysisReport {
    let n = l.len().min(r.len());
    let mut peak = 0f32;
    let mut sum_sq = 0f64;
    let mut clipped = 0usize;
    let mut dot = 0f64;
    let mut l_sq = 0f64;
    let mut r_sq = 0f64;
    for i in 0..n.min(l.len()) {
        let (a, b) = (l[i], r[i]);
        peak = peak.max(a.abs()).max(b.abs());
        sum_sq += (a as f64 * a as f64 + b as f64 * b as f64) / 2.0;
        if a.abs() >= 0.999 || b.abs() >= 0.999 {
            clipped += 1;
        }
        dot += a as f64 * b as f64;
        l_sq += a as f64 * a as f64;
        r_sq += b as f64 * b as f64;
    }
    let rms = (sum_sq / n.max(1) as f64).sqrt() as f32;
    let corr = if l_sq > 1e-12 && r_sq > 1e-12 {
        (dot / (l_sq.sqrt() * r_sq.sqrt())) as f32
    } else {
        1.0
    };

    // Per-bar RMS uses both channels, so stereo phase cancellation cannot
    // hide an audible bar. Subtract the exact start sample for range renders.
    let bpm = bpm.max(1.0);
    let bar_sec = daw_core::musical_time::seconds_per_bar_for(bpm, time_signature);
    let samples_per_bar = bar_sec * sample_rate as f64;
    let mut bar_rms_db = Vec::new();
    if samples_per_bar >= 1.0 && sample_rate > 0 {
        let origin = daw_core::musical_time::bar_sample_map(first_bar, bpm, time_signature, tempo_changes, sample_rate);
        let mut bi = 0u32;
        loop {
            let bar = first_bar + bi;
            let lo = (daw_core::musical_time::bar_sample_map(bar, bpm, time_signature, tempo_changes, sample_rate) - origin) as usize;
            let hi = ((daw_core::musical_time::bar_sample_map(bar + 1, bpm, time_signature, tempo_changes, sample_rate) - origin) as usize).min(n);
            // Subtracting two rounded range boundaries can leave one extra
            // frame. It is rounding residue, not a meaningful additional bar.
            if lo >= n || hi <= lo || (bi > 0 && n.saturating_sub(lo) <= 1) { break; }
            let energy: f64 = (lo..hi).map(|i| {
                (f64::from(l[i]).powi(2) + f64::from(r[i]).powi(2)) * 0.5
            }).sum();
            bar_rms_db.push((bar + 1, db((energy / (hi - lo) as f64).sqrt() as f32)));
            bi += 1;
        }
    }

    // 7-band spectral balance (shared with per-track profiling).
    let mono: Vec<f32> = (0..n).map(|i| (l[i] + r[i]) / 2.0).collect();
    let bands = spectral_bands(&mono, sample_rate);

    AnalysisReport {
        duration_sec: n as f64 / sample_rate.max(1) as f64,
        peak_db: db(peak),
        rms_db: db(rms),
        clipped_samples: clipped,
        bar_rms_db,
        stereo_correlation: corr,
        bands,
    }
}

/// Analyze a WAV file at its native sample rate.
pub fn analyze_wav_file(path: &std::path::Path, bpm: f64) -> Result<AnalysisReport, String> {
    analyze_wav_file_with_timing(path, bpm, [4, 4], &[])
}

pub fn analyze_wav_file_with_timing(
    path: &std::path::Path,
    bpm: f64,
    time_signature: [u8; 2],
    tempo_changes: &[daw_core::project::TempoPoint],
) -> Result<AnalysisReport, String> {
    let sr = hound::WavReader::open(path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?
        .spec()
        .sample_rate;
    let (l, r) = daw_core::audio::load_wav_stereo(path, sr).map_err(|e| e.to_string())?;
    Ok(analyze_with_timing(&l, &r, sr, bpm, time_signature, tempo_changes))
}

impl AnalysisReport {
    pub fn to_text(&self) -> String {
        use std::fmt::Write as _;
        let mut s = String::new();
        let _ = writeln!(
            s,
            "duration {:.2}s | peak {:.1} dBFS | RMS loudness {:.1} dBFS{}",
            self.duration_sec,
            self.peak_db,
            self.rms_db,
            if self.clipped_samples > 0 {
                format!(" | CLIPPING: {} samples", self.clipped_samples)
            } else {
                String::new()
            }
        );
        let _ = writeln!(
            s,
            "stereo correlation {:+.2} (+1 mono, 0 wide, <0 phase trouble)",
            self.stereo_correlation
        );
        let _ = writeln!(
            s,
            "spectral balance (avg dB): {}",
            self.bands
                .iter()
                .map(|(n, v)| format!("{n} {v:.0}"))
                .collect::<Vec<_>>()
                .join(" · ")
        );
        let _ = write!(s, "per-bar RMS dBFS:");
        for (bar, v) in &self.bar_rms_db {
            let _ = write!(s, " {bar}:{v:.0}");
        }
        let _ = writeln!(s);
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, sr: u32, secs: f32, amp: f32) -> (Vec<f32>, Vec<f32>) {
        let n = (sr as f32 * secs) as usize;
        let v: Vec<f32> = (0..n)
            .map(|i| (i as f32 / sr as f32 * freq * std::f32::consts::TAU).sin() * amp)
            .collect();
        (v.clone(), v)
    }

    #[test]
    fn fractional_bar_lengths_do_not_create_phantom_bars() {
        let sr = 44100;
        let frames = (daw_core::musical_time::bar_sample(12, 78., sr) - daw_core::musical_time::bar_sample(4, 78., sr)) as usize;
        let signal = vec![0.1; frames];
        assert_eq!(analyze(&signal, &signal, sr, 78.).bar_rms_db.len(), 8);
        let empty = analyze(&[], &[], sr, 78.);
        assert_eq!(empty.duration_sec, 0.);
        assert!(empty.bar_rms_db.is_empty());
    }
    #[test]
    fn sine_minus6_pins_levels_and_band() {
        let sr = 44_100;
        let (l, r) = sine(440.0, sr, 2.0, 0.501); // ≈ -6 dBFS peak
        let rep = analyze(&l, &r, sr, 120.0);
        assert!((rep.peak_db - (-6.0)).abs() < 0.2, "peak {}", rep.peak_db);
        assert!((rep.rms_db - (-9.0)).abs() < 0.5, "rms {}", rep.rms_db);
        assert_eq!(rep.clipped_samples, 0);
        assert!((rep.stereo_correlation - 1.0).abs() < 1e-3, "L==R fully correlated");
        let max_band = rep.bands.iter().max_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
        assert_eq!(max_band.0, "low-mid", "440 Hz dominates low-mid, got {:?}", rep.bands);
    }

    #[test]
    fn clipping_and_silence_map() {
        let sr = 44_100;
        // 1 bar at 120bpm = 2.0s. Bar 1 = clipped, bar 2 = silence.
        let bar = (sr as f32 * 2.0) as usize;
        let mut l = vec![1.5f32; bar];
        l.extend(vec![0.0f32; bar]);
        let r = l.clone();
        let rep = analyze(&l, &r, sr, 120.0);
        assert!(rep.clipped_samples > 0);
        assert_eq!(rep.bar_rms_db.len(), 2, "{:?}", rep.bar_rms_db);
        assert!(rep.bar_rms_db[0].1 > -1.0, "hot bar: {:?}", rep.bar_rms_db);
        assert!(rep.bar_rms_db[1].1 < -90.0, "silent bar: {:?}", rep.bar_rms_db);
        let text = rep.to_text();
        assert!(text.contains("CLIPPING"), "{text}");
    }
}
