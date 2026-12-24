//! Pure-Rust live guitar onset, tempo, feel, and downbeat-phase estimator.

use crate::musical_time::TICKS_PER_BAR;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::f32::consts::TAU;

const HOP_SIZE: usize = 512;
const WINDOW_SECONDS: f64 = 8.0;
const LOG_SCALE: f32 = 1e-3;
const MIN_RMS: f32 = 1e-3;
const MIN_NOVELTY: f32 = 0.30;
const MIN_ONSET_GAP_SEC: f64 = 0.10;
const BPM_MIN: f64 = 70.0;
const BPM_MAX: f64 = 170.0;
const BPM_STEP: f64 = 0.5;
const LOCK_CONFIDENCE_THRESHOLD: f32 = 0.55;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrooveDensity {
    Sparse,
    Eighths,
    Busy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrooveFeel {
    Straight,
    Swung,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClockEstimate {
    pub bpm: Option<f64>,
    pub confidence: f32,
    pub density: GrooveDensity,
    pub feel: GrooveFeel,
    pub beat_count: usize,
}

#[derive(Debug, Clone, Copy)]
struct HopRecord {
    frame: u64,
    onset_offset: usize,
    novelty: f32,
}

#[derive(Debug, Clone, Copy)]
struct Onset {
    frame: u64,
    strength: f32,
}

#[derive(Debug, Clone)]
struct AnalyzedClock {
    estimate: ClockEstimate,
    downbeat_anchor: Option<f64>,
    period_frames: Option<f64>,
}

pub struct LiveClockEstimator {
    sample_rate: u32,
    lpf_alpha: f32,
    lp_state: f32,
    prev_sample: f32,
    prev_log_low: f32,
    prev_log_high: f32,
    prev_log_diff: f32,
    pending: Vec<f32>,
    pending_start_frame: Option<u64>,
    hops: VecDeque<HopRecord>,
    onsets: VecDeque<Onset>,
    latest_frame: u64,
    hop_index: u64,
    /// Quarter-note beats per bar of the song being played.
    beats_per_bar: f64,
}

impl LiveClockEstimator {
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.max(8_000);
        let lpf_alpha = 1.0 - (-TAU * 400.0 / sr as f32).exp();
        Self {
            sample_rate: sr,
            lpf_alpha,
            lp_state: 0.0,
            prev_sample: 0.0,
            prev_log_low: 0.0,
            prev_log_high: 0.0,
            prev_log_diff: 0.0,
            pending: Vec::with_capacity(HOP_SIZE * 2),
            pending_start_frame: None,
            hops: VecDeque::with_capacity(128),
            onsets: VecDeque::with_capacity(64),
            latest_frame: 0,
            hop_index: 0,
            beats_per_bar: 4.0,
        }
    }

    /// Set the song's meter, which decides how many beats lie between downbeats.
    pub fn set_time_signature(&mut self, [numerator, denominator]: [u8; 2]) {
        self.beats_per_bar = f64::from(numerator.max(1)) * 4.0 / f64::from(denominator.max(1));
    }

    pub fn push_samples(&mut self, samples: &[f32], start_frame: u64) {
        if samples.is_empty() {
            return;
        }
        if let Some(pending_start) = self.pending_start_frame {
            let expected = pending_start.saturating_add(self.pending.len() as u64);
            if expected != start_frame {
                self.pending.clear();
                self.pending_start_frame = Some(start_frame);
                if start_frame.abs_diff(expected) > HOP_SIZE as u64 {
                    self.lp_state = 0.0;
                    self.prev_sample = 0.0;
                    self.prev_log_low = 0.0;
                    self.prev_log_high = 0.0;
                    self.prev_log_diff = 0.0;
                }
            }
        } else {
            self.pending_start_frame = Some(start_frame);
        }

        self.pending.extend_from_slice(samples);
        while self.pending.len() >= HOP_SIZE {
            let hop_frame = self.pending_start_frame.unwrap_or(start_frame);
            let mut hop = [0.0f32; HOP_SIZE];
            hop.copy_from_slice(&self.pending[..HOP_SIZE]);
            self.pending.drain(..HOP_SIZE);
            self.pending_start_frame = Some(hop_frame.saturating_add(HOP_SIZE as u64));
            self.process_hop(&hop, hop_frame);
        }
    }

    pub fn estimate(&self) -> ClockEstimate {
        self.analyze().estimate
    }

    pub fn predict_next_downbeat_frame(&self, now_frame: u64) -> Option<u64> {
        let analyzed = self.analyze();
        let (Some(_), Some(anchor), Some(period)) = (
            analyzed.estimate.bpm,
            analyzed.downbeat_anchor,
            analyzed.period_frames,
        ) else {
            return None;
        };
        let bar_frames = period * self.beats_per_bar;
        let k = ((now_frame as f64 - anchor) / bar_frames).ceil();
        let pred = anchor + k * bar_frames;
        Some(pred.max(0.0).round() as u64)
    }

    pub fn recent_quantized_onsets(&self, bars: u32, bpm: f64) -> Vec<u32> {
        if bars == 0 || !bpm.is_finite() || bpm <= 0.0 || self.onsets.is_empty() {
            return Vec::new();
        }
        let bar_frames = self.sample_rate as f64 * 60.0 * 4.0 / bpm;
        let total_ticks = bars.saturating_mul(TICKS_PER_BAR);
        let step_ticks = (TICKS_PER_BAR / 16).max(1);
        let window_frames = bar_frames * bars as f64;
        let window_end = self.latest_frame as f64;
        let window_start = (window_end - window_frames).max(0.0);

        let anchor = self
            .onsets
            .iter()
            .find(|o| o.frame as f64 >= window_start)
            .map(|o| o.frame as f64)
            .unwrap_or(window_start);

        let mut ticks: Vec<u32> = self
            .onsets
            .iter()
            .filter(|o| o.frame as f64 >= anchor && o.frame as f64 <= anchor + window_frames)
            .filter_map(|o| {
                let rel_bars = (o.frame as f64 - anchor) / bar_frames;
                let raw_tick = (rel_bars * TICKS_PER_BAR as f64).round() as i64;
                let quant = ((raw_tick + (step_ticks as i64 / 2)) / step_ticks as i64)
                    * step_ticks as i64;
                if quant >= 0 && (quant as u32) < total_ticks {
                    Some(quant as u32)
                } else {
                    None
                }
            })
            .collect();
        ticks.sort_unstable();
        ticks.dedup();
        ticks
    }

    fn process_hop(&mut self, hop: &[f32; HOP_SIZE], hop_frame: u64) {
        let mut sum_low = 0.0f32;
        let mut sum_high = 0.0f32;
        let mut sum_diff = 0.0f32;
        let mut sum_sq = 0.0f32;
        let mut max_abs = 0.0f32;

        for &raw in hop {
            let x = if raw.is_finite() { raw } else { 0.0 };
            self.lp_state += self.lpf_alpha * (x - self.lp_state);
            let hp = x - self.lp_state;
            let diff = x - self.prev_sample;
            self.prev_sample = x;

            sum_low += self.lp_state * self.lp_state;
            sum_high += hp * hp;
            sum_diff += diff * diff;
            sum_sq += x * x;
            let a = x.abs();
            if a > max_abs {
                max_abs = a;
            }
        }

        let inv_n = 1.0 / HOP_SIZE as f32;
        let rms = (sum_sq * inv_n).sqrt();
        let novelty = if rms < MIN_RMS {
            self.prev_log_low = 0.0;
            self.prev_log_high = 0.0;
            self.prev_log_diff = 0.0;
            0.0
        } else {
            let ll = (1.0 + (sum_low * inv_n) / LOG_SCALE).ln();
            let lh = (1.0 + (sum_high * inv_n) / LOG_SCALE).ln();
            let ld = (1.0 + (sum_diff * inv_n) / LOG_SCALE).ln();
            let nov = 0.35 * (ll - self.prev_log_low).max(0.0)
                + 0.40 * (lh - self.prev_log_high).max(0.0)
                + 0.25 * (ld - self.prev_log_diff).max(0.0);
            self.prev_log_low = ll;
            self.prev_log_high = lh;
            self.prev_log_diff = ld;
            nov
        };

        let onset_thresh = max_abs * 0.35;
        let onset_offset = if max_abs > MIN_RMS {
            hop.iter()
                .position(|&s| s.is_finite() && s.abs() >= onset_thresh)
                .unwrap_or(0)
        } else {
            0
        };

        self.hops.push_back(HopRecord {
            frame: hop_frame,
            onset_offset,
            novelty,
        });
        self.hop_index = self.hop_index.saturating_add(1);
        self.latest_frame = hop_frame.saturating_add(HOP_SIZE as u64);

        self.detect_confirmed_peak();
        self.prune_old_history();
    }

    fn detect_confirmed_peak(&mut self) {
        let len = self.hops.len();
        if len < 2 {
            return;
        }
        let cand_idx = len - 2;
        let cand = self.hops[cand_idx];
        let next_nov = self.hops[len - 1].novelty;
        let is_local_max = if cand_idx == 0 && self.hop_index == 2 {
            cand.novelty >= next_nov
        } else if cand_idx >= 1 {
            cand.novelty > self.hops[cand_idx - 1].novelty && cand.novelty >= next_nov
        } else {
            false
        };
        if !is_local_max {
            return;
        }

        // Compute adaptive local mean over preceding ~0.5 s excluding adjacent hop.
        let win_end = cand_idx.saturating_sub(1);
        let win_start = win_end.saturating_sub(48);
        let local_mean = if win_end > win_start {
            let sum: f32 = self.hops.iter().skip(win_start).take(win_end - win_start).map(|h| h.novelty).sum();
            sum / (win_end - win_start) as f32
        } else {
            0.0
        };
        let threshold = (local_mean * 1.8 + 0.12).max(MIN_NOVELTY);
        if cand.novelty < threshold {
            return;
        }

        let onset_frame = cand.frame.saturating_add(cand.onset_offset as u64);
        let min_gap = (self.sample_rate as f64 * MIN_ONSET_GAP_SEC).round() as u64;
        if let Some(last) = self.onsets.back_mut() {
            if onset_frame.saturating_sub(last.frame) < min_gap {
                if cand.novelty > last.strength {
                    *last = Onset {
                        frame: onset_frame,
                        strength: cand.novelty,
                    };
                }
                return;
            }
        }
        self.onsets.push_back(Onset {
            frame: onset_frame,
            strength: cand.novelty,
        });
    }

    fn prune_old_history(&mut self) {
        let keep_frames = (self.sample_rate as f64 * WINDOW_SECONDS).round() as u64;
        let cutoff = self.latest_frame.saturating_sub(keep_frames);
        while self.hops.front().is_some_and(|h| h.frame < cutoff) {
            self.hops.pop_front();
        }
        while self.onsets.front().is_some_and(|o| o.frame < cutoff) {
            self.onsets.pop_front();
        }
    }

    fn analyze(&self) -> AnalyzedClock {
        let onset_count = self.onsets.len();
        if onset_count < 4 {
            return AnalyzedClock {
                estimate: ClockEstimate {
                    bpm: None,
                    confidence: 0.0,
                    density: GrooveDensity::Sparse,
                    feel: GrooveFeel::Straight,
                    beat_count: onset_count,
                },
                downbeat_anchor: None,
                period_frames: None,
            };
        }

        let sr = self.sample_rate as f64;
        let first_frame = self.onsets.front().unwrap().frame as f64;
        let last_frame = self.onsets.back().unwrap().frame as f64;
        if (last_frame - first_frame) / sr < 0.8 {
            return AnalyzedClock {
                estimate: ClockEstimate {
                    bpm: None,
                    confidence: 0.0,
                    density: GrooveDensity::Sparse,
                    feel: GrooveFeel::Straight,
                    beat_count: onset_count,
                },
                downbeat_anchor: None,
                period_frames: None,
            };
        }

        let total_weight: f64 = self.onsets.iter().map(|o| o.strength as f64).sum();
        let inv_weight = if total_weight > 0.0 {
            1.0 / total_weight
        } else {
            return AnalyzedClock {
                estimate: ClockEstimate {
                    bpm: None,
                    confidence: 0.0,
                    density: GrooveDensity::Sparse,
                    feel: GrooveFeel::Straight,
                    beat_count: 0,
                },
                downbeat_anchor: None,
                period_frames: None,
            };
        };

        let steps = ((BPM_MAX - BPM_MIN) / BPM_STEP).round() as usize;
        let mut best_score = f64::NEG_INFINITY;
        let mut best_bpm = 120.0;
        let mut best_period = sr * 60.0 / 120.0;
        let mut best_phi = 0.0;
        let mut best_eighth_align = 0.0;
        let mut best_coverage = 0.0;
        let mut best_beat_count = 0usize;

        for step in 0..=steps {
            let bpm = BPM_MIN + step as f64 * BPM_STEP;
            let period = sr * 60.0 / bpm;
            let omega1 = std::f64::consts::TAU / period;
            let omega2 = omega1 * 2.0;

            let (mut c1, mut s1, mut c2, mut s2) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
            for o in &self.onsets {
                let dt = o.frame as f64 - first_frame;
                let w = o.strength as f64;
                let (sin1, cos1) = (omega1 * dt).sin_cos();
                let (sin2, cos2) = (omega2 * dt).sin_cos();
                c1 += w * cos1;
                s1 += w * sin1;
                c2 += w * cos2;
                s2 += w * sin2;
            }
            let r1 = (c1 * c1 + s1 * s1).sqrt() * inv_weight;
            let phi_a = s2.atan2(c2).rem_euclid(std::f64::consts::TAU) / omega2;
            let phi_b = (phi_a + 0.5 * period).rem_euclid(period);
            let mut candidate_phis = [0.0f64; 4];
            let mut cand_count = 0usize;
            if r1 >= 0.35 {
                candidate_phis[cand_count] =
                    s1.atan2(c1).rem_euclid(std::f64::consts::TAU) / omega1;
                cand_count += 1;
            }
            candidate_phis[cand_count] = phi_a;
            cand_count += 1;
            candidate_phis[cand_count] = phi_b;
            cand_count += 1;
            // Swung offbeats pull arg(z1) away from beat 0; always test anchoring to onset 0.
            candidate_phis[cand_count] = 0.0;
            cand_count += 1;

            let sigma = 0.075f64;
            let inv_sigma2 = 1.0 / (sigma * sigma);

            for &raw_phi in &candidate_phis[..cand_count] {
                // Keep beat phase in [-period/2, period/2) so the first onset maps to slot 0.
                let phi = if raw_phi > 0.5 * period {
                    raw_phi - period
                } else {
                    raw_phi
                };

                let mut beat_align = 0.0f64;
                let mut straight8_align = 0.0f64;
                let mut swung8_align = 0.0f64;
                let max_slot = (((last_frame - first_frame) - phi) / period)
                    .round()
                    .max(0.0) as i64;
                let total_slots = (max_slot + 1).max(1) as usize;
                let mut occupied = vec![false; total_slots];

                for o in &self.onsets {
                    let dt = o.frame as f64 - first_frame;
                    let w = o.strength as f64;
                    let u = (dt - phi) / period;
                    let f = u.rem_euclid(1.0);
                    let d_q = f.min(1.0 - f);
                    let d_8 = (f - 0.5).abs();
                    let d_sw = (f - (2.0 / 3.0)).abs();

                    beat_align += w * (-d_q * d_q * inv_sigma2).exp();
                    let ds = d_q.min(d_8);
                    straight8_align += w * (-ds * ds * inv_sigma2).exp();
                    let dw = d_q.min(d_sw);
                    swung8_align += w * (-dw * dw * inv_sigma2).exp();

                    if d_q <= 0.14 {
                        let slot = u.round() as i64;
                        if slot >= 0 && (slot as usize) < total_slots {
                            occupied[slot as usize] = true;
                        }
                    }
                }

                beat_align *= inv_weight;
                straight8_align *= inv_weight;
                swung8_align *= inv_weight;
                let eighth_align = straight8_align.max(swung8_align * 0.96);
                let grid_align = 0.25 * beat_align + 0.75 * eighth_align;

                let beat_count = occupied.iter().filter(|&&b| b).count();
                let coverage = beat_count as f64 / total_slots as f64;

                let octave_prior = if bpm < 80.0 {
                    (1.0 - (80.0 - bpm) * 0.015).max(0.5)
                } else if bpm > 150.0 {
                    (1.0 - (bpm - 150.0) * 0.015).max(0.5)
                } else {
                    1.0
                };

                let score = 0.45 * grid_align + 0.35 * coverage + 0.20 * octave_prior;
                if score > best_score {
                    best_score = score;
                    best_bpm = bpm;
                    best_period = period;
                    best_phi = phi;
                    best_eighth_align = eighth_align;
                    best_coverage = coverage;
                    best_beat_count = beat_count;
                }
            }
        }

        let confidence = (0.60 * best_eighth_align + 0.40 * best_coverage).clamp(0.0, 1.0) as f32;
        if best_beat_count < 4 || confidence < LOCK_CONFIDENCE_THRESHOLD {
            return AnalyzedClock {
                estimate: ClockEstimate {
                    bpm: None,
                    confidence,
                    density: GrooveDensity::Sparse,
                    feel: GrooveFeel::Straight,
                    beat_count: best_beat_count,
                },
                downbeat_anchor: None,
                period_frames: None,
            };
        }

        // Refine beat anchor frame from circular residual of on-beat onsets.
        let approx_anchor = first_frame + best_phi;
        let mut residuals = Vec::new();
        for o in &self.onsets {
            let u = (o.frame as f64 - approx_anchor) / best_period;
            let f = u.rem_euclid(1.0);
            let res = if f <= 0.5 { f } else { f - 1.0 };
            if res.abs() <= 0.14 {
                residuals.push(res);
            }
        }
        let refined_anchor = if !residuals.is_empty() {
            let mean_res: f64 = residuals.iter().sum::<f64>() / residuals.len() as f64;
            approx_anchor + mean_res * best_period
        } else {
            approx_anchor
        };

        // Bars like 7/8 end between quarter-note beats, so no beat class marks the downbeat.
        let whole_beats = (self.beats_per_bar.fract() == 0.0).then_some(self.beats_per_bar as usize);
        let bar_beats = whole_beats.unwrap_or(1).max(1);
        // Pick the downbeat's place in the bar by mean accent energy; require a clear
        // accent margin over the earliest beat so hop-phase jitter on equal strums
        // stays anchored to beat 0.
        let mut bar_accent_sum = vec![0.0f64; bar_beats];
        let mut bar_accent_count = vec![0usize; bar_beats];
        let mut near_e = 0usize;
        let mut near_and = 0usize;
        let mut near_swing = 0usize;
        for o in &self.onsets {
            let u = (o.frame as f64 - refined_anchor) / best_period;
            let f = u.rem_euclid(1.0);
            let d_q = f.min(1.0 - f);
            if d_q <= 0.14 {
                let slot = u.round() as i64;
                let r = slot.rem_euclid(bar_beats as i64) as usize;
                bar_accent_sum[r] += o.strength as f64;
                bar_accent_count[r] += 1;
            } else {
                if (f - 0.25).abs() <= 0.08 {
                    near_e += 1;
                }
                if (f - 0.50).abs() <= 0.08 {
                    near_and += 1;
                }
                // Narrow window around triplet swing (0.667) excluding straight 16th "a" (0.75).
                if (0.58..=0.72).contains(&f) {
                    near_swing += 1;
                }
            }
        }
        let mean_accent = |r: usize| -> f64 {
            if bar_accent_count[r] > 0 {
                bar_accent_sum[r] / bar_accent_count[r] as f64
            } else {
                0.0
            }
        };
        let mut best_r = 0usize;
        let mut best_accent = mean_accent(0);
        for r in 1..bar_beats {
            let acc = mean_accent(r);
            if acc > best_accent * 1.15 {
                best_r = r;
                best_accent = acc;
            }
        }
        let downbeat_anchor = refined_anchor + best_r as f64 * best_period;

        let span_beats = ((last_frame - first_frame) / best_period).max(1.0) + 1.0;
        let density_ratio = onset_count as f64 / span_beats;
        let density = if density_ratio < 1.4 {
            GrooveDensity::Sparse
        } else if density_ratio <= 2.6 {
            GrooveDensity::Eighths
        } else {
            GrooveDensity::Busy
        };

        let feel = if near_e >= 2 && near_and >= 2 {
            GrooveFeel::Straight
        } else if near_swing >= 2 && near_swing > near_and {
            GrooveFeel::Swung
        } else {
            GrooveFeel::Straight
        };

        let locked_bpm = (best_bpm * 2.0).round() / 2.0;
        AnalyzedClock {
            estimate: ClockEstimate {
                bpm: Some(locked_bpm),
                confidence,
                density,
                feel,
                beat_count: best_beat_count,
            },
            downbeat_anchor: whole_beats.map(|_| downbeat_anchor),
            period_frames: Some(sr * 60.0 / locked_bpm),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add_strum(buf: &mut [f32], onset: usize, sample_rate: u32, amp: f32, freqs: &[f32]) {
        let len = (sample_rate as f32 * 0.22) as usize;
        for i in 0..len {
            let idx = onset + i;
            if idx >= buf.len() {
                break;
            }
            let t = i as f32 / sample_rate as f32;
            let env = (-t * 24.0).exp() * (t * 400.0).min(1.0);
            let body: f32 = freqs
                .iter()
                .map(|f| (TAU * f * t).sin() + 0.35 * (TAU * 2.0 * f * t).sin())
                .sum::<f32>()
                / freqs.len() as f32;
            let pick = if i < 160 {
                let mut x = (i as u32).wrapping_mul(2_654_435_761);
                x ^= x >> 13;
                ((x as f32 / u32::MAX as f32) * 2.0 - 1.0) * 0.65 * (-t * 600.0).exp()
            } else {
                0.0
            };
            buf[idx] += amp * (env * body * 0.8 + pick);
        }
    }

    fn synth_strums(
        sample_rate: u32,
        duration_sec: f64,
        bpm: f64,
        subdivisions: &[(f64, f32)],
        first_onset_frame: usize,
    ) -> Vec<f32> {
        let total = (sample_rate as f64 * duration_sec).round() as usize;
        let mut buf = vec![0.0f32; total];
        let beat_frames = sample_rate as f64 * 60.0 / bpm;
        let chord = [110.0f32, 164.81, 220.0, 261.63, 329.63];
        let mut beat = 0usize;
        loop {
            let base = first_onset_frame as f64 + beat as f64 * beat_frames;
            if base >= total as f64 {
                break;
            }
            for &(frac, amp) in subdivisions {
                let onset = (base + frac * beat_frames).round() as usize;
                if onset < total {
                    add_strum(&mut buf, onset, sample_rate, amp, &chord);
                }
            }
            beat += 1;
        }
        buf
    }

    #[test]
    fn downbeat_follows_the_song_meter() {
        let (sr, bpm) = (48_000u32, 120.0f64);
        let beat = 24_000usize;
        let first = 4_800usize;
        let mut signal = vec![0.0f32; first + beat * 13];
        for b in 0..12 {
            add_strum(&mut signal, first + b * beat, sr, if b % 3 == 0 { 0.9 } else { 0.35 }, &[110.0, 220.0]);
        }
        let mut est = LiveClockEstimator::new(sr);
        for (i, chunk) in signal.chunks(512).enumerate() { est.push_samples(chunk, (i * 512) as u64); }
        assert!((est.estimate().bpm.unwrap() - bpm).abs() <= 1.0);
        est.set_time_signature([3, 4]);
        let now = (first + beat * 10) as u64;
        let next = est.predict_next_downbeat_frame(now).unwrap();
        assert!(next.abs_diff((first + beat * 12) as u64) < 2_400, "bar 5 starts at beat 12, got {next}");
        // 7/8 bars do not line up with quarter-note beats: no guess is better.
        est.set_time_signature([7, 8]);
        assert_eq!(est.predict_next_downbeat_frame(now), None);
    }

    #[test]
    fn clock_locks_within_1_bpm_and_25ms_phase_across_80_to_150_bpm() {
        let sr = 48_000u32;
        let max_phase_err_frames = (sr as f64 * 0.025).round() as u64;
        for &bpm in &[84.0, 118.0, 122.5, 146.0] {
            let lead_in = 4_800usize;
            let signal = synth_strums(sr, 4.0, bpm, &[(0.0, 0.75)], lead_in);
            let mut est = LiveClockEstimator::new(sr);
            for (i, chunk) in signal.chunks(512).enumerate() {
                est.push_samples(chunk, (i * 512) as u64);
            }
            let out = est.estimate();
            let locked = out
                .bpm
                .unwrap_or_else(|| panic!("expected BPM lock at {bpm} BPM, got {out:?}"));
            assert!(
                (locked - bpm).abs() <= 1.0,
                "bpm {bpm}: locked={locked}, est={out:?}"
            );
            assert!(
                (locked * 2.0 - (locked * 2.0).round()).abs() < 1e-9,
                "bpm {bpm}: locked={locked} not rounded to 0.5"
            );
            assert!(
                out.confidence >= 0.7,
                "bpm {bpm}: confidence={} < 0.7 ({out:?})",
                out.confidence
            );
            assert!(
                out.beat_count >= 4,
                "bpm {bpm}: beat_count={} < 4 ({out:?})",
                out.beat_count
            );

            let now = signal.len() as u64;
            let bar_frames = sr as f64 * 60.0 * 4.0 / bpm;
            let k = ((now as f64 - lead_in as f64) / bar_frames).ceil().max(0.0);
            let true_next_downbeat = (lead_in as f64 + k * bar_frames).round() as u64;
            let pred = est
                .predict_next_downbeat_frame(now)
                .unwrap_or_else(|| panic!("missing downbeat prediction at {bpm} BPM"));
            let err = pred.abs_diff(true_next_downbeat);
            assert!(
                err <= max_phase_err_frames,
                "bpm {bpm}: pred={pred}, true={true_next_downbeat}, err={err} frames"
            );
        }
    }

    #[test]
    fn clock_low_confidence_on_silence_or_single_strum() {
        let sr = 48_000u32;
        let mut est = LiveClockEstimator::new(sr);
        let mut signal = vec![0.0f32; sr as usize * 2];
        let chord = [110.0f32, 164.81, 220.0];
        add_strum(&mut signal, sr as usize, sr, 0.75, &chord);
        for (i, chunk) in signal.chunks(512).enumerate() {
            est.push_samples(chunk, (i * 512) as u64);
        }
        let out = est.estimate();
        assert!(out.beat_count < 4, "expected < 4 beats, got {out:?}");
        assert!(out.bpm.is_none(), "expected no BPM lock, got {out:?}");
        assert!(
            est.predict_next_downbeat_frame(signal.len() as u64).is_none(),
            "expected no downbeat prediction without lock"
        );
    }

    #[test]
    fn clock_distinguishes_straight_eighths_and_swung_feel_and_quantizes_onsets() {
        let sr = 48_000u32;
        let straight = synth_strums(sr, 4.0, 120.0, &[(0.0, 0.8), (0.5, 0.45)], 0);
        let mut est_straight = LiveClockEstimator::new(sr);
        est_straight.push_samples(&straight, 0);
        let out_straight = est_straight.estimate();
        assert_eq!(out_straight.density, GrooveDensity::Eighths, "{out_straight:?}");
        assert_eq!(out_straight.feel, GrooveFeel::Straight, "{out_straight:?}");
        assert!(
            (out_straight.bpm.unwrap_or(0.0) - 120.0).abs() <= 1.0,
            "{out_straight:?}"
        );
        let onsets = est_straight.recent_quantized_onsets(2, 120.0);
        assert!(!onsets.is_empty());
        assert!(onsets.iter().all(|&t| t < 2 * TICKS_PER_BAR));
        assert!(onsets.windows(2).all(|w| w[0] < w[1]));

        let swung = synth_strums(sr, 4.0, 120.0, &[(0.0, 0.8), (2.0 / 3.0, 0.5)], 0);
        let mut est_swung = LiveClockEstimator::new(sr);
        est_swung.push_samples(&swung, 0);
        let out_swung = est_swung.estimate();
        assert!(
            (out_swung.bpm.unwrap_or(0.0) - 120.0).abs() <= 1.0,
            "{out_swung:?}"
        );
        assert_eq!(out_swung.feel, GrooveFeel::Swung, "{out_swung:?}");
    }

    #[test]
    fn clock_classifies_straight_sixteenths_as_straight_busy() {
        let sr = 48_000u32;
        let sixteenths = synth_strums(
            sr,
            4.0,
            120.0,
            &[(0.0, 0.8), (0.25, 0.45), (0.5, 0.6), (0.75, 0.45)],
            0,
        );
        let mut est = LiveClockEstimator::new(sr);
        for (i, chunk) in sixteenths.chunks(512).enumerate() {
            est.push_samples(chunk, (i * 512) as u64);
        }
        let out = est.estimate();
        assert_eq!(out.density, GrooveDensity::Busy, "{out:?}");
        assert_eq!(out.feel, GrooveFeel::Straight, "{out:?}");
        assert!(
            (out.bpm.unwrap_or(0.0) - 120.0).abs() <= 1.0,
            "{out:?}"
        );
    }
}
