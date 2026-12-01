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
