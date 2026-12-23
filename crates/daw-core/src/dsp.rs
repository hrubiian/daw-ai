//! Pure DSP analysis helpers (FFT spectrum) shared by frontends.
pub mod output;
use rustfft::{num_complex::Complex, Fft, FftPlanner};
use std::sync::{Arc, OnceLock};

const SPECTRUM_N: usize = 2048;

fn fft_2048() -> Arc<dyn Fft<f32>> {
    static PLAN: OnceLock<Arc<dyn Fft<f32>>> = OnceLock::new();
    Arc::clone(PLAN.get_or_init(|| FftPlanner::<f32>::new().plan_fft_forward(SPECTRUM_N)))
}

fn hann_2048() -> &'static [f32; SPECTRUM_N] {
    static WIN: OnceLock<[f32; SPECTRUM_N]> = OnceLock::new();
    WIN.get_or_init(|| {
        std::array::from_fn(|n| {
            0.5 - 0.5 * (std::f32::consts::TAU * n as f32 / (SPECTRUM_N as f32 - 1.0)).cos()
        })
    })
}

fn spectrum_bin_ranges(sample_rate: u32, bins: usize, f_min: f32, f_max: f32) -> Vec<(usize, usize)> {
    let nyq = sample_rate as f32 / 2.0;
    let f_max = f_max.min(nyq).max(f_min + 1.0);
    let bin_hz = sample_rate as f32 / SPECTRUM_N as f32;
    (0..bins)
        .map(|b| {
            let lo = f_min * (f_max / f_min).powf(b as f32 / bins as f32);
            let hi = f_min * (f_max / f_min).powf((b + 1) as f32 / bins as f32);
            let k0 = (lo / bin_hz).floor() as usize;
            let k1 = ((hi / bin_hz).ceil() as usize).max(k0 + 1).min(SPECTRUM_N / 2);
            (k0, k1)
        })
        .collect()
}

/// Hann-windowed magnitude spectrum of `samples`, bucketed onto a log frequency
/// axis from `f_min`..`f_max` into `bins` bars, each normalized 0.0..=1.0 by a dB
/// floor. Returns `vec![0.0; bins]` for empty input.
pub fn spectrum(samples: &[f32], sample_rate: u32, bins: usize,
                f_min: f32, f_max: f32, floor_db: f32) -> Vec<f32> {
    if samples.is_empty() || bins == 0 || sample_rate == 0 { return vec![0.0; bins]; }
    // last N samples, zero-padded at the front if fewer
    let mut buf = vec![Complex { re: 0.0f32, im: 0.0f32 }; SPECTRUM_N];
    let hann = hann_2048();
    let take = samples.len().min(SPECTRUM_N);
    let start = samples.len() - take;
    for i in 0..take {
        let idx = SPECTRUM_N - take + i;
        buf[idx].re = samples[start + i] * hann[idx];
    }
    fft_2048().process(&mut buf);

    let norm_div = SPECTRUM_N as f32 / 2.0;
    spectrum_bin_ranges(sample_rate, bins, f_min, f_max)
        .into_iter()
        .map(|(k0, k1)| {
            let mut mag = 0.0f32;
            for c in &buf[k0..k1] {
                mag = mag.max(c.norm() / norm_div);
            }
            let db = 20.0 * (mag.max(1e-9)).log10();
            ((db - floor_db) / -floor_db).clamp(0.0, 1.0)
        })
        .collect()
}

/// Sum `spectrum` across all consecutive `SPECTRUM_N`-sample windows of `mono`,
/// reusing one FFT plan and scratch buffer. Returns `(summed_bins, window_count)`.
pub fn spectrum_sum(
    mono: &[f32],
    sample_rate: u32,
    bins: usize,
    f_min: f32,
    f_max: f32,
    floor_db: f32,
) -> (Vec<f32>, usize) {
    if mono.is_empty() || bins == 0 || sample_rate == 0 {
        return (vec![0.0; bins], 0);
    }
    let fft = fft_2048();
    let hann = hann_2048();
    let ranges = spectrum_bin_ranges(sample_rate, bins, f_min, f_max);
    let mut buf = vec![Complex { re: 0.0f32, im: 0.0f32 }; SPECTRUM_N];
    let mut scratch = vec![Complex { re: 0.0f32, im: 0.0f32 }; fft.get_inplace_scratch_len()];
    let mut acc = vec![0.0f32; bins];
    let mut windows = 0usize;
    let norm_div = SPECTRUM_N as f32 / 2.0;

    for chunk in mono.chunks(SPECTRUM_N) {
        let take = chunk.len();
        let pad = SPECTRUM_N - take;
        buf[..pad].fill(Complex { re: 0.0, im: 0.0 });
        for i in 0..take {
            let idx = pad + i;
            buf[idx] = Complex { re: chunk[i] * hann[idx], im: 0.0 };
        }
        fft.process_with_scratch(&mut buf, &mut scratch);
        for (b, &(k0, k1)) in ranges.iter().enumerate() {
            let mut mag = 0.0f32;
            for c in &buf[k0..k1] {
                mag = mag.max(c.norm() / norm_div);
            }
            let db = 20.0 * (mag.max(1e-9)).log10();
            acc[b] += ((db - floor_db) / -floor_db).clamp(0.0, 1.0);
        }
        windows += 1;
    }
    (acc, windows)
}

/// Welch-averaged linear power spectrum: Hann-windowed `frame`-point FFTs
/// over the signal (50% overlap), averaged; `frame / 2 + 1` bins of
/// `sample_rate / frame` Hz each. All zeros for empty input.
pub fn power_spectrum(samples: &[f32], frame: usize) -> Vec<f32> {
    let bins = frame / 2 + 1;
    let mut acc = vec![0.0f32; bins];
    if samples.is_empty() || frame < 2 {
        return acc;
    }
    let fft = FftPlanner::<f32>::new().plan_fft_forward(frame);
    let window: Vec<f32> = (0..frame)
        .map(|n| 0.5 - 0.5 * (std::f32::consts::TAU * n as f32 / (frame as f32 - 1.0)).cos())
        .collect();
    let hop = frame / 2;
    let mut frames = 0usize;
    let mut start = 0usize;
    loop {
        let mut buf: Vec<Complex<f32>> = (0..frame)
            .map(|n| Complex { re: samples.get(start + n).copied().unwrap_or(0.0) * window[n], im: 0.0 })
            .collect();
        fft.process(&mut buf);
        for (a, c) in acc.iter_mut().zip(&buf) {
            *a += c.norm_sqr();
        }
        frames += 1;
        start += hop;
        if start + frame > samples.len() {
            break;
        }
    }
    for a in &mut acc {
        *a /= frames as f32;
    }
    acc
}

/// Sum of mean stereo energy `(L² + R²) / 2` across interleaved stereo frames,
/// accumulated in `f64` so opposite-polarity stereo signals are not erased.
pub fn stereo_energy_sum(interleaved: &[f32]) -> f64 {
    interleaved
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[l, r]| {
            let l = f64::from(l);
            let r = f64::from(r);
            (l * l + r * r) * 0.5
        })
        .sum()
}

/// Stereo RMS `sqrt(mean((L² + R²) / 2))` over interleaved stereo frames.
pub fn stereo_rms(interleaved: &[f32]) -> f32 {
    let frames = interleaved.len() / 2;
    if frames == 0 {
        return 0.0;
    }
    (stereo_energy_sum(interleaved) / frames as f64).sqrt() as f32
}

/// L/R correlation over interleaved stereo frames: `+1` dual mono, `0` wide or
/// single-sided, `-1` opposite polarity, `+1` on silence.
pub fn stereo_correlation(interleaved: &[f32]) -> f32 {
    let (mut dot, mut l_sq, mut r_sq) = (0.0f64, 0.0f64, 0.0f64);
    for &[l, r] in interleaved.as_chunks::<2>().0 {
        let (l, r) = (f64::from(l), f64::from(r));
        dot += l * r;
        l_sq += l * l;
        r_sq += r * r;
    }
    if l_sq > 1e-12 && r_sq > 1e-12 {
        (dot / (l_sq.sqrt() * r_sq.sqrt())).clamp(-1.0, 1.0) as f32
    } else if l_sq > 1e-12 || r_sq > 1e-12 {
        0.0
    } else {
        1.0
    }
}

/// Sum per-channel linear FFT power `(P_L + P_R) / 2` across consecutive
/// `SPECTRUM_N`-sample windows onto `bins` log-spaced frequency bins. Combines
/// L and R in linear power before any dB conversion, so channel swaps are
/// invariant and opposite-polarity signals retain their true spectral power.
pub fn stereo_power_spectrum_sum(
    left: &[f32],
    right: &[f32],
    sample_rate: u32,
    bins: usize,
    f_min: f32,
    f_max: f32,
) -> (Vec<f64>, usize) {
    let n = left.len().min(right.len());
    if n == 0 || bins == 0 || sample_rate == 0 {
        return (vec![0.0; bins], 0);
    }
    let fft = fft_2048();
    let hann = hann_2048();
    let ranges = spectrum_bin_ranges(sample_rate, bins, f_min, f_max);
    let mut buf_l = vec![Complex { re: 0.0f32, im: 0.0f32 }; SPECTRUM_N];
    let mut buf_r = vec![Complex { re: 0.0f32, im: 0.0f32 }; SPECTRUM_N];
    let mut scratch = vec![Complex { re: 0.0f32, im: 0.0f32 }; fft.get_inplace_scratch_len()];
    let mut acc = vec![0.0f64; bins];
    let mut windows = 0usize;
    let norm_div = f64::from(SPECTRUM_N as f32 / 2.0);
    let inv_norm_sq = 1.0 / (norm_div * norm_div);

    let mut pos = 0usize;
    while pos < n {
        let take = (n - pos).min(SPECTRUM_N);
        let pad = SPECTRUM_N - take;
        buf_l[..pad].fill(Complex { re: 0.0, im: 0.0 });
        buf_r[..pad].fill(Complex { re: 0.0, im: 0.0 });
        for i in 0..take {
            let idx = pad + i;
            let w = hann[idx];
            buf_l[idx] = Complex { re: left[pos + i] * w, im: 0.0 };
            buf_r[idx] = Complex { re: right[pos + i] * w, im: 0.0 };
        }
        fft.process_with_scratch(&mut buf_l, &mut scratch);
        fft.process_with_scratch(&mut buf_r, &mut scratch);
        for (b, &(k0, k1)) in ranges.iter().enumerate() {
            let mut pl = 0.0f64;
            let mut pr = 0.0f64;
            for k in k0..k1 {
                pl = pl.max(f64::from(buf_l[k].norm_sqr()) * inv_norm_sq);
                pr = pr.max(f64::from(buf_r[k].norm_sqr()) * inv_norm_sq);
            }
            acc[b] += (pl + pr) * 0.5;
        }
        windows += 1;
        pos += take;
    }
    (acc, windows)
}

/// Streaming 2048-sample FFT accumulator producing exact parity with
/// `spectrum_sum` (mono-fold dB bins) and `stereo_power_spectrum_sum`
/// (per-channel linear power bins) across arbitrary interleaved stereo chunks.
pub struct StreamingSpectrum {
    fft: Arc<dyn Fft<f32>>,
    ranges: Vec<(usize, usize)>,
    floor_db: f32,
    buf_m: Vec<Complex<f32>>,
    buf_l: Vec<Complex<f32>>,
    buf_r: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    pending_l: Vec<f32>,
    pending_r: Vec<f32>,
    mono_acc: Vec<f32>,
    stereo_acc: Vec<f64>,
    windows: usize,
    enabled: bool,
}

impl StreamingSpectrum {
    pub fn new(
        sample_rate: u32,
        bins: usize,
        f_min: f32,
        f_max: f32,
        floor_db: f32,
    ) -> Self {
        let enabled = bins > 0 && sample_rate > 0;
        let fft = fft_2048();
        let ranges = if enabled {
            spectrum_bin_ranges(sample_rate, bins, f_min, f_max)
        } else {
            Vec::new()
        };
        let scratch_len = fft.get_inplace_scratch_len();
        Self {
            fft,
            ranges,
            floor_db,
            buf_m: vec![Complex { re: 0.0, im: 0.0 }; SPECTRUM_N],
            buf_l: vec![Complex { re: 0.0, im: 0.0 }; SPECTRUM_N],
            buf_r: vec![Complex { re: 0.0, im: 0.0 }; SPECTRUM_N],
            scratch: vec![Complex { re: 0.0, im: 0.0 }; scratch_len],
            pending_l: Vec::with_capacity(SPECTRUM_N),
            pending_r: Vec::with_capacity(SPECTRUM_N),
            mono_acc: vec![0.0f32; bins],
            stereo_acc: vec![0.0f64; bins],
            windows: 0,
            enabled,
        }
    }

    pub fn push_interleaved(&mut self, interleaved: &[f32]) {
        if !self.enabled {
            return;
        }
        let frames = interleaved.as_chunks::<2>().0;
        let mut idx = 0usize;
        while idx < frames.len() {
            let need = SPECTRUM_N - self.pending_l.len();
            let take = need.min(frames.len() - idx);
            for &[l, r] in &frames[idx..idx + take] {
                self.pending_l.push(l);
                self.pending_r.push(r);
            }
            idx += take;
            if self.pending_l.len() == SPECTRUM_N {
                self.process_pending();
            }
        }
    }

    fn process_pending(&mut self) {
        let take = self.pending_l.len();
        if take == 0 {
            return;
        }
        let hann = hann_2048();
        let pad = SPECTRUM_N - take;
        let zero = Complex { re: 0.0f32, im: 0.0f32 };
        self.buf_m[..pad].fill(zero);
        self.buf_l[..pad].fill(zero);
        self.buf_r[..pad].fill(zero);
        for i in 0..take {
            let idx = pad + i;
            let w = hann[idx];
            let l = self.pending_l[i];
            let r = self.pending_r[i];
            self.buf_m[idx] = Complex { re: (l + r) * 0.5 * w, im: 0.0 };
            self.buf_l[idx] = Complex { re: l * w, im: 0.0 };
            self.buf_r[idx] = Complex { re: r * w, im: 0.0 };
        }
        self.pending_l.clear();
        self.pending_r.clear();

        self.fft.process_with_scratch(&mut self.buf_m, &mut self.scratch);
        self.fft.process_with_scratch(&mut self.buf_l, &mut self.scratch);
        self.fft.process_with_scratch(&mut self.buf_r, &mut self.scratch);

        let norm_div_f32 = SPECTRUM_N as f32 / 2.0;
        let norm_div_f64 = f64::from(norm_div_f32);
        let inv_norm_sq = 1.0 / (norm_div_f64 * norm_div_f64);
        let floor_db = self.floor_db;

        for (b, &(k0, k1)) in self.ranges.iter().enumerate() {
            let mut mag = 0.0f32;
            let mut pl = 0.0f64;
            let mut pr = 0.0f64;
            for k in k0..k1 {
                mag = mag.max(self.buf_m[k].norm() / norm_div_f32);
                pl = pl.max(f64::from(self.buf_l[k].norm_sqr()) * inv_norm_sq);
                pr = pr.max(f64::from(self.buf_r[k].norm_sqr()) * inv_norm_sq);
            }
            let db = 20.0 * (mag.max(1e-9)).log10();
            self.mono_acc[b] += ((db - floor_db) / -floor_db).clamp(0.0, 1.0);
            self.stereo_acc[b] += (pl + pr) * 0.5;
        }
        self.windows += 1;
    }

    /// Flush any final partial window and return `(mono_acc, stereo_acc, windows)`.
    pub fn finish(mut self) -> (Vec<f32>, Vec<f64>, usize) {
        if self.enabled && !self.pending_l.is_empty() {
            self.process_pending();
        }
        (self.mono_acc, self.stereo_acc, self.windows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_spectrum_peaks_at_the_sine_bin() {
        // 1 kHz at 44.1 kHz, 2048-point frames: bin 1000 / (44100 / 2048) ≈ 46.4.
        let x: Vec<f32> = (0..8192).map(|i| (std::f32::consts::TAU * 1000.0 * i as f32 / 44_100.0).sin()).collect();
        let p = power_spectrum(&x, 2048);
        assert_eq!(p.len(), 1025);
        let peak = p.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap().0;
        assert!((45..=48).contains(&peak), "peak bin {peak}");
        assert!(power_spectrum(&[], 2048).iter().all(|v| *v == 0.0));
    }

    #[test]
    fn stereo_energy_distinguishes_dual_mono_single_sided_silent_and_inverted() {
        let sr = 44_100usize;
        let frames = sr * 2;
        let amp = 8192.0f32 / 32768.0; // 0.25 -> sine RMS = 0.25 / sqrt(2) ≈ -15.05 dBFS
        let sine: Vec<f32> = (0..frames)
            .map(|i| amp * (std::f32::consts::TAU * 440.0 * i as f32 / sr as f32).sin())
            .collect();

        let dual_mono: Vec<f32> = sine.iter().flat_map(|&s| [s, s]).collect();
        let single_sided: Vec<f32> = sine.iter().flat_map(|&s| [s, 0.0]).collect();
        let silent = vec![0.0f32; frames * 2];
        let inverted: Vec<f32> = sine.iter().flat_map(|&s| [s, -s]).collect();

        let db = |x: f32| 20.0 * x.max(1e-7).log10();
        let dm_db = db(stereo_rms(&dual_mono));
        let ss_db = db(stereo_rms(&single_sided));
        let inv_db = db(stereo_rms(&inverted));

        assert!((dm_db - (-15.05)).abs() < 0.05, "dual mono {dm_db}");
        assert!((inv_db - (-15.05)).abs() < 0.05, "inverted {inv_db}");
        assert!((ss_db - (dm_db - 3.01)).abs() < 0.05, "single-sided {ss_db}");
        assert_eq!(stereo_rms(&silent), 0.0);

        assert!((stereo_correlation(&dual_mono) - 1.0).abs() < 1e-4);
        assert!(stereo_correlation(&single_sided).abs() < 1e-4);
        assert!((stereo_correlation(&silent) - 1.0).abs() < 1e-4);
        assert!((stereo_correlation(&inverted) - (-1.0)).abs() < 1e-4);

        // Per-channel linear-power spectrum: channel-swap invariant, silence = 0,
        // inverted matches dual mono.
        let neg: Vec<f32> = sine.iter().map(|&s| -s).collect();
        let zeros = vec![0.0f32; frames];
        let (p_lr, w_lr) = stereo_power_spectrum_sum(&sine, &zeros, sr as u32, 64, 20.0, 16_000.0);
        let (p_rl, w_rl) = stereo_power_spectrum_sum(&zeros, &sine, sr as u32, 64, 20.0, 16_000.0);
        assert_eq!(w_lr, w_rl);
        assert_eq!(p_lr, p_rl, "channel swap must be exact");
        let (p_inv, _) = stereo_power_spectrum_sum(&sine, &neg, sr as u32, 64, 20.0, 16_000.0);
        let (p_dm, _) = stereo_power_spectrum_sum(&sine, &sine, sr as u32, 64, 20.0, 16_000.0);
        for (a, b) in p_inv.iter().zip(&p_dm) {
            assert!((a - b).abs() < 1e-9, "inverted vs dual-mono linear power mismatch: {a} vs {b}");
        }
        let (p_sil, _) = stereo_power_spectrum_sum(&zeros, &zeros, sr as u32, 64, 20.0, 16_000.0);
        assert!(p_sil.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn spectrum_empty_is_zeros() {
        assert_eq!(spectrum(&[], 48000, 32, 20.0, 20000.0, -60.0), vec![0.0; 32]);
    }

    #[test]
    fn spectrum_len_and_range() {
        let s: Vec<f32> = (0..4096).map(|i| (i as f32 * 0.1).sin() * 0.5).collect();
        let out = spectrum(&s, 48000, 48, 20.0, 20000.0, -60.0);
        assert_eq!(out.len(), 48);
        assert!(out.iter().all(|v| *v >= 0.0 && *v <= 1.0));
    }

    #[test]
    fn spectrum_sum_matches_chunked_spectrum_average() {
        let sr = 44_100u32;
        let s: Vec<f32> = (0..5000)
            .map(|i| (std::f32::consts::TAU * 660.0 * i as f32 / sr as f32).sin() * 0.4)
            .collect();
        let (acc, wins) = spectrum_sum(&s, sr, 64, 20.0, 16_000.0, -90.0);
        assert_eq!(wins, 3);
        let mut ref_acc = vec![0.0f32; 64];
        for chunk in s.chunks(2048) {
            let sp = spectrum(chunk, sr, 64, 20.0, 16_000.0, -90.0);
            for (a, b) in ref_acc.iter_mut().zip(sp) {
                *a += b;
            }
        }
        for (a, b) in acc.iter().zip(ref_acc) {
            assert!((a - b).abs() < 1e-5, "mismatch {a} vs {b}");
        }
        assert_eq!(spectrum_sum(&[], sr, 64, 20.0, 16_000.0, -90.0), (vec![0.0; 64], 0));
    }

    #[test]
    fn spectrum_sine_peaks_in_its_band() {
        let sr = 48000u32;
        let freq = 1000.0f32;
        let s: Vec<f32> = (0..4096)
            .map(|i| (std::f32::consts::TAU * freq * i as f32 / sr as f32).sin())
            .collect();
        let bins = 48;
        let (f_min, f_max) = (20.0f32, 20000.0f32);
        let out = spectrum(&s, sr, bins, f_min, f_max, -60.0);
        // bucket index whose band contains `freq`
        let peak = (0..bins).max_by(|&a, &b| out[a].partial_cmp(&out[b]).unwrap()).unwrap();
        let lo = f_min * (f_max / f_min).powf(peak as f32 / bins as f32);
        let hi = f_min * (f_max / f_min).powf((peak + 1) as f32 / bins as f32);
        assert!(lo <= freq && freq <= hi, "peak band [{lo},{hi}] should contain {freq}");
        assert!(out[peak] > 0.5, "1kHz sine should be strong, got {}", out[peak]);
    }
}
