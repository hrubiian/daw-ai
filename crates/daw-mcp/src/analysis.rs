//! Deterministic "listening": numeric analysis of rendered audio.
//! LLMs can't hear — this turns a WAV into peak/RMS/clipping, a per-bar
//! loudness map, stereo width, and a 7-band spectral balance.

#[derive(Clone, Debug, serde::Serialize)]
pub struct AnalysisReport {
    pub duration_sec: f64,
    pub peak_db: f32,
    pub rms_db: f32,
    pub clipped_samples: usize,
    /// (bar number starting at 1, RMS dBFS) — empty/overloaded bars at a glance.
    pub bar_rms_db: Vec<(u32, f32)>,
    /// L/R correlation: +1 mono … 0 wide … −1 phase trouble.
    pub stereo_correlation: f32,
    /// Legacy mono-fold 7-band spectral balance (band name, avg dB) — sub → air.
    pub bands: Vec<(&'static str, f32)>,
    /// Per-channel stereo linear-power 7-band balance (band name, dB) — sub → air.
    pub stereo_bands: Vec<(&'static str, f32)>,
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

/// Accumulate per-channel linear FFT power `(P_L + P_R) / 2` across windows.
pub fn spectral_stereo_sum(left: &[f32], right: &[f32], sample_rate: u32) -> (Vec<f64>, usize) {
    daw_core::dsp::stereo_power_spectrum_sum(left, right, sample_rate, SPEC_BINS, SPEC_F_LO, SPEC_F_HI)
}

/// Convert accumulated per-channel linear power bins into the 7-band dB balance
/// by averaging linear power per band before converting to dB (never summing dB).
pub fn spectral_stereo_bands_from_sum(acc: &[f64], windows: usize) -> Vec<(&'static str, f32)> {
    if windows == 0 {
        return BANDS.iter().map(|(name, _, _)| (*name, SPEC_FLOOR_DB)).collect();
    }
    let inv_win = 1.0 / windows as f64;
    BANDS
        .iter()
        .zip(band_bin_slots())
        .map(|((name, _, _), indices)| {
            if indices.is_empty() {
                (*name, SPEC_FLOOR_DB)
            } else {
                let mean_power: f64 = indices
                    .iter()
                    .map(|&i| acc.get(i).copied().unwrap_or(0.0) * inv_win)
                    .sum::<f64>()
                    / indices.len() as f64;
                let db_val = if mean_power <= 1e-9 {
                    SPEC_FLOOR_DB
                } else {
                    (10.0 * mean_power.log10() as f32).max(SPEC_FLOOR_DB)
                };
                (*name, db_val)
            }
        })
        .collect()
}

/// Per-channel stereo linear-power 7-band balance (sub -> air).
pub fn spectral_stereo_bands(left: &[f32], right: &[f32], sample_rate: u32) -> Vec<(&'static str, f32)> {
    let (acc, windows) = spectral_stereo_sum(left, right, sample_rate);
    spectral_stereo_bands_from_sum(&acc, windows)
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

    // 7-band spectral balance: preserve legacy mono-fold bands for existing
    // snapshot baselines and compute per-channel linear-power stereo bands.
    let mono: Vec<f32> = (0..n).map(|i| (l[i] + r[i]) / 2.0).collect();
    let bands = spectral_bands(&mono, sample_rate);
    let stereo_bands = spectral_stereo_bands(&l[..n], &r[..n], sample_rate);

    AnalysisReport {
        duration_sec: n as f64 / sample_rate.max(1) as f64,
        peak_db: db(peak),
        rms_db: db(rms),
        clipped_samples: clipped,
        bar_rms_db,
        stereo_correlation: corr,
        bands,
        stereo_bands,
    }
}

/// Streaming stereo analyzer accumulating peaks, RMS, clipping, stereo
/// correlation, per-bar RMS across tempo changes, and both mono-fold and
/// stereo-power 7-band spectra over arbitrary interleaved stereo chunks.
pub struct ChunkedAnalyzer {
    sample_rate: u32,
    bpm: f64,
    time_signature: [u8; 2],
    tempo_changes: Vec<daw_core::project::TempoPoint>,
    first_bar: u32,
    frames: usize,
    peak: f32,
    sum_sq: f64,
    clipped: usize,
    dot: f64,
    l_sq: f64,
    r_sq: f64,
    bars_enabled: bool,
    origin: u64,
    cur_bi: u32,
    cur_bar_lo: usize,
    cur_bar_hi: usize,
    cur_bar_energy: f64,
    bar_rms_db: Vec<(u32, f32)>,
    spectrum: daw_core::dsp::StreamingSpectrum,
}

impl ChunkedAnalyzer {
    pub fn new(
        sample_rate: u32,
        bpm: f64,
        time_signature: [u8; 2],
        tempo_changes: &[daw_core::project::TempoPoint],
        first_bar: u32,
    ) -> Self {
        let bpm = bpm.max(1.0);
        let bar_sec = daw_core::musical_time::seconds_per_bar_for(bpm, time_signature);
        let bars_enabled = bar_sec * sample_rate as f64 >= 1.0 && sample_rate > 0;
        let origin = if bars_enabled {
            daw_core::musical_time::bar_sample_map(
                first_bar,
                bpm,
                time_signature,
                tempo_changes,
                sample_rate,
            )
        } else {
            0
        };
        let cur_bar_hi = if bars_enabled {
            daw_core::musical_time::bar_sample_map(
                first_bar + 1,
                bpm,
                time_signature,
                tempo_changes,
                sample_rate,
            )
            .saturating_sub(origin) as usize
        } else {
            0
        };
        Self {
            sample_rate,
            bpm,
            time_signature,
            tempo_changes: tempo_changes.to_vec(),
            first_bar,
            frames: 0,
            peak: 0.0,
            sum_sq: 0.0,
            clipped: 0,
            dot: 0.0,
            l_sq: 0.0,
            r_sq: 0.0,
            bars_enabled,
            origin,
            cur_bi: 0,
            cur_bar_lo: 0,
            cur_bar_hi,
            cur_bar_energy: 0.0,
            bar_rms_db: Vec::new(),
            spectrum: daw_core::dsp::StreamingSpectrum::new(
                sample_rate,
                SPEC_BINS,
                SPEC_F_LO,
                SPEC_F_HI,
                SPEC_FLOOR_DB,
            ),
        }
    }

    pub fn push_interleaved(&mut self, interleaved: &[f32]) {
        self.spectrum.push_interleaved(interleaved);
        for &[a, b] in interleaved.as_chunks::<2>().0 {
            self.peak = self.peak.max(a.abs()).max(b.abs());
            let (af, bf) = (f64::from(a), f64::from(b));
            let frame_e = (af * af + bf * bf) * 0.5;
            self.sum_sq += frame_e;
            if a.abs() >= 0.999 || b.abs() >= 0.999 {
                self.clipped += 1;
            }
            self.dot += af * bf;
            self.l_sq += af * af;
            self.r_sq += bf * bf;

            if self.bars_enabled {
                while self.frames >= self.cur_bar_hi {
                    if self.cur_bar_hi > self.cur_bar_lo {
                        let len = (self.cur_bar_hi - self.cur_bar_lo) as f64;
                        self.bar_rms_db.push((
                            self.first_bar + self.cur_bi + 1,
                            db((self.cur_bar_energy / len).sqrt() as f32),
                        ));
                    }
                    self.cur_bi += 1;
                    self.cur_bar_lo = self.cur_bar_hi;
                    self.cur_bar_hi = daw_core::musical_time::bar_sample_map(
                        self.first_bar + self.cur_bi + 1,
                        self.bpm,
                        self.time_signature,
                        &self.tempo_changes,
                        self.sample_rate,
                    )
                    .saturating_sub(self.origin) as usize;
                    self.cur_bar_energy = 0.0;
                    if self.cur_bar_hi <= self.cur_bar_lo {
                        self.bars_enabled = false;
                        break;
                    }
                }
                if self.bars_enabled {
                    self.cur_bar_energy += frame_e;
                }
            }
            self.frames += 1;
        }
    }

    pub fn finish(mut self) -> AnalysisReport {
        if self.bars_enabled {
            let rem = self.frames.saturating_sub(self.cur_bar_lo);
            if rem > 0 && !(self.cur_bi > 0 && rem <= 1) {
                self.bar_rms_db.push((
                    self.first_bar + self.cur_bi + 1,
                    db((self.cur_bar_energy / rem as f64).sqrt() as f32),
                ));
            }
        }
        let rms = (self.sum_sq / self.frames.max(1) as f64).sqrt() as f32;
        let corr = if self.l_sq > 1e-12 && self.r_sq > 1e-12 {
            (self.dot / (self.l_sq.sqrt() * self.r_sq.sqrt())) as f32
        } else {
            1.0
        };
        let (mono_acc, stereo_acc, windows) = self.spectrum.finish();
        let bands = spectral_bands_from_sum(&mono_acc, windows);
        let stereo_bands = spectral_stereo_bands_from_sum(&stereo_acc, windows);
        AnalysisReport {
            duration_sec: self.frames as f64 / self.sample_rate.max(1) as f64,
            peak_db: db(self.peak),
            rms_db: db(rms),
            clipped_samples: self.clipped,
            bar_rms_db: self.bar_rms_db,
            stereo_correlation: corr,
            bands,
            stereo_bands,
        }
    }
}

/// Analyze interleaved stereo f32 samples directly without splitting into
/// separate full-length channel buffers.
pub(crate) fn analyze_interleaved_from_bar_with_timing(
    interleaved: &[f32],
    sample_rate: u32,
    bpm: f64,
    time_signature: [u8; 2],
    tempo_changes: &[daw_core::project::TempoPoint],
    first_bar: u32,
) -> AnalysisReport {
    let mut analyzer = ChunkedAnalyzer::new(sample_rate, bpm, time_signature, tempo_changes, first_bar);
    analyzer.push_interleaved(interleaved);
    analyzer.finish()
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
            "stereo correlation {:+.2} (+1 mono, 0 wide, <0 phase trouble){}",
            self.stereo_correlation,
            if self.rms_db > -80.0 && self.stereo_correlation < -0.5 {
                " | WARNING: mono cancellation (audible in stereo, cancels in mono)"
            } else {
                ""
            }
        );
        let _ = writeln!(
            s,
            "spectral balance (mono fold avg dB): {}",
            self.bands
                .iter()
                .map(|(n, v)| format!("{n} {v:.0}"))
                .collect::<Vec<_>>()
                .join(" · ")
        );
        let _ = writeln!(
            s,
            "spectral balance (stereo power dB): {}",
            self.stereo_bands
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

    #[test]
    fn range_origin_matches_full_render_across_step_ramp_constant_and_tail() {
        use daw_core::musical_time::{bar_sample_map, TempoPoint};
        let sr = 44_100u32;
        let ts = [4, 4];

        // 1. Probe fixture: 120 -> 60 BPM step at tick 1920 (bar 4); range [4, 6) = 8 s,
        // two bars labeled 5 and 6 matching slicing the full [0, 6) render.
        let step = [TempoPoint { tick: 1920, bpm: 60.0, ramp: false }];
        let b4 = bar_sample_map(4, 120.0, ts, &step, sr) as usize;
        let b5 = bar_sample_map(5, 120.0, ts, &step, sr) as usize;
        let b6 = bar_sample_map(6, 120.0, ts, &step, sr) as usize;
        assert_eq!(b6 - b4, 8 * sr as usize);
        let mut full = vec![0.05f32; b6];
        for s in &mut full[b4..b5] { *s = 0.25; }
        for s in &mut full[b5..b6] { *s = 0.50; }
        let full_rep = analyze_from_bar_with_timing(&full, &full, sr, 120.0, ts, &step, 0);
        let slice_rep = analyze_from_bar_with_timing(&full[b4..b6], &full[b4..b6], sr, 120.0, ts, &step, 4);
        assert!((slice_rep.duration_sec - 8.0).abs() < 1e-6);
        assert_eq!(slice_rep.bar_rms_db.len(), 2);
        assert_eq!(slice_rep.bar_rms_db[0].0, 5);
        assert_eq!(slice_rep.bar_rms_db[1].0, 6);
        assert!((slice_rep.bar_rms_db[0].1 - full_rep.bar_rms_db[4].1).abs() < 1e-4);
        assert!((slice_rep.bar_rms_db[1].1 - full_rep.bar_rms_db[5].1).abs() < 1e-4);

        // 2. Tempo ramp from 120 to 80 BPM across ticks 960..2880 (bars 2..6).
        let ramp = [
            TempoPoint { tick: 960, bpm: 120.0, ramp: false },
            TempoPoint { tick: 2880, bpm: 80.0, ramp: true },
        ];
        let r3 = bar_sample_map(3, 120.0, ts, &ramp, sr) as usize;
        let r5 = bar_sample_map(5, 120.0, ts, &ramp, sr) as usize;
        let mut ramp_full = vec![0.1f32; r5];
        for (i, s) in ramp_full[r3..r5].iter_mut().enumerate() {
            *s = if i < (r5 - r3) / 2 { 0.2 } else { 0.4 };
        }
        let full_ramp = analyze_from_bar_with_timing(&ramp_full, &ramp_full, sr, 120.0, ts, &ramp, 0);
        let range_ramp = analyze_from_bar_with_timing(&ramp_full[r3..r5], &ramp_full[r3..r5], sr, 120.0, ts, &ramp, 3);
        assert_eq!(range_ramp.bar_rms_db.len(), 2);
        assert_eq!((range_ramp.bar_rms_db[0].0, range_ramp.bar_rms_db[1].0), (4, 5));
        assert!((range_ramp.bar_rms_db[0].1 - full_ramp.bar_rms_db[3].1).abs() < 1e-4);
        assert!((range_ramp.bar_rms_db[1].1 - full_ramp.bar_rms_db[4].1).abs() < 1e-4);

        // 3. Nonzero start at fractional constant tempo (78 BPM) + whole-song tail.
        let c4 = bar_sample_map(4, 78.0, ts, &[], sr) as usize;
        let c6 = bar_sample_map(6, 78.0, ts, &[], sr) as usize;
        let sig = vec![0.2f32; c6 - c4];
        let const_rep = analyze_from_bar_with_timing(&sig, &sig, sr, 78.0, ts, &[], 4);
        assert_eq!(const_rep.bar_rms_db.len(), 2);
        assert_eq!((const_rep.bar_rms_db[0].0, const_rep.bar_rms_db[1].0), (5, 6));

        // Whole-song with an extra 0.5-bar reverb tail starts at bar 1 and includes the tail bar.
        let b2 = bar_sample_map(2, 120.0, ts, &[], sr) as usize;
        let tail = vec![0.05f32; b2 + sr as usize];
        let tail_rep = analyze_from_bar_with_timing(&tail, &tail, sr, 120.0, ts, &[], 0);
        assert_eq!(tail_rep.bar_rms_db.len(), 3);
        assert_eq!(tail_rep.bar_rms_db[0].0, 1);
        assert_eq!(tail_rep.bar_rms_db[2].0, 3);
    }

    #[test]
    fn stereo_bands_detect_inverted_tone_silence_and_channel_swaps() {
        let sr = 44_100;
        let (l, _) = sine(440.0, sr, 2.0, 0.25);
        let neg: Vec<f32> = l.iter().map(|&x| -x).collect();
        let zeros = vec![0.0f32; l.len()];

        // Opposite-polarity 440 Hz tone: mono-fold bands collapse to floor, stereo bands peak in low-mid.
        let inv = analyze(&l, &neg, sr, 120.0);
        assert!((inv.rms_db - (-15.05)).abs() < 0.1, "rms {}", inv.rms_db);
        assert!(inv.stereo_correlation < -0.99);
        assert!(inv.bands.iter().all(|(_, v)| *v <= SPEC_FLOOR_DB + 0.1), "mono fold cancelled: {:?}", inv.bands);
        let max_stereo = inv.stereo_bands.iter().max_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
        assert_eq!(max_stereo.0, "low-mid", "got {:?}", inv.stereo_bands);
        assert!(max_stereo.1 > -35.0, "expected strong low-mid energy, got {:?}", inv.stereo_bands);
        let text = inv.to_text();
        assert!(text.contains("mono fold avg dB") && text.contains("stereo power dB"), "{text}");
        assert!(text.contains("mono cancellation"), "{text}");

        // Silence -> all stereo bands at floor.
        let sil = analyze(&zeros, &zeros, sr, 120.0);
        assert!(sil.stereo_bands.iter().all(|(_, v)| (*v - SPEC_FLOOR_DB).abs() < 1e-4));

        // Channel swap produces identical stereo bands.
        let left_only = analyze(&l, &zeros, sr, 120.0);
        let right_only = analyze(&zeros, &l, sr, 120.0);
        assert_eq!(left_only.stereo_bands, right_only.stereo_bands);
    }

    #[test]
    fn chunked_analyzer_matches_batch_across_128_257_1024_and_irregular_chunks() {
        use daw_core::musical_time::{bar_sample_map, TempoPoint};
        let sr = 44_100u32;
        let ts = [4, 4];
        let tempo_changes = [
            TempoPoint { tick: 960, bpm: 120.0, ramp: false },
            TempoPoint { tick: 1920, bpm: 90.0, ramp: true },
        ];
        let b2 = bar_sample_map(2, 120.0, ts, &tempo_changes, sr) as usize;
        let b5 = bar_sample_map(5, 120.0, ts, &tempo_changes, sr) as usize;
        let n = (b5 - b2) + 777; // includes a partial tail bar + non-2048 FFT remainder
        let mut l = Vec::with_capacity(n);
        let mut r = Vec::with_capacity(n);
        let mut interleaved = Vec::with_capacity(n * 2);
        for i in 0..n {
            let t = i as f32 / sr as f32;
            let lv = (std::f32::consts::TAU * 220.0 * t).sin() * 0.35
                + (std::f32::consts::TAU * 3200.0 * t).sin() * 0.12;
            let rv = (std::f32::consts::TAU * 220.0 * t).cos() * 0.30
                + (std::f32::consts::TAU * 8500.0 * t).sin() * 0.08;
            l.push(lv);
            r.push(rv);
            interleaved.push(lv);
            interleaved.push(rv);
        }

        let reference = analyze_from_bar_with_timing(&l, &r, sr, 120.0, ts, &tempo_changes, 2);

        let chunk_schedules: &[&[usize]] = &[
            &[128],
            &[257],
            &[1024],
            &[1, 3, 17, 513, 2048, 2049, 64, 777],
        ];
        for schedule in chunk_schedules {
            let mut acc = ChunkedAnalyzer::new(sr, 120.0, ts, &tempo_changes, 2);
            let mut pos = 0usize;
            let mut step = 0usize;
            while pos < n {
                let frames = schedule[step % schedule.len()].min(n - pos);
                acc.push_interleaved(&interleaved[pos * 2..(pos + frames) * 2]);
                pos += frames;
                step += 1;
            }
            let got = acc.finish();
            assert!((got.duration_sec - reference.duration_sec).abs() < 1e-9);
            assert!((got.peak_db - reference.peak_db).abs() <= 0.01);
            assert!((got.rms_db - reference.rms_db).abs() <= 0.01);
            assert_eq!(got.clipped_samples, reference.clipped_samples);
            assert!((got.stereo_correlation - reference.stereo_correlation).abs() <= 1e-4);
            assert_eq!(got.bar_rms_db.len(), reference.bar_rms_db.len());
            for (a, b) in got.bar_rms_db.iter().zip(&reference.bar_rms_db) {
                assert_eq!(a.0, b.0);
                assert!((a.1 - b.1).abs() <= 0.01, "bar {} mismatch: {} vs {}", a.0, a.1, b.1);
            }
            for ((na, va), (nb, vb)) in got.bands.iter().zip(&reference.bands) {
                assert_eq!(na, nb);
                assert!((va - vb).abs() <= 0.01, "band {na} mismatch: {va} vs {vb}");
            }
            for ((na, va), (nb, vb)) in got.stereo_bands.iter().zip(&reference.stereo_bands) {
                assert_eq!(na, nb);
                assert!((va - vb).abs() <= 0.01, "stereo band {na} mismatch: {va} vs {vb}");
            }
        }
    }
}
