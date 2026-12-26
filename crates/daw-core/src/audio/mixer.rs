//! Per-track mixer graph (slice A): each track renders into its own strip —
//! synth / sampler pads / audio-clip voices → insert FX → gain/pan/mute —
//! then strips sum into a master bus with a soft limiter and meters.
//!
//! This module is cpal-free: the live engine callback and the offline WAV
//! exporter both drive the same `Mixer`, so exports sound like playback by
//! construction.

use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

/// Strip index that routes to the utility synth (metronome, previews).
pub const STRIP_UTILITY: u8 = u8::MAX;
/// Visualization tap disabled.
pub const VIS_TAP_NONE: u8 = u8::MAX;
/// Visualization tap target for the Reverb return bus.
pub const VIS_TAP_REVERB: u8 = 252;
/// Visualization tap target for the Delay return bus.
pub const VIS_TAP_DELAY: u8 = 253;
/// Hard cap on mixer strips; tracks beyond this are silent.
pub const MAX_STRIPS: usize = 32;

// ── Biquad filter (Audio EQ Cookbook, TDF-II, f64 coefficients) ───────────────

struct Biquad {
    b0: f64, b1: f64, b2: f64,
    a1: f64, a2: f64,
    z1: f64, z2: f64,
}

impl Biquad {
    fn identity() -> Self {
        Biquad { b0: 1.0, b1: 0.0, b2: 0.0, a1: 0.0, a2: 0.0, z1: 0.0, z2: 0.0 }
    }

    fn process(&mut self, x: f32) -> f32 {
        let xd = x as f64;
        let y = self.b0 * xd + self.z1;
        self.z1 = self.b1 * xd - self.a1 * y + self.z2;
        self.z2 = self.b2 * xd - self.a2 * y;
        y as f32
    }

    fn low_shelf(freq: f32, gain_db: f32, sr: f32) -> Self {
        if gain_db.abs() < 0.01 { return Self::identity(); }
        let a      = (10.0f64).powf(gain_db as f64 / 40.0);
        let w0     = 2.0 * PI * freq as f64 / sr as f64;
        let cos_w  = w0.cos();
        let alpha  = w0.sin() / 2.0 * 2.0f64.sqrt();
        let b0 =   a * ((a+1.0) - (a-1.0)*cos_w + 2.0*a.sqrt()*alpha);
        let b1 = 2.0*a*((a-1.0) - (a+1.0)*cos_w);
        let b2 =   a * ((a+1.0) - (a-1.0)*cos_w - 2.0*a.sqrt()*alpha);
        let a0 =       (a+1.0) + (a-1.0)*cos_w + 2.0*a.sqrt()*alpha;
        let a1 =  -2.0*((a-1.0) + (a+1.0)*cos_w);
        let a2 =       (a+1.0) + (a-1.0)*cos_w - 2.0*a.sqrt()*alpha;
        Biquad { b0: b0/a0, b1: b1/a0, b2: b2/a0, a1: a1/a0, a2: a2/a0, z1: 0.0, z2: 0.0 }
    }

    fn high_shelf(freq: f32, gain_db: f32, sr: f32) -> Self {
        if gain_db.abs() < 0.01 { return Self::identity(); }
        let a      = (10.0f64).powf(gain_db as f64 / 40.0);
        let w0     = 2.0 * PI * freq as f64 / sr as f64;
        let cos_w  = w0.cos();
        let alpha  = w0.sin() / 2.0 * 2.0f64.sqrt();
        let b0 =   a * ((a+1.0) + (a-1.0)*cos_w + 2.0*a.sqrt()*alpha);
        let b1 =-2.0*a*((a-1.0) + (a+1.0)*cos_w);
        let b2 =   a * ((a+1.0) + (a-1.0)*cos_w - 2.0*a.sqrt()*alpha);
        let a0 =       (a+1.0) - (a-1.0)*cos_w + 2.0*a.sqrt()*alpha;
        let a1 =   2.0*((a-1.0) - (a+1.0)*cos_w);
        let a2 =       (a+1.0) - (a-1.0)*cos_w - 2.0*a.sqrt()*alpha;
        Biquad { b0: b0/a0, b1: b1/a0, b2: b2/a0, a1: a1/a0, a2: a2/a0, z1: 0.0, z2: 0.0 }
    }

    fn peaking(freq: f32, gain_db: f32, q: f32, sr: f32) -> Self {
        if gain_db.abs() < 0.01 { return Self::identity(); }
        let a     = (10.0f64).powf(gain_db as f64 / 40.0);
        let w0    = 2.0 * PI * freq as f64 / sr as f64;
        let alpha = w0.sin() / (2.0 * q as f64);
        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * w0.cos();
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a2 = 1.0 - alpha / a;
        Biquad { b0: b0/a0, b1: b1/a0, b2: b2/a0, a1: b1/a0, a2: a2/a0, z1: 0.0, z2: 0.0 }
    }

    fn magnitude_db(&self, freq_hz: f32, sr: f32) -> f32 {
        let w = 2.0 * PI * (freq_hz as f64) / (sr.max(1.0) as f64);
        let cw = w.cos();
        let sw = w.sin();
        let c2w = (2.0 * w).cos();
        let s2w = (2.0 * w).sin();
        let num_re = self.b0 + self.b1 * cw + self.b2 * c2w;
        let num_im = -self.b1 * sw - self.b2 * s2w;
        let den_re = 1.0 + self.a1 * cw + self.a2 * c2w;
        let den_im = -self.a1 * sw - self.a2 * s2w;
        let mag_sq = ((num_re * num_re + num_im * num_im) / (den_re * den_re + den_im * den_im).max(1e-24)).max(1e-12);
        (10.0 * mag_sq.log10()) as f32
    }
}

/// Exact combined frequency response (dB) of a strip's 3-band EQ and insert low-pass cutoff.
pub fn eq_filter_magnitude_db(fx: &crate::project::EffectChain, freq_hz: f32, sample_rate: f32) -> f32 {
    let sr = sample_rate.max(1.0);
    let f = freq_hz.clamp(10.0, sr * 0.49);
    let low = Biquad::low_shelf(200.0, fx.eq_low_gain, sr);
    let mid = Biquad::peaking(fx.eq_mid_freq.clamp(200.0, 8000.0), fx.eq_mid_gain, 0.7, sr);
    let hi = Biquad::high_shelf(6000.0, fx.eq_high_gain, sr);
    let mut db = low.magnitude_db(f, sr) + mid.magnitude_db(f, sr) + hi.magnitude_db(f, sr);

    let alpha = fx.cutoff.clamp(0.0, 1.0).powi(2) as f64;
    if alpha < 0.9999 {
        let w = 2.0 * PI * (f as f64) / (sr as f64);
        let one_minus = 1.0 - alpha;
        let den_re = 1.0 - one_minus * w.cos();
        let den_im = one_minus * w.sin();
        let lp_sq = ((alpha * alpha) / (den_re * den_re + den_im * den_im).max(1e-24)).max(1e-12);
        db += (10.0 * lp_sq.log10()) as f32;
    }
    db.clamp(-48.0, 24.0)
}

/// Exact soft-knee compressor transfer curve (input dBFS → output dBFS), matching `Compressor::process_stereo`.
pub fn compressor_output_db(input_db: f32, threshold_db: f32, ratio: f32) -> f32 {
    let ratio = ratio.max(1.0);
    if ratio <= 1.0 || threshold_db >= 0.0 {
        return input_db;
    }
    const HALF_KNEE_DB: f32 = 3.0;
    let over = input_db - threshold_db;
    if over <= -HALF_KNEE_DB {
        return input_db;
    }
    let slope = 1.0 - 1.0 / ratio;
    let gr_db = if over < HALF_KNEE_DB {
        slope * (over + HALF_KNEE_DB).powi(2) / (4.0 * HALF_KNEE_DB)
    } else {
        over * slope
    };
    input_db - gr_db
}

/// Exact saturation transfer curve (`x` in `-1..=1`), matching `InsertChain::process`.
pub fn drive_transfer(x: f32, drive: f32) -> f32 {
    let d = drive.clamp(0.0, 1.0);
    if d > 0.0 {
        (x * (1.0 + d * 9.0)).tanh()
    } else {
        x
    }
}

// ── Compressor (stereo-linked peak follower, 6 dB soft-knee gain) ─────────────

struct Compressor {
    threshold_db: f32,
    ratio:        f32,
    attack:       f32,
    release:      f32,
    envelope:     f32,
    last_env_db:  f32,
    last_gr_db:   f32,
}

impl Compressor {
    fn bypass() -> Self {
        Compressor {
            threshold_db: 0.0,
            ratio: 1.0,
            attack: 0.0,
            release: 0.0,
            envelope: 0.0,
            last_env_db: -96.0,
            last_gr_db: 0.0,
        }
    }

    fn new(threshold_db: f32, ratio: f32, attack_ms: f32, release_ms: f32, sr: f32) -> Self {
        let attack  = if attack_ms  > 0.0 { (-1.0 / (attack_ms  * 0.001 * sr)).exp() } else { 0.0 };
        let release = if release_ms > 0.0 { (-1.0 / (release_ms * 0.001 * sr)).exp() } else { 0.0 };
        Compressor {
            threshold_db,
            ratio: ratio.max(1.0),
            attack,
            release,
            envelope: 0.0,
            last_env_db: -96.0,
            last_gr_db: 0.0,
        }
    }

    fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        self.process_stereo_keyed(l, r, l, r)
    }

    fn process_stereo_keyed(&mut self, l: f32, r: f32, key_l: f32, key_r: f32) -> (f32, f32) {
        let peak = key_l.abs().max(key_r.abs());
        if self.ratio <= 1.0 {
            self.last_env_db = if peak > 1e-5 { 20.0 * peak.log10() } else { -96.0 };
            self.last_gr_db = 0.0;
            return (l, r);
        }
        self.envelope = if peak > self.envelope {
            self.attack * self.envelope + (1.0 - self.attack) * peak
        } else {
            self.release * self.envelope + (1.0 - self.release) * peak
        };
        if self.envelope <= 1e-5 {
            self.last_env_db = -96.0;
            self.last_gr_db = 0.0;
            return (l, r);
        }
        const HALF_KNEE_DB: f32 = 3.0;
        let env_db = 20.0 * self.envelope.log10();
        self.last_env_db = env_db;
        let over = env_db - self.threshold_db;
        if over <= -HALF_KNEE_DB {
            self.last_gr_db = 0.0;
            return (l, r);
        }
        let slope = 1.0 - 1.0 / self.ratio;
        let gr_db = if over < HALF_KNEE_DB {
            slope * (over + HALF_KNEE_DB).powi(2) / (4.0 * HALF_KNEE_DB)
        } else {
            over * slope
        };
        self.last_gr_db = gr_db;
        let gain = 10.0f32.powf(-gr_db / 20.0);
        (l * gain, r * gain)
    }
}

// ── EQ + compressor block (stereo) ────────────────────────────────────────────

struct EqComp {
    low_l: Biquad, low_r: Biquad,
    mid_l: Biquad, mid_r: Biquad,
    hi_l:  Biquad, hi_r:  Biquad,
    comp:  Compressor,
}

impl EqComp {
    fn bypass() -> Self {
        EqComp {
            low_l: Biquad::identity(), low_r: Biquad::identity(),
            mid_l: Biquad::identity(), mid_r: Biquad::identity(),
            hi_l:  Biquad::identity(), hi_r:  Biquad::identity(),
            comp:  Compressor::bypass(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn update(&mut self,
              eq_low: f32, eq_mid: f32, eq_high: f32, mid_freq: f32,
              thr_db: f32, ratio: f32, atk_ms: f32, rel_ms: f32, sr: f32) {
        self.low_l = Biquad::low_shelf(200.0, eq_low, sr);
        self.low_r = Biquad::low_shelf(200.0, eq_low, sr);
        let mf = mid_freq.clamp(200.0, 8000.0);
        self.mid_l = Biquad::peaking(mf, eq_mid, 0.7, sr);
        self.mid_r = Biquad::peaking(mf, eq_mid, 0.7, sr);
        self.hi_l  = Biquad::high_shelf(6000.0, eq_high, sr);
        self.hi_r  = Biquad::high_shelf(6000.0, eq_high, sr);
        self.comp = if ratio > 1.0 && thr_db < 0.0 {
            Compressor::new(thr_db, ratio, atk_ms, rel_ms, sr)
        } else {
            Compressor::bypass()
        };
    }

    fn process(&mut self, l: f32, r: f32) -> (f32, f32) {
        let l = self.hi_l.process(self.mid_l.process(self.low_l.process(l)));
        let r = self.hi_r.process(self.mid_r.process(self.low_r.process(r)));
        self.comp.process_stereo(l, r)
    }

    fn process_with_sidechain(&mut self, l: f32, r: f32, key_l: f32, key_r: f32) -> (f32, f32) {
        let l = self.hi_l.process(self.mid_l.process(self.low_l.process(l)));
        let r = self.hi_r.process(self.mid_r.process(self.low_r.process(r)));
        self.comp.process_stereo_keyed(l, r, key_l, key_r)
    }
}

// ── Insert chain (full per-strip FX: EQ → comp → drive → LP → delay) ─────────

/// Full per-strip insert chain configured from a track's `EffectChain`.
/// A freshly-constructed chain is bit-transparent (verified by test).
pub struct InsertChain {
    eq_comp:        EqComp,
    drive:          f32,
    lp_alpha:       f32, // 1.0 = fully open (bypass)
    /// Where `lp_alpha` is heading: the configured cutoff, or an LFO's
    /// override. The coefficient glides there so sweeps and edits don't step.
    lp_target:      f32,
    /// Cutoff from the track's effect chain (what a cleared LFO returns to).
    lp_base:        f32,
    lp_mod:         Option<f32>,
    /// Per-sample glide factor for `lp_alpha` (≈30 ms).
    lp_glide:       f32,
    /// False until the first processed frame: a fresh chain adopts its
    /// configuration at once instead of sweeping in from fully open.
    primed:         bool,
    lp_l:           f32,
    lp_r:           f32,
    delay_buf_l:    Vec<f32>,
    delay_buf_r:    Vec<f32>,
    delay_pos:      usize,
    delay_samples:  usize,
    delay_feedback: f32,
    delay_mix:      f32,
    sample_rate:    f32,
}

impl InsertChain {
    pub fn new(sample_rate: u32) -> Self {
        let max_delay = (sample_rate as usize) * 2 + 1;
        InsertChain {
            eq_comp:        EqComp::bypass(),
            drive:          0.0,
            lp_alpha:       1.0,
            lp_target:      1.0,
            lp_base:        1.0,
            lp_mod:         None,
            lp_glide:       1.0 - (-1.0 / (sample_rate.max(1) as f32 * 0.03)).exp(),
            primed:         false,
            lp_l:           0.0,
            lp_r:           0.0,
            delay_buf_l:    vec![0.0; max_delay],
            delay_buf_r:    vec![0.0; max_delay],
            delay_pos:      0,
            delay_samples:  0,
            delay_feedback: 0.4,
            delay_mix:      0.0,
            sample_rate:    sample_rate as f32,
        }
    }

    /// Map a track's effect chain onto the DSP stages.
    pub fn configure(&mut self, fx: &crate::project::EffectChain) {
        self.configure_raw(
            fx.delay_time_ms, fx.delay_feedback, fx.delay_mix, fx.cutoff, fx.drive,
            fx.eq_low_gain, fx.eq_mid_gain, fx.eq_high_gain, fx.eq_mid_freq,
            fx.comp_threshold, fx.comp_ratio, fx.comp_attack_ms, fx.comp_release_ms,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn configure_raw(&mut self,
        delay_time_ms: u32, delay_feedback: f32, delay_mix: f32, cutoff: f32, drive: f32,
        eq_low_gain: f32, eq_mid_gain: f32, eq_high_gain: f32, eq_mid_freq: f32,
        comp_threshold: f32, comp_ratio: f32, comp_attack_ms: f32, comp_release_ms: f32,
    ) {
        self.eq_comp.update(
            eq_low_gain, eq_mid_gain, eq_high_gain, eq_mid_freq,
            comp_threshold, comp_ratio, comp_attack_ms, comp_release_ms,
            self.sample_rate,
        );
        self.drive          = drive.clamp(0.0, 1.0);
        self.lp_base        = cutoff.clamp(0.0, 1.0).powi(2);
        self.lp_target      = self.lp_mod.unwrap_or(self.lp_base);
        if !self.primed { self.lp_alpha = self.lp_target; }
        self.delay_samples  = (((delay_time_ms as f32 / 1000.0) * self.sample_rate) as usize)
                                  .min(self.delay_buf_l.len().saturating_sub(1));
        self.delay_feedback = delay_feedback.clamp(0.0, 0.95);
        self.delay_mix      = delay_mix.clamp(0.0, 1.0);
    }

    /// LFO override of the low-pass cutoff (`0..=1`, same curve as the effect
    /// chain's `cutoff`); `None` returns to the configured value.
    pub fn modulate_cutoff(&mut self, cutoff: Option<f32>) {
        self.lp_mod = cutoff.map(|c| c.clamp(0.0, 1.0).powi(2));
        self.lp_target = self.lp_mod.unwrap_or(self.lp_base);
        if !self.primed { self.lp_alpha = self.lp_target; }
    }

    /// Process one frame. Stage order mirrors the pre-mixer engine clip path
    /// (EQ+comp → drive → low-pass → ping-pong delay) so audio tracks keep
    /// their exact sound.
    pub fn process(&mut self, l: f32, r: f32) -> (f32, f32) {
        self.process_with_sidechain(l, r, None)
    }

    /// Process one frame, optionally keying the compressor detector off an external
    /// sidechain signal `(key_l, key_r)` (L5).
    pub fn process_with_sidechain(
        &mut self,
        l: f32,
        r: f32,
        sidechain_key: Option<(f32, f32)>,
    ) -> (f32, f32) {
        let (mut l, mut r) = match sidechain_key {
            Some((kl, kr)) => self.eq_comp.process_with_sidechain(l, r, kl, kr),
            None => self.eq_comp.process(l, r),
        };

        if self.drive > 0.0 {
            let gain = 1.0 + self.drive * 9.0;
            l = (l * gain).tanh();
            r = (r * gain).tanh();
        }

        self.primed = true;
        if self.lp_alpha != self.lp_target {
            self.lp_alpha += self.lp_glide * (self.lp_target - self.lp_alpha);
            if (self.lp_alpha - self.lp_target).abs() < 1e-4 { self.lp_alpha = self.lp_target; }
        }
        // One-pole low-pass (alpha = 1.0 → bypass)
        self.lp_l += self.lp_alpha * (l - self.lp_l);
        self.lp_r += self.lp_alpha * (r - self.lp_r);
        l = self.lp_l;
        r = self.lp_r;

        if self.delay_samples > 0 && self.delay_mix > 0.0 {
            let max_delay = self.delay_buf_l.len();
            let read = (self.delay_pos + max_delay - self.delay_samples) % max_delay;
            let dl = self.delay_buf_l[read];
            let dr = self.delay_buf_r[read];
            self.delay_buf_l[self.delay_pos] = l + dl * self.delay_feedback;
            self.delay_buf_r[self.delay_pos] = r + dr * self.delay_feedback;
            l = l * (1.0 - self.delay_mix) + dl * self.delay_mix;
            r = r * (1.0 - self.delay_mix) + dr * self.delay_mix;
            self.delay_pos = (self.delay_pos + 1) % max_delay;
        }

        (l, r)
    }

    /// Latest pre-fader compressor detector input level (dBFS) and gain reduction (dB >= 0).
    pub fn comp_telemetry(&self) -> (f32, f32) {
        (self.eq_comp.comp.last_env_db, self.eq_comp.comp.last_gr_db)
    }
}

// ── Meters + master limiter ───────────────────────────────────────────────────

/// Lock-free per-strip meter, shared with the UI.
pub struct StripMeter {
    /// Post-fader per-block max-abs (f32 bits).
    pub peak: AtomicU32,
    /// Latched at >= 0.999; the UI resets it.
    pub clipped: AtomicBool,
    /// Latest pre-fader compressor detector level in dBFS (f32 bits).
    comp_in_db: AtomicU32,
    /// Latest compressor gain reduction in positive dB (f32 bits).
    comp_gr_db: AtomicU32,
    /// Pitches currently held on the strip, in MIDI order.
    pressed_keys: [AtomicU64; 2],
    /// L4 · Lock-free per-strip processing-time diagnostics (zero callback allocations).
    diagnostics_enabled: AtomicBool,
    proc_ns_last: AtomicU64,
    proc_ns_max: AtomicU64,
    proc_ns_total: AtomicU64,
    proc_blocks: AtomicU64,
    overloads: AtomicU64,
}

/// L4 · Aggregated per-strip processing telemetry read off the audio thread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StripTimingSnapshot {
    pub last_ns: u64,
    pub max_ns: u64,
    pub avg_ns: u64,
    pub blocks: u64,
    pub overloads: u64,
}

/// L4 · Off-thread retained audio memory report distinguishing shared vs private bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioMemoryReport {
    /// Bytes held by buffers shared by multiple references/clips (counted once, never double-counted).
    pub shared_bytes: u64,
    /// Bytes held exclusively by a single clip/pad/buffer.
    pub private_bytes: u64,
    /// Total unique retained audio bytes (`shared_bytes + private_bytes`).
    pub total_unique_bytes: u64,
    /// Number of unique `Arc<Vec<f32>>` channel buffers counted.
    pub unique_buffers: usize,
    /// Total clip/pad references inspected.
    pub total_references: usize,
}

impl StripMeter {
    pub fn new() -> Self {
        StripMeter {
            peak: AtomicU32::new(0f32.to_bits()),
            clipped: AtomicBool::new(false),
            comp_in_db: AtomicU32::new((-96.0f32).to_bits()),
            comp_gr_db: AtomicU32::new(0.0f32.to_bits()),
            pressed_keys: Default::default(),
            diagnostics_enabled: AtomicBool::new(false),
            proc_ns_last: AtomicU64::new(0),
            proc_ns_max: AtomicU64::new(0),
            proc_ns_total: AtomicU64::new(0),
            proc_blocks: AtomicU64::new(0),
            overloads: AtomicU64::new(0),
        }
    }

    pub fn set_diagnostics_enabled(&self, enabled: bool) {
        self.diagnostics_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn diagnostics_enabled(&self) -> bool {
        self.diagnostics_enabled.load(Ordering::Relaxed)
    }

    pub fn record_proc_ns(&self, elapsed_ns: u64, block_budget_ns: u64) {
        self.proc_ns_last.store(elapsed_ns, Ordering::Relaxed);
        self.proc_ns_max.fetch_max(elapsed_ns, Ordering::Relaxed);
        self.proc_ns_total.fetch_add(elapsed_ns, Ordering::Relaxed);
        self.proc_blocks.fetch_add(1, Ordering::Relaxed);
        if block_budget_ns > 0 && elapsed_ns > block_budget_ns {
            self.overloads.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn read_timing(&self) -> StripTimingSnapshot {
        let blocks = self.proc_blocks.load(Ordering::Relaxed);
        let total = self.proc_ns_total.load(Ordering::Relaxed);
        StripTimingSnapshot {
            last_ns: self.proc_ns_last.load(Ordering::Relaxed),
            max_ns: self.proc_ns_max.load(Ordering::Relaxed),
            avg_ns: total.checked_div(blocks).unwrap_or(0),
            blocks,
            overloads: self.overloads.load(Ordering::Relaxed),
        }
    }

    pub fn reset_timing(&self) {
        self.proc_ns_last.store(0, Ordering::Relaxed);
        self.proc_ns_max.store(0, Ordering::Relaxed);
        self.proc_ns_total.store(0, Ordering::Relaxed);
        self.proc_blocks.store(0, Ordering::Relaxed);
        self.overloads.store(0, Ordering::Relaxed);
    }
    pub fn store(&self, peak: f32) {
        self.peak.store(peak.to_bits(), Ordering::Relaxed);
        if peak >= 0.999 {
            self.clipped.store(true, Ordering::Relaxed);
        }
    }
    pub fn read(&self) -> (f32, bool) {
        (f32::from_bits(self.peak.load(Ordering::Relaxed)), self.clipped.load(Ordering::Relaxed))
    }
    pub fn store_comp(&self, in_db: f32, gr_db: f32) {
        self.comp_in_db.store(in_db.clamp(-96.0, 24.0).to_bits(), Ordering::Relaxed);
        self.comp_gr_db.store(gr_db.clamp(0.0, 48.0).to_bits(), Ordering::Relaxed);
    }
    pub fn read_comp(&self) -> (f32, f32) {
        (
            f32::from_bits(self.comp_in_db.load(Ordering::Relaxed)),
            f32::from_bits(self.comp_gr_db.load(Ordering::Relaxed)),
        )
    }
    pub fn reset_clip(&self) {
        self.clipped.store(false, Ordering::Relaxed);
    }

    pub fn pressed_keys(&self) -> [u64; 2] {
        std::array::from_fn(|i| self.pressed_keys[i].load(Ordering::Relaxed))
    }

    fn set_key(&self, pitch: u8, pressed: bool) {
        if let Some(keys) = self.pressed_keys.get(usize::from(pitch) / 64) {
            let bit = 1 << (pitch % 64);
            if pressed {
                keys.fetch_or(bit, Ordering::Relaxed);
            } else {
                keys.fetch_and(!bit, Ordering::Relaxed);
            }
        }
    }

    pub(crate) fn set_keys(&self, active: [u64; 2]) {
        for (keys, mask) in self.pressed_keys.iter().zip(active) {
            keys.store(mask, Ordering::Relaxed);
        }
    }
}

impl Default for StripMeter {
    fn default() -> Self {
        Self::new()
    }
}

/// Soft master limiter: transparent below 0.5, tanh-shaped above, |out| < 1.0
/// (ceiling 0.999 — f32 tanh saturates to exactly 1.0 for large inputs).
/// Continuous at the knee: f(x) = sign(x)·(0.5 + 0.499·tanh(2·(|x| − 0.5))).
pub fn master_limit(x: f32) -> f32 {
    let a = x.abs();
    if a <= 0.5 {
        x
    } else {
        x.signum() * (0.5 + 0.499 * ((a - 0.5) * 2.0).tanh())
    }
}

// ── Return-bus DSP: Freeverb + wet-only ping-pong delay (slice B) ─────────────

/// Original Freeverb tunings (44.1 kHz), scaled at construction.
const COMB_TUNINGS: [usize; 8] = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
const ALLPASS_TUNINGS: [usize; 4] = [556, 441, 341, 225];
const STEREO_SPREAD: usize = 23;
const FIXED_GAIN: f32 = 0.015;

struct Comb {
    buf: Vec<f32>,
    pos: usize,
    filter_store: f32,
    feedback: f32,
    damp1: f32,
    damp2: f32,
}

impl Comb {
    fn new(len: usize) -> Self {
        Comb {
            buf: vec![0.0; len.max(1)],
            pos: 0,
            filter_store: 0.0,
            feedback: 0.84,
            damp1: 0.2,
            damp2: 0.8,
        }
    }
    fn process(&mut self, input: f32) -> f32 {
        let output = self.buf[self.pos];
        self.filter_store = output * self.damp2 + self.filter_store * self.damp1;
        self.buf[self.pos] = input + self.filter_store * self.feedback;
        self.pos = (self.pos + 1) % self.buf.len();
        output
    }
}

struct Allpass {
    buf: Vec<f32>,
    pos: usize,
}

impl Allpass {
    fn new(len: usize) -> Self {
        Allpass { buf: vec![0.0; len.max(1)], pos: 0 }
    }
    fn process(&mut self, input: f32) -> f32 {
        let bufout = self.buf[self.pos];
        self.buf[self.pos] = input + bufout * 0.5;
        self.pos = (self.pos + 1) % self.buf.len();
        bufout - input
    }
}

/// Public-domain Freeverb (Schroeder/Moorer): 8 combs + 4 allpasses per
/// channel, right channel offset by STEREO_SPREAD samples. Output is 100%
/// wet — the dry path is the strip → master sum (send-bus convention).
pub struct Freeverb {
    combs_l: Vec<Comb>,
    combs_r: Vec<Comb>,
    aps_l: Vec<Allpass>,
    aps_r: Vec<Allpass>,
    wet1: f32,
    wet2: f32,
    tone: super::spatial::ToneFilter,
    predelay: super::spatial::Predelay,
}

impl Freeverb {
    /// Discard tails when a live pedal is bypassed or its mode changes.
    /// Reuses all existing storage and is safe for a control update.
    pub fn clear(&mut self) {
        for comb in self.combs_l.iter_mut().chain(self.combs_r.iter_mut()) {
            comb.buf.fill(0.);
            comb.pos = 0;
            comb.filter_store = 0.;
        }
        for allpass in self.aps_l.iter_mut().chain(self.aps_r.iter_mut()) {
            allpass.buf.fill(0.);
            allpass.pos = 0;
        }
        self.tone.clear();
        self.predelay.clear();
    }
    pub fn new(sample_rate: u32) -> Self {
        let scale = sample_rate as f64 / 44_100.0;
        let sz = |n: usize| ((n as f64 * scale).round() as usize).max(1);
        let mut fv = Freeverb {
            combs_l: COMB_TUNINGS.iter().map(|&n| Comb::new(sz(n))).collect(),
            combs_r: COMB_TUNINGS.iter().map(|&n| Comb::new(sz(n + STEREO_SPREAD))).collect(),
            aps_l: ALLPASS_TUNINGS.iter().map(|&n| Allpass::new(sz(n))).collect(),
            aps_r: ALLPASS_TUNINGS.iter().map(|&n| Allpass::new(sz(n + STEREO_SPREAD))).collect(),
            wet1: 0.75,
            wet2: 0.25,
            tone: super::spatial::ToneFilter::new(sample_rate),
            predelay: super::spatial::Predelay::new(sample_rate),
        };
        fv.set(0.5, 0.5, 1.0);
        fv
    }

    #[cfg(test)]
    fn new_set(sample_rate: u32, room: f32, damp: f32, width: f32) -> Self {
        let mut fv = Self::new(sample_rate);
        fv.set(room, damp, width);
        fv
    }

    /// Map 0..1 params onto the comb network (original Freeverb scalings).
    pub fn set(&mut self, room_size: f32, damping: f32, width: f32) {
        let feedback = 0.7 + 0.28 * room_size.clamp(0.0, 1.0);
        let damp1 = damping.clamp(0.0, 1.0) * 0.4;
        for c in self.combs_l.iter_mut().chain(self.combs_r.iter_mut()) {
            c.feedback = feedback;
            c.damp1 = damp1;
            c.damp2 = 1.0 - damp1;
        }
        let w = width.clamp(0.0, 1.0);
        self.wet1 = w / 2.0 + 0.5;
        self.wet2 = (1.0 - w) / 2.0;
    }

    pub fn process(&mut self, l: f32, r: f32) -> (f32, f32) {
        let (l, r) = self.tone.process(l, r);
        let input = self.predelay.process((l + r) * FIXED_GAIN);
        let mut out_l = 0f32;
        let mut out_r = 0f32;
        for c in &mut self.combs_l {
            out_l += c.process(input);
        }
        for c in &mut self.combs_r {
            out_r += c.process(input);
        }
        for a in &mut self.aps_l {
            out_l = a.process(out_l);
        }
        for a in &mut self.aps_r {
            out_r = a.process(out_r);
        }
        (
            out_l * self.wet1 + out_r * self.wet2,
            out_r * self.wet1 + out_l * self.wet2,
        )
    }
}

/// Wet-only ping-pong delay: mono-summed input enters the left line; each
/// line's output crosses to the other attenuated by `feedback`, so echoes
/// alternate L→R→L and decay.
pub struct PingPongDelay {
    buf_l: Vec<f32>,
    buf_r: Vec<f32>,
    pos: usize,
    delay_samples: usize,
    feedback: f32,
    sample_rate: f32,
    mode: crate::project::EchoMode,
    width: f32,
    modulation_samples: f32,
    phase: f32,
    phase_step: f32,
    tone: super::spatial::ToneFilter,
    previous_delay: usize,
    fade: usize,
    started: bool,
}

impl PingPongDelay {
    pub fn new(sample_rate: u32) -> Self {
        // A whole note at the minimum supported 20 BPM is 12 seconds.
        let max = (sample_rate as usize) * 12 + (sample_rate as usize) / 50 + 2;
        let mut d = PingPongDelay {
            buf_l: vec![0.0; max],
            buf_r: vec![0.0; max],
            pos: 0,
            delay_samples: 0,
            feedback: 0.35,
            sample_rate: sample_rate as f32,
            mode: crate::project::EchoMode::PingPong, width: 1., modulation_samples: 0.,
            phase: 0., phase_step: 0., tone: super::spatial::ToneFilter::new(sample_rate),
            previous_delay: 0, fade: 0, started: false,
        };
        d.set(300, 0.35);
        d
    }

    pub fn set(&mut self, time_ms: u32, feedback: f32) {
        let samples = (((time_ms as f32 / 1000.0) * self.sample_rate) as usize)
            .clamp(1, self.buf_l.len() - 1);
        if samples != self.delay_samples {
            self.previous_delay = self.delay_samples;
            self.fade = if self.started { 128 } else { 0 };
            self.delay_samples = samples;
        }
        self.feedback = feedback.clamp(0.0, 0.95);
    }

    pub fn configure(&mut self, settings: &crate::project::DelayReturn, bpm: f64) {
        self.set(settings.effective_time_ms(bpm), settings.feedback);
        self.mode = settings.mode;
        self.width = settings.width.clamp(0., 1.);
        self.modulation_samples = settings.modulation_ms.clamp(0., 20.)*self.sample_rate/1000.;
        self.phase_step = std::f32::consts::TAU*settings.modulation_hz.clamp(0.05, 8.)/self.sample_rate;
        self.tone.set(settings.low_cut_hz, settings.high_cut_hz);
    }

    fn read(&self, delay: f32) -> (f32, f32) {
        let delay=delay.clamp(1., (self.buf_l.len()-1) as f32);
        let whole=delay as usize;
        let fraction=delay-whole as f32;
        let a=(self.pos+self.buf_l.len()-whole)%self.buf_l.len();
        if fraction==0. { return (self.buf_l[a],self.buf_r[a]); }
        let b=(a+self.buf_l.len()-1)%self.buf_l.len();
        (self.buf_l[a]*(1.-fraction)+self.buf_l[b]*fraction,
         self.buf_r[a]*(1.-fraction)+self.buf_r[b]*fraction)
    }

    pub fn process(&mut self, l: f32, r: f32) -> (f32, f32) {
        let max = self.buf_l.len();
        let modulation = if self.modulation_samples>0. { self.phase.sin()*self.modulation_samples } else { 0. };
        self.phase+=self.phase_step;
        if self.phase>=std::f32::consts::TAU { self.phase-=std::f32::consts::TAU; }
        let (mut dl, mut dr)=self.read(self.delay_samples as f32+modulation);
        if self.fade>0 {
            let (old_l, old_r)=self.read(self.previous_delay.max(1) as f32+modulation);
            let blend=self.fade as f32/128.; dl=dl*(1.-blend)+old_l*blend; dr=dr*(1.-blend)+old_r*blend;
            self.fade-=1;
        }
        let (dl, dr)=self.tone.process(dl, dr);
        if self.mode==crate::project::EchoMode::PingPong {
            let mono = (l + r) * 0.5;
            self.buf_l[self.pos] = mono + dr * self.feedback;
            self.buf_r[self.pos] = dl * self.feedback;
        } else {
            self.buf_l[self.pos]=l+dl*self.feedback;
            self.buf_r[self.pos]=r+dr*self.feedback;
        }
        self.pos = (self.pos + 1) % max;
        self.started=true;
        // Skip the width matrix at unity for legacy sample-for-sample output.
        if self.width==1. { (dl, dr) } else { let mid=(dl+dr)*0.5; let side=(dl-dr)*0.5*self.width; (mid+side, mid-side) }
    }
}

// ── Events ────────────────────────────────────────────────────────────────────

/// Engine events, routed by strip index (= track index in the project).
/// `STRIP_UTILITY` targets the always-present utility synth (metronome,
/// previews).
/// Convert a microtonal detune in cents to a 14-bit MIDI pitch-bend value
/// (0..=16383, where 8192 is no bend) for the given bend range in semitones.
pub fn bend14_from_cents_with_range(cents: f32, range_semitones: u8) -> i32 {
    let span = f32::from(range_semitones.max(1)) * 100.0;
    let v = (8192.0 + cents / span * 8192.0).round();
    (v as i32).clamp(0, 16383)
}

/// Convert a microtonal detune in cents to a 14-bit MIDI pitch-bend value
/// (0..=16383, where 8192 is no bend). Assumes the synth's default ±2-semitone
/// (±200-cent) bend range; magnitudes beyond that clamp to the 14-bit endpoints.
pub fn bend14_from_cents(cents: f32) -> i32 {
    bend14_from_cents_with_range(cents, 2)
}

#[derive(Debug)]
pub enum AudioEvent {
    Scheduled(Box<super::scheduling::ScheduledEvent>),
    PublishU32 { target: Arc<std::sync::atomic::AtomicU32>, value: u32 },
    PublishU8 { target: Arc<std::sync::atomic::AtomicU8>, value: u8 },
    Applied { revision: u64, ack: Arc<std::sync::atomic::AtomicU64> },
    NoteOn  { strip: u8, pitch: u8, velocity: u8 },
    NoteOff { strip: u8, pitch: u8 },
    SetProgram { strip: u8, bank: u8, preset: u8 },
    /// Strip fader/pan/mute — real mixer math, not GM CCs.
    SetStripGain { strip: u8, gain: f32 },
    SetStripVolumeAutomation { strip: u8, gain: f32 },
    SetStripPan  { strip: u8, pan: f32 },
    SetStripMute { strip: u8, muted: bool },
    /// Full per-strip insert chain + the GM CC subset to the strip's synth.
    SetStripEffects { strip: u8, effects: crate::project::EffectChain },
    RawCC     { strip: u8, cc: u8, value: u8 },
    /// Track LFO output for one destination (`cc` from `ModDest::cc`), `0..=1`.
    /// Cutoff drives the strip's insert low-pass on every strip kind; volume
    /// and pan replace the fader/pan on synth-less strips (sampler, audio,
    /// CLAP) and go to the SoundFont synth as CC7/CC10 otherwise. `None`
    /// clears the override when the modulator is removed.
    Modulate  { strip: u8, cc: u8, value: Option<f32> },
    PitchBend { strip: u8, lsb: u8, msb: u8 },
    /// Trigger a one-shot sampler pad on a strip (gain = velocity 0..1).
    TriggerSample { strip: u8, pitch: u8, gain: f32 },
    // Arranged audio clips — LoadAudioClips is intercepted by the relay thread,
    // which loads the WAVs at engine SR and sends back SetAudioClips.
    LoadAudioClips { specs: Vec<(u32, String)> }, // (clip_id, path)
    SetAudioClips  { clips: Vec<(u32, Arc<Vec<f32>>, Arc<Vec<f32>>)> },
    PreparedAudioClips { clips: std::collections::HashMap<u32, (Arc<Vec<f32>>, Arc<Vec<f32>>)> },
    /// Retired audio-clip sample references handed off from the callback to the
    /// retirement worker thread so final `Arc` deallocation never runs on RT.
    RetireAudioBuffer { left: Arc<Vec<f32>>, right: Arc<Vec<f32>> },
    /// Connect the capture stream to an audio track's insert path.
    SetTrackMonitor { track_id: String, input: Box<super::track_monitor::TrackMonitorInput> },
    /// Start clip `clip_id` on `strip` from `offset_sec` for `len_sec` at the
    /// clip's own gain (track volume/pan/mute are applied by the strip).
    TriggerAudioClip {
        strip: u8,
        clip_id: u32,
        offset_sec: f32,
        len_sec: f32,
        gain: f32,
        params: AudioClipParams,
    },
    /// Stop all audio-clip voices on every strip (transport stop / seek).
    StopAudioClips,
    /// Build strips off-thread (relay) → swapped in via SetStrips.
    LoadStrips { specs: Vec<StripSpec> },
    SetStrips  { strips: Vec<Strip> },
    /// Configure both return buses from the project's `Returns` (live-safe:
    /// updates coefficients without clearing DSP buffers/tails).
    SetReturns { returns: crate::project::Returns },
    /// Tempo used by synced return effects, shared by live and offline rendering.
    SetTempo { bpm: f64 },
    /// Project time signature, forwarded to CLAP plugin transport.
    SetTimeSignature { numerator: u8, denominator: u8 },
    // ── CLAP hosting ─────────────────────────────────────────────────────────
    /// Install a freshly built plugin processor (relay/exporter → mixer).
    AddClapInstance { uid: String, processor: super::clap::ClapProcessor },
    /// Engine-intercepted: extract the processor and return it to the relay
    /// over the garbage channel (never dropped on the RT thread).
    RemoveClapInstance { uid: String },
    /// Queue a parameter change on whichever processor has `uid`.
    SetClapParam { uid: String, param_id: u32, value: f64 },
    /// Relay-intercepted: build instances for these specs (diffed).
    LoadClapInstances { specs: Vec<super::clap::ClapSlotSpec> },
    /// Relay-intercepted: open the native editor window for `uid`.
    OpenClapEditor { uid: String, reply: crossbeam_channel::Sender<Result<(), String>> },
    /// Relay-intercepted: close the native editor window for `uid`.
    CloseClapEditor { uid: String },
    /// Relay-intercepted: collect state blobs from all live instances.
    CollectClapState { reply: crossbeam_channel::Sender<Vec<(String, Vec<u8>)>> },
    /// Bypass all track inserts, CLAP FX plugins, and return buses (live A/B).
    SetFxBypass { bypassed: bool },
    /// Immediately silence every synth voice on all strips + utility.
    Panic,
}

// ── Strip construction specs ──────────────────────────────────────────────────

/// What the relay thread needs to build one strip off the RT thread.
#[derive(Debug, Clone, PartialEq)]
pub enum StripKind {
    /// Soundfont instrument. `font: None` = the project's main soundfont.
    Melodic { font: Option<String>, bank: u8, preset: u8 },
    Drum    { font: Option<String>, bank: u8, preset: u8 },
    Sampler { pads: Vec<crate::project::SamplePad> },
    /// Native SFZ multi-sampled instrument.
    Sfz     { path: String },
    Audio,
    /// CLAP instrument — no synth; the processor is looked up by uid.
    Clap,
}

#[derive(Debug, Clone)]
pub struct StripSpec {
    /// Stable track identity for live input routing on audio strips.
    pub audio_track: Option<String>,
    pub kind:    StripKind,
    pub gain:    f32,
    pub pan:     f32,
    pub muted:   bool,
    pub effects: crate::project::EffectChain,
    /// CLAP instrument slot uid, if the track's instrument is a plugin.
    pub clap_instrument: Option<String>,
    /// CLAP insert-chain slot uids, in order.
    pub clap_fx: Vec<String>,
    /// Constant microtonal detune in cents, applied as a fixed pitch bend to the
    /// strip's synth at build time. 0 = standard 12-TET.
    pub tuning_cents: f32,
    /// Pitch bend sensitivity in semitones (`1..=24`, default `2`).
    pub pitch_bend_range_semitones: u8,
    /// Precomputed audio-clip voice capacity for this strip (valid overlapping
    /// clips + headroom, floored at [`DEFAULT_CLIP_VOICE_CAPACITY`]).
    pub clip_voice_capacity: usize,
    /// L3 · True when this track is frozen (instrument + inserts bypassed once via pre-fader WAV).
    pub is_frozen: bool,
    /// L5 · Resolved index of the sidechain source strip feeding this strip's compressor.
    pub sidechain_source: Option<usize>,
    /// L5 · True when at least one other strip keys its compressor off this strip.
    pub is_sidechain_source: bool,
}

/// Sweep-line maximum simultaneous overlapping audio clips on `track_id`.
pub fn max_overlapping_clips_for_track(
    project: &crate::project::Project,
    track_id: &str,
    has_whole_file: bool,
) -> usize {
    let mut events: Vec<(f64, i32)> = Vec::new();
    for clip in &project.audio_clips {
        if clip.track == track_id && clip.len_sec > 0.0 && clip.gain > 0.0 {
            let start = clip.start_sec.max(0.0);
            let end = start + clip.len_sec;
            events.push((start, 1));
            events.push((end, -1));
        }
    }
    if has_whole_file {
        events.push((0.0, 1));
        events.push((f64::INFINITY, -1));
    }
    // End events (-1) sort before start events (+1) at identical timestamps.
    events.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut cur = 0i32;
    let mut max_overlap = 0i32;
    for (_, delta) in events {
        cur += delta;
        if cur > max_overlap {
            max_overlap = cur;
        }
    }
    max_overlap.max(0) as usize
}

impl StripSpec {
    /// One spec per project track, in track order (strip index = track index).
    /// Shared by the live sequencer and the offline exporter so both build
    /// identical mixers.
    pub fn from_project(project: &crate::project::Project) -> Vec<StripSpec> {
        use crate::project::{Instrument, TrackType};
        project.tracks.iter().enumerate().map(|(ti, t)| {
            let is_frozen = t.freeze.is_some();
            let has_whole_file = is_frozen || matches!(&t.instrument, Instrument::AudioFile { path } if !path.is_empty());
            let overlap = max_overlapping_clips_for_track(project, &t.id, has_whole_file);
            let clip_voice_capacity = overlap.saturating_add(8).max(DEFAULT_CLIP_VOICE_CAPACITY);
            let sidechain_source = t.sidechain_source.as_deref().and_then(|src_id| {
                project.tracks.iter().position(|other| other.id == src_id).filter(|&idx| idx != ti)
            });
            let is_sidechain_source = project
                .tracks
                .iter()
                .any(|other| other.id != t.id && other.sidechain_source.as_deref() == Some(t.id.as_str()));
            StripSpec {
            audio_track: (t.track_type == TrackType::Audio).then(|| t.id.clone()),
            kind: if is_frozen {
                StripKind::Audio
            } else {
                match (&t.instrument, t.track_type) {
                    (Instrument::Sampler { pads }, _) => StripKind::Sampler {
                        pads: pads.clone(),
                    },
                    (Instrument::Clap(_), _) => StripKind::Clap,
                    (Instrument::Sfz { path }, _) => StripKind::Sfz { path: path.clone() },
                    (Instrument::AudioFile { .. }, _) | (_, TrackType::Audio) => StripKind::Audio,
                    (Instrument::Soundfont { preset, bank, soundfont }, ty) => {
                        let font = soundfont.clone().filter(|p| !p.is_empty());
                        if ty == TrackType::Drum {
                            StripKind::Drum { font, bank: *bank, preset: *preset }
                        } else {
                            StripKind::Melodic { font, bank: *bank, preset: *preset }
                        }
                    }
                }
            },
            gain: t.volume,
            pan: t.pan,
            muted: t.muted,
            effects: t.effects.clone(),
            clap_instrument: if is_frozen {
                None
            } else {
                match &t.instrument {
                    Instrument::Clap(s) => Some(s.uid.clone()),
                    _ => None,
                }
            },
            clap_fx: if is_frozen {
                Vec::new()
            } else {
                t.clap_fx.iter().map(|s| s.uid.clone()).collect()
            },
            tuning_cents: t.tuning_cents,
            pitch_bend_range_semitones: t.pitch_bend_range_semitones,
            clip_voice_capacity,
            is_frozen,
            sidechain_source,
            is_sidechain_source,
        }}).collect()
    }
}

// ── Strip + Mixer ─────────────────────────────────────────────────────────────

const MAX_BLOCK: usize = 8192;

const MAX_SAMPLE_VOICES: usize = 128;
pub const DEFAULT_CLIP_VOICE_CAPACITY: usize = 16;
const RETIRED_CLIP_BUFFER_CAPACITY: usize = 128;
const DEFERRED_CLAP_GARBAGE_CAPACITY: usize = 64;
pub static SAMPLER_VOICE_STEALS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static CLIP_VOICE_OVERLOADS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static DEFERRED_CLAP_TEARDOWNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct SampleTake {
    left: Arc<Vec<f32>>,
    right: Arc<Vec<f32>>,
    gain: f32,
}
struct VelocityLayer {
    min: u8,
    max: u8,
    takes: Vec<SampleTake>,
    next: usize,
}

/// Built off-thread. Matching velocity layers rotate deterministically, while
/// uncovered velocities use the original pad. Existing voices retain their take.
pub struct SamplerPadAudio {
    /// Note-off releases the voice (≈30 ms fade) instead of playing to the end.
    pub gate: bool,
    fallback: SampleTake,
    layers: Vec<VelocityLayer>,
}
impl SamplerPadAudio {
    pub fn new(left: Arc<Vec<f32>>, right: Arc<Vec<f32>>, gain: f32) -> Self {
        Self { gate: false, fallback: SampleTake { left, right, gain }, layers: Vec::new() }
    }
    fn add_take(&mut self, min: u8, max: u8, left: Arc<Vec<f32>>, right: Arc<Vec<f32>>, gain: f32) {
        let take = SampleTake { left, right, gain };
        if let Some(layer) = self.layers.iter_mut().find(|l| l.min == min && l.max == max) {
            layer.takes.push(take);
        } else {
            self.layers.push(VelocityLayer { min, max, takes: vec![take], next: 0 });
        }
    }
    fn select(&mut self, velocity: u8) -> (Option<usize>, usize) {
        for (index, layer) in self.layers.iter_mut().enumerate() {
            if velocity >= layer.min && velocity <= layer.max {
                let take = layer.next;
                layer.next = (take + 1) % layer.takes.len();
                return (Some(index), take);
            }
        }
        (None, 0)
    }
}
struct SampleVoice {
    pitch: u8,
    layer: Option<usize>,
    take: usize,
    position: usize,
    gain: f32,
    /// Frames left of a note-off release (`None` = still held / one-shot).
    release: Option<usize>,
}

/// One mixer channel. Built off the RT thread (relay), processed on it.
/// Playback modifiers for `AudioEvent::TriggerAudioClip` (Copy, zero-allocation on RT thread).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioClipParams {
    pub reversed: bool,
    pub playback_rate: f32,
    pub preserve_pitch: bool,
    pub fade_in_sec: f32,
    pub fade_out_sec: f32,
}

impl Default for AudioClipParams {
    fn default() -> Self {
        Self {
            reversed: false,
            playback_rate: 1.0,
            preserve_pitch: true,
            fade_in_sec: 0.0,
            fade_out_sec: 0.0,
        }
    }
}

/// Active audio-clip voice on a strip (zero heap allocations during RT rendering).
struct ClipVoice {
    left: Arc<Vec<f32>>,
    right: Arc<Vec<f32>>,
    src_start: usize,
    src_end: usize,
    out_pos: usize,
    out_len: usize,
    fade_in: usize,
    fade_out: usize,
    gain: f32,
    reversed: bool,
    rate: f32,
    preserve_pitch: bool,
}

#[inline]
fn sample_lerp(buf: &[f32], pos: f64, lo: usize, hi_inclusive: usize) -> f32 {
    if lo > hi_inclusive || hi_inclusive >= buf.len() {
        return 0.0;
    }
    let clamped = pos.clamp(lo as f64, hi_inclusive as f64);
    let idx = clamped.floor() as usize;
    let frac = (clamped - idx as f64) as f32;
    let a = buf[idx];
    let b = buf[(idx + 1).min(hi_inclusive)];
    a + (b - a) * frac
}

impl ClipVoice {
    #[inline]
    fn sample_at(&self, out_k: usize) -> (f32, f32) {
        if self.src_start >= self.src_end || self.src_end > self.left.len() {
            return (0.0, 0.0);
        }
        let hi = self.src_end - 1;
        let rate = f64::from(self.rate);
        if !self.preserve_pitch || (self.rate - 1.0).abs() < 1e-4 {
            let off = out_k as f64 * rate;
            let pos = if self.reversed {
                hi as f64 - off
            } else {
                self.src_start as f64 + off
            };
            (
                sample_lerp(&self.left, pos, self.src_start, hi),
                sample_lerp(&self.right, pos, self.src_start, hi),
            )
        } else {
            // Pure-Rust zero-allocation 2-grain overlapping Hann-windowed time-stretcher.
            const GRAIN_LEN: usize = 2048;
            const HOP: usize = GRAIN_LEN / 2;
            let g0 = out_k / HOP;
            let mut sum_l = 0.0f32;
            let mut sum_r = 0.0f32;
            let mut w_sum = 0.0f32;
            let start_g = g0.saturating_sub(1);
            for g in start_g..=g0 {
                let g_out = g * HOP;
                if out_k < g_out || out_k - g_out >= GRAIN_LEN {
                    continue;
                }
                let p = out_k - g_out;
                let phase = std::f32::consts::TAU * (p as f32) / (GRAIN_LEN as f32);
                let w = 0.5 * (1.0 - phase.cos());
                let anchor = (g_out as f64) * rate;
                let pos = if self.reversed {
                    hi as f64 - anchor - (p as f64)
                } else {
                    self.src_start as f64 + anchor + (p as f64)
                };
                if pos >= self.src_start as f64 && pos <= hi as f64 {
                    sum_l += w * sample_lerp(&self.left, pos, self.src_start, hi);
                    sum_r += w * sample_lerp(&self.right, pos, self.src_start, hi);
                    w_sum += w;
                }
            }
            if w_sum > 1e-4 {
                (sum_l / w_sum, sum_r / w_sum)
            } else {
                (0.0, 0.0)
            }
        }
    }
}

pub struct Strip {
    audio_track: Option<String>,
    /// Per-strip synthesizer; None for sampler/audio/SFZ strips.
    pub synth: Option<rustysynth::Synthesizer>,
    /// Native SFZ multi-sampled synthesizer, if this track uses an `.sfz` file.
    pub sfz: Option<super::sfz::SfzSynth>,
    /// GM channel inside this strip's synth: 9 for drums, else 0.
    pub gm_channel: i32,
    /// Pitch -> preloaded base sample, velocity layers and alternate takes.
    pub pads: std::collections::HashMap<u8, SamplerPadAudio>,
    /// Active one-shots retain indices into their chosen preloaded take.
    sample_voices: Vec<SampleVoice>,
    /// Active audio-clip voices.
    clip_voices: Vec<ClipVoice>,
    pub inserts: InsertChain,
    pub gain:  f32,
    pub pan:   f32,
    pub muted: bool,
    /// Post-fader send levels to the shared return buses (0..1).
    pub send_reverb: f32,
    pub send_delay:  f32,
    /// CLAP instrument slot uid (processor lives in `Mixer.clap`).
    pub clap_instrument: Option<String>,
    /// CLAP insert chain, in order (uids into `Mixer.clap`).
    pub clap_fx: Vec<String>,
    pub meter: Arc<StripMeter>,
    /// Smoothed left/right fader gains actually applied; they glide to the
    /// fader/pan/mute targets so edits and mutes never click.
    gain_l: f32,
    gain_r: f32,
    /// False until the first rendered block (which adopts the targets at once).
    gain_primed: bool,
    /// LFO overrides of the fader and pan (synth-less strips only).
    mod_gain: Option<f32>,
    mod_pan: Option<f32>,
    volume_automation: f32,
    base_tuning_cents: f32,
    pitch_bend_range_semitones: u8,
    /// L3 · Frozen strip bypasses built-in & CLAP inserts once while keeping fader/pan/sends live.
    pub is_frozen: bool,
    /// L5 · Sidechain source strip index feeding this strip's compressor detector.
    pub sidechain_source: Option<usize>,
    /// L5 · Preallocated post-fader tap buffers (empty unless another strip keys off this strip).
    pub sidechain_out_l: Vec<f32>,
    pub sidechain_out_r: Vec<f32>,
}

impl Strip {
    fn trigger_sample(&mut self, pitch: u8, gain: f32) {
        if !gain.is_finite() || gain <= 0. { return; }
        let Some(pad) = self.pads.get_mut(&pitch) else { return };
        let (layer, take) = pad.select((gain * 127.).round().clamp(1., 127.) as u8);
        if self.sample_voices.len() == MAX_SAMPLE_VOICES {
            self.sample_voices.remove(0);
            SAMPLER_VOICE_STEALS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.sample_voices.push(SampleVoice { pitch, layer, take, position: 0, gain, release: None });
    }

    /// Note-off for a gated pad: release the oldest still-held voice of this
    /// pitch, so overlapping repeats each keep their own length.
    fn release_sample(&mut self, pitch: u8, release_frames: usize) {
        if !self.pads.get(&pitch).is_some_and(|pad| pad.gate) { return; }
        if let Some(voice) = self.sample_voices.iter_mut().find(|v| v.pitch == pitch && v.release.is_none()) {
            voice.release = Some(release_frames.max(1));
        }
    }

    /// A synthless strip (sampler/audio) with bypass inserts at unity.
    pub fn new(sample_rate: u32) -> Self {
        Self::with_clip_capacity(sample_rate, DEFAULT_CLIP_VOICE_CAPACITY)
    }

    /// Build a strip with a precomputed audio-clip voice capacity reserved
    /// outside the audio callback.
    pub fn with_clip_capacity(sample_rate: u32, clip_voice_capacity: usize) -> Self {
        Strip {
            audio_track: None,
            synth: None,
            sfz: None,
            gm_channel: 0,
            pads: std::collections::HashMap::new(),
            sample_voices: Vec::with_capacity(MAX_SAMPLE_VOICES),
            clip_voices: Vec::with_capacity(clip_voice_capacity.max(1)),
            inserts: InsertChain::new(sample_rate),
            gain: 1.0,
            pan: 0.0,
            muted: false,
            send_reverb: 0.0,
            send_delay: 0.0,
            clap_instrument: None,
            clap_fx: Vec::new(),
            meter: Arc::new(StripMeter::new()),
            gain_l: 0.0,
            gain_r: 0.0,
            gain_primed: false,
            mod_gain: None,
            mod_pan: None,
            volume_automation: 1.0,
            base_tuning_cents: 0.0,
            pitch_bend_range_semitones: 2,
            is_frozen: false,
            sidechain_source: None,
            sidechain_out_l: Vec::new(),
            sidechain_out_r: Vec::new(),
        }
    }

    fn synth_msg(&mut self, msg: i32, d1: i32, d2: i32) {
        if let Some(s) = self.synth.as_mut() {
            s.process_midi_message(self.gm_channel, msg, d1, d2);
        }
    }
}

impl std::fmt::Debug for Strip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Strip")
            .field("synth", &self.synth.is_some())
            .field("gm_channel", &self.gm_channel)
            .field("gain", &self.gain)
            .field("pan", &self.pan)
            .field("muted", &self.muted)
            .finish()
    }
}

/// FX unit of one return bus.
pub enum ReturnFx {
    Reverb(Freeverb),
    Delay(PingPongDelay),
}

/// One send-return bus: strips accumulate into `in_l/in_r` (post-fader ×
/// send level); `render_block` runs the FX, meters, and sums into master.
pub struct ReturnBus {
    fx: ReturnFx,
    pub gain: f32,
    pub muted: bool,
    pub meter: Arc<StripMeter>,
    in_l: Vec<f32>,
    in_r: Vec<f32>,
}

impl ReturnBus {
    fn new(fx: ReturnFx, meter: Arc<StripMeter>) -> Self {
        ReturnBus {
            fx,
            gain: 1.0,
            muted: false,
            meter,
            in_l: vec![0.0; MAX_BLOCK],
            in_r: vec![0.0; MAX_BLOCK],
        }
    }
}

pub struct Mixer {
    pub strips: Vec<Strip>,
    /// Always-available synth for metronome/utility events (None if no soundfont).
    pub utility: Option<rustysynth::Synthesizer>,
    /// Shared audio-clip buffers: clip_id -> (L, R).
    pub audio_clips: std::collections::HashMap<u32, (Arc<Vec<f32>>, Arc<Vec<f32>>)>,
    /// Send-return buses: [0] = reverb, [1] = delay.
    pub returns: [ReturnBus; 2],
    /// Live CLAP processors keyed by slot uid — outside the strip rebuild
    /// cycle so project edits never re-instantiate plugins.
    pub clap: std::collections::HashMap<String, super::clap::ClapProcessor>,
    pub master_meter: Arc<StripMeter>,
    pub sample_rate: u32,
    pub(super) track_monitor: Option<(String, Box<super::track_monitor::TrackMonitorInput>)>,
    scratch_l: Vec<f32>,
    scratch_r: Vec<f32>,
    tap_l: Vec<f32>,
    tap_r: Vec<f32>,
    vis_tap: Option<(Arc<AtomicU8>, Arc<Mutex<crate::dsp::output::OutputHistory>>)>,
    bpm: f64,
    returns_settings: crate::project::Returns,
    /// Global FX bypass: skips track built-in inserts, CLAP FX, and return buses.
    pub fx_bypass: bool,
    /// Pre-reserved staging queue holding finished/evicted clip sample `Arc`s
    /// until the audio callback flushes them to the off-thread retirement ring.
    retired_clips: Vec<(Arc<Vec<f32>>, Arc<Vec<f32>>)>,
    /// Bounded FIFO queue holding CLAP processors waiting to cross a full
    /// `clap_garbage` channel back to the main/relay thread without dropping
    /// plugin ownership on the RT audio thread or breaking repeated-UID order.
    deferred_clap_garbage: std::collections::VecDeque<(String, super::clap::ClapProcessor)>,
    /// L5 · Preallocated topological strip render order (zero callback allocations).
    routing_order: [usize; MAX_STRIPS],
    routing_len: usize,
    /// L5 · Preallocated sidechain key scratch buffers (zero callback allocations).
    sc_key_l: Vec<f32>,
    sc_key_r: Vec<f32>,
}

/// Linear de-click envelope for a voice of length `len`, position
/// `pos_in_voice`. `fade_in` ramps 0→1 over the first `fade` samples
/// (skipped for percussive one-shots to keep their attack); the tail always
/// ramps 1→0 over the last `fade` samples.
fn declick_env(pos_in_voice: usize, len: usize, fade: usize, fade_in: bool) -> f32 {
    if len == 0 { return 0.0; }
    let fade = fade.min(len / 2).max(1);
    if fade_in && pos_in_voice < fade {
        pos_in_voice as f32 / fade as f32
    } else if pos_in_voice + fade >= len {
        (len - pos_in_voice.min(len)) as f32 / fade as f32
    } else {
        1.0
    }
}

impl Mixer {
    pub fn new(
        sample_rate: u32,
        utility: Option<rustysynth::Synthesizer>,
        master_meter: Arc<StripMeter>,
        return_meters: [Arc<StripMeter>; 2],
    ) -> Self {
        let [rm0, rm1] = return_meters;
        Mixer {
            strips: Vec::new(),
            utility,
            audio_clips: std::collections::HashMap::new(),
            returns: [
                ReturnBus::new(ReturnFx::Reverb(Freeverb::new(sample_rate)), rm0),
                ReturnBus::new(ReturnFx::Delay(PingPongDelay::new(sample_rate)), rm1),
            ],
            clap: std::collections::HashMap::new(),
            master_meter,
            sample_rate,
            track_monitor: None,
            scratch_l: vec![0.0; MAX_BLOCK],
            scratch_r: vec![0.0; MAX_BLOCK],
            tap_l: vec![0.0; MAX_BLOCK],
            tap_r: vec![0.0; MAX_BLOCK],
            vis_tap: None,
            bpm: 120.,
            returns_settings: crate::project::Returns::default(),
            fx_bypass: false,
            retired_clips: Vec::with_capacity(RETIRED_CLIP_BUFFER_CAPACITY),
            deferred_clap_garbage: std::collections::VecDeque::with_capacity(
                DEFERRED_CLAP_GARBAGE_CAPACITY,
            ),
            routing_order: std::array::from_fn(|i| i),
            routing_len: 0,
            sc_key_l: vec![0.0; MAX_BLOCK],
            sc_key_r: vec![0.0; MAX_BLOCK],
        }
    }

    /// True when the deferred CLAP teardown queue has space for another retired
    /// processor without growing on the RT callback.
    pub fn has_clap_retire_capacity(&self) -> bool {
        self.deferred_clap_garbage.len() < DEFERRED_CLAP_GARBAGE_CAPACITY
    }

    /// Hand a removed or replaced CLAP processor off to `clap_garbage` in strict
    /// FIFO order; if the bounded channel is full, retain ownership in
    /// `deferred_clap_garbage` so the RT callback never drops a plugin processor.
    pub fn retire_clap_processor(
        &mut self,
        uid: String,
        processor: super::clap::ClapProcessor,
        clap_garbage: &crossbeam_channel::Sender<(String, super::clap::ClapProcessor)>,
    ) {
        self.flush_deferred_clap(clap_garbage);
        if self.deferred_clap_garbage.is_empty() {
            match clap_garbage.try_send((uid, processor)) {
                Ok(()) => return,
                Err(crossbeam_channel::TrySendError::Full((uid, processor))) => {
                    DEFERRED_CLAP_TEARDOWNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    self.deferred_clap_garbage.push_back((uid, processor));
                    return;
                }
                Err(crossbeam_channel::TrySendError::Disconnected((uid, processor))) => {
                    // Relay shut down; retain in queue until Mixer itself drops off-callback.
                    self.deferred_clap_garbage.push_back((uid, processor));
                    return;
                }
            }
        }
        DEFERRED_CLAP_TEARDOWNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.deferred_clap_garbage.push_back((uid, processor));
    }

    /// Flush deferred CLAP processors in strict FIFO order without blocking.
    pub fn flush_deferred_clap(
        &mut self,
        clap_garbage: &crossbeam_channel::Sender<(String, super::clap::ClapProcessor)>,
    ) {
        while let Some((uid, processor)) = self.deferred_clap_garbage.pop_front() {
            match clap_garbage.try_send((uid, processor)) {
                Ok(()) => {}
                Err(crossbeam_channel::TrySendError::Full((uid, processor)))
                | Err(crossbeam_channel::TrySendError::Disconnected((uid, processor))) => {
                    self.deferred_clap_garbage.push_front((uid, processor));
                    break;
                }
            }
        }
    }

    pub fn deferred_clap_count(&self) -> usize {
        self.deferred_clap_garbage.len()
    }

    /// Move finished or evicted audio-clip sample references into `retire_tx`
    /// so final `Arc<Vec<f32>>` deallocation happens on the retirement worker
    /// thread rather than inside the RT audio callback.
    pub fn flush_retired_clips(&mut self, retire_tx: &mut ringbuf::HeapProd<AudioEvent>) {
        use ringbuf::traits::{Observer, Producer};
        while !self.retired_clips.is_empty() && retire_tx.vacant_len() > 0 {
            if let Some((left, right)) = self.retired_clips.pop() {
                if let Err(AudioEvent::RetireAudioBuffer { left, right }) =
                    retire_tx.try_push(AudioEvent::RetireAudioBuffer { left, right })
                {
                    if self.retired_clips.len() < self.retired_clips.capacity() {
                        self.retired_clips.push((left, right));
                    }
                    break;
                }
            }
        }
    }

    /// Attach a lock-free per-track / per-return live audio tap for UI spectrum analysis.
    pub fn set_vis_tap(
        &mut self,
        target: Arc<AtomicU8>,
        buf: Arc<Mutex<crate::dsp::output::OutputHistory>>,
    ) {
        self.vis_tap = Some((target, buf));
    }

    fn strip_mut(&mut self, idx: u8) -> Option<&mut Strip> {
        self.strips.get_mut(idx as usize)
    }

    /// Extract a processor for teardown elsewhere (never drop on the RT thread).
    pub fn remove_clap(&mut self, uid: &str) -> Option<super::clap::ClapProcessor> {
        for strip in &self.strips {
            if strip.clap_instrument.as_deref() == Some(uid) {
                strip.meter.set_keys([0; 2]);
            }
        }
        self.clap.remove(uid)
    }

    /// Route one event. Unknown strip indices are dropped silently. The legacy
    /// preview-clip variants and `LoadStrips`/`LoadAudioClips` (relay-handled)
    /// are no-ops here.
    pub fn handle_event(&mut self, ev: AudioEvent) {
        match ev {
            AudioEvent::PublishU32 { target, value } => { target.store(value, std::sync::atomic::Ordering::Release); },
            AudioEvent::PublishU8 { target, value } => { target.store(value, std::sync::atomic::Ordering::Release); },
            AudioEvent::Applied { revision, ack } => { ack.store(revision, std::sync::atomic::Ordering::Release); },
            AudioEvent::NoteOn { strip, pitch, velocity } => {
                if strip == STRIP_UTILITY {
                    if let Some(s) = self.utility.as_mut() {
                        s.note_on(9, pitch as i32, velocity as i32);
                    }
                } else {
                    let Mixer { strips, clap, .. } = self;
                    if let Some(st) = strips.get_mut(strip as usize) {
                        // CLAP instrument strips: queue a plugin note event.
                        if let Some(p) = st.clap_instrument.as_ref().and_then(|u| clap.get_mut(u)) {
                            p.queue_note_on(pitch, velocity);
                            st.meter.set_key(pitch, velocity != 0 && !st.muted);
                        } else if let Some(sfz) = st.sfz.as_mut() {
                            sfz.note_on(pitch, velocity);
                            st.meter.set_keys(if st.muted { [0; 2] } else { sfz.active_keys() });
                        } else if st.synth.is_none() && st.pads.contains_key(&pitch) {
                            // Sampler strips: a matching pad plays as a one-shot.
                            st.trigger_sample(pitch, velocity as f32 / 127.0);
                        } else if let Some(s) = st.synth.as_mut() {
                            s.note_on(st.gm_channel, pitch as i32, velocity as i32);
                            st.meter.set_key(pitch, velocity != 0 && !st.muted);
                        }
                    }
                }
            }
            AudioEvent::NoteOff { strip, pitch } => {
                if strip == STRIP_UTILITY {
                    if let Some(s) = self.utility.as_mut() {
                        s.note_off(9, pitch as i32);
                    }
                } else {
                    let Mixer { strips, clap, .. } = self;
                    if let Some(st) = strips.get_mut(strip as usize) {
                        if let Some(p) = st.clap_instrument.as_ref().and_then(|u| clap.get_mut(u)) {
                            p.queue_note_off(pitch);
                            st.meter.set_key(pitch, false);
                        } else if let Some(sfz) = st.sfz.as_mut() {
                            sfz.note_off(pitch);
                            st.meter.set_keys(if st.muted { [0; 2] } else { sfz.active_keys() });
                        } else if let Some(s) = st.synth.as_mut() {
                            s.note_off(st.gm_channel, pitch as i32);
                            st.meter.set_key(pitch, false);
                        } else {
                            st.release_sample(pitch, (self.sample_rate as f32 * 0.03) as usize);
                        }
                    }
                }
            }
            AudioEvent::SetProgram { strip, bank, preset } => {
                if let Some(st) = self.strip_mut(strip) {
                    st.synth_msg(0xB0, 0, (bank >> 7) as i32);
                    st.synth_msg(0xB0, 32, (bank & 0x7F) as i32);
                    st.synth_msg(0xC0, preset as i32, 0);
                }
            }
            AudioEvent::SetStripGain { strip, gain } => {
                if let Some(st) = self.strip_mut(strip) { st.gain = gain.clamp(0.0, 2.0); }
            }
            AudioEvent::SetStripVolumeAutomation { strip, gain } => {
                if let Some(st) = self.strip_mut(strip) {
                    st.volume_automation = gain.clamp(0.0, 2.0);
                }
            }
            AudioEvent::SetStripPan { strip, pan } => {
                if let Some(st) = self.strip_mut(strip) { st.pan = pan.clamp(-1.0, 1.0); }
            }
            AudioEvent::SetStripMute { strip, muted } => {
                let Mixer { strips, clap, .. } = self;
                if let Some(st) = strips.get_mut(strip as usize) {
                    st.muted = muted;
                    if muted {
                        st.meter.set_keys([0; 2]);
                        st.synth_msg(0xB0, 64, 0);  // Sustain off
                        st.synth_msg(0xB0, 1, 0);   // Mod wheel reset
                        st.synth_msg(0xB0, 11, 127); // Expression reset
                        let bend = bend14_from_cents_with_range(st.base_tuning_cents, st.pitch_bend_range_semitones);
                        st.synth_msg(0xE0, bend & 0x7F, (bend >> 7) & 0x7F);
                        st.synth_msg(0xB0, 123, 0); // All Notes Off, so unmute is clean
                        if let Some(sfz) = st.sfz.as_mut() {
                            sfz.control_change(64, 0);
                            sfz.control_change(1, 0);
                            sfz.control_change(11, 127);
                            sfz.set_pitch_bend((bend & 0x7F) as u8, ((bend >> 7) & 0x7F) as u8, st.pitch_bend_range_semitones);
                            sfz.control_change(123, 0);
                        }
                        if let Some(p) = st.clap_instrument.as_ref().and_then(|u| clap.get_mut(u)) {
                            p.queue_all_notes_off();
                        }
                    }
                }
            }
            AudioEvent::SetStripEffects { strip, effects } => {
                if let Some(st) = self.strip_mut(strip) {
                    st.inserts.configure(&effects);
                    // `reverb` is the send to the shared reverb bus (slice B);
                    // CC91 is no longer forwarded. Other GM CCs still apply.
                    st.send_reverb = effects.reverb.clamp(0.0, 1.0);
                    st.send_delay = effects.send_delay.clamp(0.0, 1.0);
                    let cc = |v: f32| (v.clamp(0.0, 1.0) * 127.0) as i32;
                    st.synth_msg(0xB0, 93, cc(effects.chorus));
                    st.synth_msg(0xB0, 74, cc(effects.cutoff));
                    st.synth_msg(0xB0, 71, cc(effects.resonance));
                    st.synth_msg(0xB0, 1,  cc(effects.lfo_depth));
                }
            }
            AudioEvent::SetReturns { returns } => {
                let rv = &mut self.returns[0];
                rv.gain = returns.reverb.gain.clamp(0.0, 1.25);
                rv.muted = returns.reverb.muted;
                if let ReturnFx::Reverb(f) = &mut rv.fx {
                    f.set(returns.reverb.room_size, returns.reverb.damping, returns.reverb.width);
                    f.tone.set(returns.reverb.low_cut_hz, returns.reverb.high_cut_hz);
                    f.predelay.set(returns.reverb.predelay_ms);
                }
                let dl = &mut self.returns[1];
                dl.gain = returns.delay.gain.clamp(0.0, 1.25);
                dl.muted = returns.delay.muted;
                if let ReturnFx::Delay(d) = &mut dl.fx {
                    d.configure(&returns.delay, self.bpm);
                }
                self.returns_settings = returns;
            }
            AudioEvent::SetTempo { bpm } => {
                self.bpm = bpm.clamp(20., 300.);
                if let ReturnFx::Delay(d) = &mut self.returns[1].fx {
                    d.configure(&self.returns_settings.delay, self.bpm);
                }
                for p in self.clap.values_mut() {
                    p.set_tempo(self.bpm);
                }
            }
            AudioEvent::SetTimeSignature { numerator, denominator } => {
                for p in self.clap.values_mut() {
                    p.set_time_signature(numerator, denominator);
                }
            }
            AudioEvent::RawCC { strip, cc, value } => {
                if strip == STRIP_UTILITY {
                    if let Some(s) = self.utility.as_mut() {
                        s.process_midi_message(9, 0xB0, cc as i32, value as i32);
                    }
                } else if let Some(st) = self.strip_mut(strip) {
                    st.synth_msg(0xB0, cc as i32, value as i32);
                    if let Some(sfz) = st.sfz.as_mut() {
                        sfz.control_change(cc, value);
                        if matches!(cc, 120 | 123) {
                            st.meter.set_keys([0; 2]);
                        }
                    }
                    if st.synth.is_some() && matches!(cc, 120 | 123) {
                        st.meter.set_keys([0; 2]);
                    }
                }
            }
            AudioEvent::Modulate { strip, cc, value } => {
                if let Some(st) = self.strip_mut(strip) {
                    let value = value.map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 });
                    let synthless = st.synth.is_none();
                    match cc {
                        74 => st.inserts.modulate_cutoff(value),
                        7 if synthless => st.mod_gain = value,
                        10 if synthless => st.mod_pan = value.map(|v| v * 2.0 - 1.0),
                        // SoundFont/SFZ strips keep their CC response;
                        // clearing restores the GM defaults (volume 100, pan centre).
                        _ => {
                            let default = match cc { 7 => Some(100), 10 => Some(64), _ => None };
                            if let Some(v) = value.map(|v| (v * 127.0).round() as i32).or(default) {
                                st.synth_msg(0xB0, cc as i32, v);
                                if let Some(sfz) = st.sfz.as_mut() {
                                    sfz.control_change(cc, v.clamp(0, 127) as u8);
                                }
                            }
                        }
                    }
                }
            }
            AudioEvent::PitchBend { strip, lsb, msb } => {
                if let Some(st) = self.strip_mut(strip) {
                    st.synth_msg(0xE0, lsb as i32, msb as i32);
                    if let Some(sfz) = st.sfz.as_mut() {
                        sfz.set_pitch_bend(lsb, msb, st.pitch_bend_range_semitones);
                    }
                }
            }
            AudioEvent::TriggerSample { strip, pitch, gain } => {
                if let Some(st) = self.strip_mut(strip) {
                    if st.pads.contains_key(&pitch) {
                        st.trigger_sample(pitch, gain);
                    }
                }
            }
            AudioEvent::PreparedAudioClips { clips } => { self.audio_clips = clips; }
            AudioEvent::SetTrackMonitor { track_id, input } => { self.track_monitor = Some((track_id, input)); }
            AudioEvent::SetAudioClips { clips } => {
                self.audio_clips.clear();
                for (id, l, r) in clips {
                    self.audio_clips.insert(id, (l, r));
                }
            }
            AudioEvent::TriggerAudioClip {
                strip,
                clip_id,
                offset_sec,
                len_sec,
                gain,
                params,
            } => {
                let sr = self.sample_rate;
                let Some((l, r)) = self.audio_clips.get(&clip_id) else { return };
                let (l, r) = (Arc::clone(l), Arc::clone(r));
                let rate = if params.playback_rate.is_finite() {
                    params
                        .playback_rate
                        .clamp(crate::project::MIN_PLAYBACK_RATE, crate::project::MAX_PLAYBACK_RATE)
                } else {
                    1.0
                };
                let src_start = (offset_sec.max(0.0) * sr as f32) as usize;
                let out_len = (len_sec.max(0.0) * sr as f32).round() as usize;
                let src_span = (out_len as f64 * f64::from(rate)).ceil() as usize;
                let src_end = src_start.saturating_add(src_span).min(l.len());
                let usable_out_len = if src_start < src_end {
                    let max_out = ((src_end - src_start) as f64 / f64::from(rate)).ceil() as usize;
                    out_len.min(max_out)
                } else {
                    0
                };
                if usable_out_len > 0 && src_start < src_end {
                    let retired = &mut self.retired_clips;
                    if let Some(st) = self.strips.get_mut(strip as usize) {
                        if st.clip_voices.len() == st.clip_voices.capacity() {
                            CLIP_VOICE_OVERLOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if st.clip_voices.capacity() == 0 {
                                if retired.len() < retired.capacity() {
                                    retired.push((l, r));
                                }
                                return;
                            }
                            let evicted = st.clip_voices.remove(0);
                            if retired.len() < retired.capacity() {
                                retired.push((evicted.left, evicted.right));
                            }
                        }
                        let fade_in = ((params.fade_in_sec.max(0.0) * sr as f32) as usize)
                            .min(usable_out_len / 2);
                        let fade_out = ((params.fade_out_sec.max(0.0) * sr as f32) as usize)
                            .min(usable_out_len / 2);
                        st.clip_voices.push(ClipVoice {
                            left: l,
                            right: r,
                            src_start,
                            src_end,
                            out_pos: 0,
                            out_len: usable_out_len,
                            fade_in,
                            fade_out,
                            gain,
                            reversed: params.reversed,
                            rate,
                            preserve_pitch: params.preserve_pitch,
                        });
                    } else if retired.len() < retired.capacity() {
                        retired.push((l, r));
                    }
                } else if self.retired_clips.len() < self.retired_clips.capacity() {
                    self.retired_clips.push((l, r));
                }
            }
            AudioEvent::StopAudioClips => {
                // Ramp clip voices out (~3 ms) via declick_env rather than a hard cut.
                let fade = ((self.sample_rate as f32 * 0.003) as usize).max(1);
                for st in &mut self.strips {
                    for v in &mut st.clip_voices {
                        v.out_len = (v.out_pos + fade).min(v.out_len);
                    }
                }
            }
            AudioEvent::SetStrips { mut strips } => {
                strips.truncate(MAX_STRIPS);
                self.routing_len = compute_strip_routing_order_into(&strips, &mut self.routing_order);
                self.strips = strips;
            }
            AudioEvent::Panic => {
                for st in &mut self.strips {
                    st.meter.set_keys([0; 2]);
                    st.synth_msg(0xB0, 64, 0);   // Sustain off
                    st.synth_msg(0xB0, 1, 0);    // Mod wheel reset
                    st.synth_msg(0xB0, 11, 127); // Expression reset
                    let bend = bend14_from_cents_with_range(st.base_tuning_cents, st.pitch_bend_range_semitones);
                    st.synth_msg(0xE0, bend & 0x7F, (bend >> 7) & 0x7F);
                    st.synth_msg(0xB0, 120, 0);  // All Sound Off
                    st.synth_msg(0xB0, 123, 0);  // All Notes Off
                    if let Some(sfz) = st.sfz.as_mut() {
                        sfz.control_change(64, 0);
                        sfz.control_change(1, 0);
                        sfz.control_change(11, 127);
                        sfz.set_pitch_bend((bend & 0x7F) as u8, ((bend >> 7) & 0x7F) as u8, st.pitch_bend_range_semitones);
                        sfz.control_change(120, 0);
                    }
                    st.sample_voices.clear();
                    for pad in st.pads.values_mut() { for layer in &mut pad.layers { layer.next = 0; } }
                }
                for p in self.clap.values_mut() {
                    p.queue_all_notes_off();
                }
                if let Some(s) = self.utility.as_mut() {
                    for ch in 0..16 {
                        s.process_midi_message(ch, 0xB0, 120, 0);
                        s.process_midi_message(ch, 0xB0, 123, 0);
                    }
                }
            }
            AudioEvent::AddClapInstance { uid, processor } => {
                self.clap.insert(uid, processor);
            }
            AudioEvent::SetClapParam { uid, param_id, value } => {
                if let Some(p) = self.clap.get_mut(&uid) {
                    p.queue_param(param_id, value);
                }
            }
            AudioEvent::SetFxBypass { bypassed } => {
                self.fx_bypass = bypassed;
            }
            // Relay/engine-handled variants: no-ops here.
            AudioEvent::Scheduled(_)
            | AudioEvent::RetireAudioBuffer { .. }
            | AudioEvent::RemoveClapInstance { .. }
            | AudioEvent::LoadClapInstances { .. }
            | AudioEvent::OpenClapEditor { .. }
            | AudioEvent::CloseClapEditor { .. }
            | AudioEvent::CollectClapState { .. }
            | AudioEvent::LoadStrips { .. }
            | AudioEvent::LoadAudioClips { .. } => {}
        }
    }

    /// Render `out_l.len()` frames (<= 8192). Zeroes the outputs first.
    pub fn render_block(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        let frames = out_l.len().min(out_r.len()).min(MAX_BLOCK);
        out_l[..frames].fill(0.0);
        out_r[..frames].fill(0.0);

        let fade = ((self.sample_rate as f32 * 0.003) as usize).max(1);
        let release_frames = ((self.sample_rate as f32 * 0.03) as usize).max(1);
        // Fader glide ≈15 ms: inaudible as a delay, long enough not to click.
        let glide = 1.0 - (-1.0 / (self.sample_rate.max(1) as f32 * 0.015)).exp();
        let Mixer {
            strips,
            utility,
            returns,
            clap,
            master_meter,
            scratch_l,
            scratch_r,
            tap_l,
            tap_r,
            vis_tap,
            track_monitor,
            sample_rate,
            fx_bypass,
            retired_clips,
            routing_order,
            routing_len,
            sc_key_l,
            sc_key_r,
            ..
        } = self;
        let fx_bypass = *fx_bypass;
        let tap_target = vis_tap.as_ref().map(|(t, _)| t.load(Ordering::Relaxed)).unwrap_or(VIS_TAP_NONE);
        let block_budget_ns = (frames as u64).saturating_mul(1_000_000_000) / u64::from((*sample_rate).max(1));

        for rb in returns.iter_mut() {
            rb.in_l[..frames].fill(0.0);
            rb.in_r[..frames].fill(0.0);
        }

        // Fallback if strips were populated directly (e.g. unit tests) without `SetStrips`.
        let order_count = if *routing_len == strips.len() {
            *routing_len
        } else {
            let n = strips.len().min(MAX_STRIPS);
            *routing_len = compute_strip_routing_order_into(&strips[..n], routing_order);
            *routing_len
        };

        for oi in 0..order_count {
            let strip_idx = routing_order[oi];
            if strip_idx >= strips.len() {
                continue;
            }
            // L5 · Copy pre-rendered sidechain key buffer (if any) before mutably borrowing `strips[strip_idx]`.
            let has_sidechain = if let Some(src_idx) = strips[strip_idx].sidechain_source {
                if src_idx < strips.len()
                    && src_idx != strip_idx
                    && strips[src_idx].sidechain_out_l.len() >= frames
                    && strips[src_idx].sidechain_out_r.len() >= frames
                {
                    sc_key_l[..frames].copy_from_slice(&strips[src_idx].sidechain_out_l[..frames]);
                    sc_key_r[..frames].copy_from_slice(&strips[src_idx].sidechain_out_r[..frames]);
                    true
                } else {
                    false
                }
            } else {
                false
            };

            let st = &mut strips[strip_idx];
            let diag_start = st.meter.diagnostics_enabled().then(std::time::Instant::now);
            let tapping_this = tap_target < MAX_STRIPS as u8 && usize::from(tap_target) == strip_idx;
            if st.muted
                && st.gain_l == 0.0
                && st.gain_r == 0.0
                && st.synth.is_none()
                && st.sfz.is_none()
                && st.clap_instrument.is_none()
                && st.sample_voices.is_empty()
                && st.clip_voices.is_empty()
                && track_monitor.is_none()
            {
                st.gain_primed = true;
                st.meter.store(0.0);
                st.meter.store_comp(-96.0, 0.0);
                if st.sidechain_out_l.len() >= frames {
                    st.sidechain_out_l[..frames].fill(0.0);
                    st.sidechain_out_r[..frames].fill(0.0);
                }
                if tapping_this {
                    tap_l[..frames].fill(0.0);
                    tap_r[..frames].fill(0.0);
                    if let Some((_, buf)) = vis_tap.as_ref() {
                        if let Ok(mut history) = buf.try_lock() {
                            history.push(&tap_l[..frames], Some(&tap_r[..frames]));
                        }
                    }
                }
                if let Some(t0) = diag_start {
                    st.meter.record_proc_ns(t0.elapsed().as_nanos() as u64, block_budget_ns);
                }
                continue;
            }
            let sl = &mut scratch_l[..frames];
            let sr = &mut scratch_r[..frames];
            sl.fill(0.0);
            sr.fill(0.0);

            if let Some(s) = st.synth.as_mut() {
                s.render(sl, sr);
            }
            if let Some(sfz) = st.sfz.as_mut() {
                sfz.render(sl, sr);
                st.meter.set_keys(if st.muted { [0; 2] } else { sfz.active_keys() });
            }

            // CLAP instrument: renders the strip's source into the scratch
            // (these strips have no rustysynth synth).
            if let Some(p) = st.clap_instrument.as_ref().and_then(|u| clap.get_mut(u)) {
                p.process(sl, sr);
            }

            // Sampler one-shots (advance even while muted, so unmute stays in sync).
            let mut sample_keys = [0u64; 2];
            st.sample_voices.retain_mut(|voice| {
                let Some(pad) = st.pads.get(&voice.pitch) else { return false };
                let take = match voice.layer {
                    None => &pad.fallback,
                    Some(layer) => &pad.layers[layer].takes[voice.take],
                };
                let (l, r) = (&take.left, &take.right);
                let len = l.len();
                if voice.position >= len { return false; }
                let gain = take.gain * voice.gain;
                let mut released = false;
                for i in 0..frames {
                    let k = voice.position + i;
                    if k >= len { break; }
                    let mut env = declick_env(k, len, fade, false);
                    if let Some(left) = voice.release.as_mut() {
                        if *left == 0 { released = true; break; }
                        env *= *left as f32 / release_frames as f32;
                        *left -= 1;
                    }
                    sl[i] += l[k] * gain * env;
                    sr[i] += r[k] * gain * env;
                }
                voice.position += frames;
                let playing = !released && voice.release != Some(0) && voice.position < len;
                if playing && voice.release.is_none() && voice.pitch < 128 {
                    sample_keys[usize::from(voice.pitch) / 64] |= 1 << (voice.pitch % 64);
                }
                playing
            });
            if st.synth.is_none() && st.sfz.is_none() && st.clap_instrument.is_none() && !st.pads.is_empty() {
                st.meter.set_keys(if st.muted { [0; 2] } else { sample_keys });
            }

            // Audio-clip voices (same advance-while-muted behavior). Move finished
            // sample `Arc`s into `retired_clips` so final deallocation happens on
            // the off-thread retirement worker even if `audio_clips` was swapped.
            let mut voice_idx = 0usize;
            while voice_idx < st.clip_voices.len() {
                let finished = {
                    let v = &mut st.clip_voices[voice_idx];
                    if v.out_pos >= v.out_len {
                        true
                    } else {
                        for i in 0..frames {
                            let k = v.out_pos + i;
                            if k >= v.out_len {
                                break;
                            }
                            let (sv_l, sv_r) = v.sample_at(k);
                            let fi = if v.fade_in > 0 && k < v.fade_in {
                                k as f32 / v.fade_in as f32
                            } else {
                                1.0
                            };
                            let fo = if v.fade_out > 0 && k + v.fade_out >= v.out_len {
                                v.out_len.saturating_sub(k) as f32 / v.fade_out as f32
                            } else {
                                1.0
                            };
                            let env = declick_env(k, v.out_len, fade, !st.is_frozen) * fi.min(fo);
                            sl[i] += sv_l * v.gain * env;
                            sr[i] += sv_r * v.gain * env;
                        }
                        v.out_pos += frames;
                        v.out_pos >= v.out_len
                    }
                };
                if finished {
                    let done_voice = st.clip_voices.swap_remove(voice_idx);
                    if retired_clips.len() < retired_clips.capacity() {
                        retired_clips.push((done_voice.left, done_voice.right));
                    }
                } else {
                    voice_idx += 1;
                }
            }

            if let Some((track_id, input)) = track_monitor.as_mut() {
                if st.audio_track.as_deref() == Some(track_id.as_str()) {
                    input.mix_into(sl, sr, *sample_rate);
                }
            }

            // Fader/pan/mute targets; LFO overrides replace the fader or pan.
            let fader = if st.muted { 0.0 } else {
                (st.mod_gain.unwrap_or(st.gain) * st.volume_automation).min(2.0)
            };
            let pan = st.mod_pan.unwrap_or(st.pan);
            let target_l = fader * (1.0 - pan.max(0.0));
            let target_r = fader * (1.0 + pan.min(0.0));
            if !st.gain_primed {
                st.gain_primed = true;
                st.gain_l = target_l;
                st.gain_r = target_r;
            }
            // Fully faded out: skip the chain (as a hard mute always did).
            if st.muted && st.gain_l == 0.0 && st.gain_r == 0.0 {
                st.meter.store(0.0);
                st.meter.store_comp(-96.0, 0.0);
                if st.sidechain_out_l.len() >= frames {
                    st.sidechain_out_l[..frames].fill(0.0);
                    st.sidechain_out_r[..frames].fill(0.0);
                }
                if tapping_this {
                    tap_l[..frames].fill(0.0);
                    tap_r[..frames].fill(0.0);
                    if let Some((_, buf)) = vis_tap.as_ref() {
                        if let Ok(mut history) = buf.try_lock() {
                            history.push(&tap_l[..frames], Some(&tap_r[..frames]));
                        }
                    }
                }
                if let Some(t0) = diag_start {
                    st.meter.record_proc_ns(t0.elapsed().as_nanos() as u64, block_budget_ns);
                }
                continue;
            }

            // Built-in inserts (per frame, pre-fader).
            // L3 · Frozen strips already contain the post-insert pre-fader render, so
            // inserts and CLAP FX are bypassed exactly once while fader/pan/sends stay live!
            if fx_bypass || st.is_frozen {
                st.meter.store_comp(-96.0, 0.0);
            } else {
                let mut block_in_db = -96.0f32;
                let mut block_gr_db = 0.0f32;
                for i in 0..frames {
                    let key = has_sidechain.then_some((sc_key_l[i], sc_key_r[i]));
                    let (l, r) = st.inserts.process_with_sidechain(sl[i], sr[i], key);
                    sl[i] = l;
                    sr[i] = r;
                    let (in_db, gr_db) = st.inserts.comp_telemetry();
                    block_in_db = block_in_db.max(in_db);
                    block_gr_db = block_gr_db.max(gr_db);
                }
                st.meter.store_comp(block_in_db, block_gr_db);

                // CLAP insert chain (per block, in slot order, in place).
                // Missing uids are skipped: effects pass through.
                for uid in &st.clap_fx {
                    if let Some(p) = clap.get_mut(uid) {
                        p.process(sl, sr);
                    }
                }
            }

            // Fader/pan → sends → meter → accumulate into master.
            let gliding = st.gain_l != target_l || st.gain_r != target_r;
            let record_sc = st.sidechain_out_l.len() >= frames && st.sidechain_out_r.len() >= frames;
            let mut peak = 0f32;
            for i in 0..frames {
                if gliding {
                    // Snap within -80 dB: closer than that, f32 steps near
                    // unity are too coarse for the glide to ever arrive.
                    st.gain_l += glide * (target_l - st.gain_l);
                    st.gain_r += glide * (target_r - st.gain_r);
                    if (st.gain_l - target_l).abs() < 1e-4 { st.gain_l = target_l; }
                    if (st.gain_r - target_r).abs() < 1e-4 { st.gain_r = target_r; }
                }
                let l = sl[i] * st.gain_l;
                let r = sr[i] * st.gain_r;
                if record_sc {
                    st.sidechain_out_l[i] = l;
                    st.sidechain_out_r[i] = r;
                }
                if tapping_this {
                    tap_l[i] = l;
                    tap_r[i] = r;
                }
                peak = peak.max(l.abs()).max(r.abs());
                // Post-fader sends into the shared return buses.
                if !fx_bypass && st.send_reverb > 0.0 {
                    returns[0].in_l[i] += l * st.send_reverb;
                    returns[0].in_r[i] += r * st.send_reverb;
                }
                if !fx_bypass && st.send_delay > 0.0 {
                    returns[1].in_l[i] += l * st.send_delay;
                    returns[1].in_r[i] += r * st.send_delay;
                }
                out_l[i] += l;
                out_r[i] += r;
            }
            st.meter.store(peak);
            if tapping_this {
                if let Some((_, buf)) = vis_tap.as_ref() {
                    if let Ok(mut history) = buf.try_lock() {
                        history.push(&tap_l[..frames], Some(&tap_r[..frames]));
                    }
                }
            }
            if let Some(t0) = diag_start {
                st.meter.record_proc_ns(t0.elapsed().as_nanos() as u64, block_budget_ns);
            }
        }

        // Return buses: FX → gain → meter → (unless muted/bypassed) sum into master.
        // Muted or bypassed buses keep processing so tails decay cleanly across toggles.
        for (ri, rb) in returns.iter_mut().enumerate() {
            let tapping_return = (ri == 0 && tap_target == VIS_TAP_REVERB) || (ri == 1 && tap_target == VIS_TAP_DELAY);
            let mut peak = 0f32;
            for i in 0..frames {
                let (l, r) = match &mut rb.fx {
                    ReturnFx::Reverb(f) => f.process(rb.in_l[i], rb.in_r[i]),
                    ReturnFx::Delay(d) => d.process(rb.in_l[i], rb.in_r[i]),
                };
                let l = l * rb.gain;
                let r = r * rb.gain;
                if tapping_return {
                    tap_l[i] = if fx_bypass { 0.0 } else { l };
                    tap_r[i] = if fx_bypass { 0.0 } else { r };
                }
                if !fx_bypass {
                    peak = peak.max(l.abs()).max(r.abs());
                    if !rb.muted {
                        out_l[i] += l;
                        out_r[i] += r;
                    }
                }
            }
            rb.meter.store(peak);
            if tapping_return {
                if let Some((_, buf)) = vis_tap.as_ref() {
                    if let Ok(mut history) = buf.try_lock() {
                        history.push(&tap_l[..frames], Some(&tap_r[..frames]));
                    }
                }
            }
        }

        // Utility synth (metronome/previews), dry to master.
        if let Some(s) = utility.as_mut() {
            let sl = &mut scratch_l[..frames];
            let sr = &mut scratch_r[..frames];
            sl.fill(0.0);
            sr.fill(0.0);
            s.render(sl, sr);
            for i in 0..frames {
                out_l[i] += sl[i];
                out_r[i] += sr[i];
            }
        }

        // Master limiter + meter.
        let mut peak = 0f32;
        for i in 0..frames {
            out_l[i] = master_limit(out_l[i]);
            out_r[i] = master_limit(out_r[i]);
            peak = peak.max(out_l[i].abs()).max(out_r[i].abs());
        }
        master_meter.store(peak);
    }
}

/// Build strips from specs (relay thread / exporter — never the RT thread).
/// Soundfonts are cached per path; a failed load falls back to the main font
/// so a bad reference never goes silent. Returns the strips and a parallel
/// vec of their meter handles for the UI.
pub fn build_strips(
    specs: &[StripSpec],
    main_sf2: &std::path::Path,
    sample_rate: u32,
) -> (Vec<Strip>, Vec<Arc<StripMeter>>) {
    let (strips, meters, _) = build_strips_report(specs, main_sf2, sample_rate);
    (strips, meters)
}

static SOUNDFONT_DECODE_COUNT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Number of SoundFont decodes performed by `load_cached_soundfont` in this process.
pub fn soundfont_decode_count() -> u64 {
    SOUNDFONT_DECODE_COUNT.load(Ordering::Relaxed)
}

type SfKey = (std::path::PathBuf, u64, Option<std::time::SystemTime>);
type SfInFlight = Arc<(
    std::sync::Mutex<Option<std::result::Result<Arc<rustysynth::SoundFont>, String>>>,
    std::sync::Condvar,
)>;

enum SfCacheEntry {
    Loading(SfInFlight),
    Ready {
        sf: Arc<rustysynth::SoundFont>,
        bytes: u64,
        last_used: u64,
    },
}

struct SfCacheState {
    entries: std::collections::HashMap<SfKey, SfCacheEntry>,
    clock: u64,
}

const MAX_SF_CACHE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SF_CACHE_ENTRIES: usize = 8;

fn sf_cache() -> &'static std::sync::Mutex<SfCacheState> {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<SfCacheState>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(SfCacheState {
            entries: std::collections::HashMap::new(),
            clock: 0,
        })
    })
}

fn evict_sf_cache_lru(state: &mut SfCacheState, max_bytes: u64, max_entries: usize) {
    loop {
        let mut ready_count = 0usize;
        let mut ready_bytes = 0u64;
        // Prefer evicting entries that have no external live references (`strong_count == 1`),
        // falling back to the oldest ready entry if still over budget.
        let mut oldest_unreferenced: Option<(u64, SfKey)> = None;
        let mut oldest_any: Option<(u64, SfKey)> = None;
        for (k, v) in &state.entries {
            if let SfCacheEntry::Ready { sf, bytes, last_used } = v {
                ready_count += 1;
                ready_bytes = ready_bytes.saturating_add(*bytes);
                if Arc::strong_count(sf) == 1
                    && oldest_unreferenced.as_ref().is_none_or(|(lu, _)| *last_used < *lu)
                {
                    oldest_unreferenced = Some((*last_used, k.clone()));
                }
                if oldest_any.as_ref().is_none_or(|(lu, _)| *last_used < *lu) {
                    oldest_any = Some((*last_used, k.clone()));
                }
            }
        }
        if ready_count <= 1 || (ready_count <= max_entries && ready_bytes <= max_bytes) {
            break;
        }
        let victim = oldest_unreferenced.or(oldest_any);
        let Some((_, key)) = victim else { break };
        state.entries.remove(&key);
    }
}

/// Process-wide single-flight SoundFont loader keyed by `(canonical_path, len, mtime)`.
/// Releases the cache lock during disk I/O and decoding, coalesces concurrent loads
/// for the same key, wakes all waiters on success/failure/panic, and allows retries.
pub fn load_cached_soundfont(path: &std::path::Path) -> anyhow::Result<Arc<rustysynth::SoundFont>> {
    load_cached_soundfont_with_budget(path, MAX_SF_CACHE_BYTES, MAX_SF_CACHE_ENTRIES, || {})
}

fn load_cached_soundfont_with_budget(
    path: &std::path::Path,
    max_bytes: u64,
    max_entries: usize,
    on_before_decode: impl FnOnce(),
) -> anyhow::Result<Arc<rustysynth::SoundFont>> {
    use anyhow::Context;

    let meta = std::fs::metadata(path)
        .with_context(|| format!("cannot open SF2 at {}", path.display()))?;
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let key: SfKey = (canon, meta.len(), meta.modified().ok());
    let file_bytes = meta.len();

    let inflight = {
        let mut state = sf_cache().lock().unwrap_or_else(|e| e.into_inner());
        state.clock = state.clock.wrapping_add(1);
        let now = state.clock;
        match state.entries.get_mut(&key) {
            Some(SfCacheEntry::Ready { sf, last_used, .. }) => {
                *last_used = now;
                return Ok(Arc::clone(sf));
            }
            Some(SfCacheEntry::Loading(existing)) => {
                let wait = Arc::clone(existing);
                drop(state);
                let (lock, cvar) = &*wait;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                while guard.is_none() {
                    guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
                return match guard.as_ref().unwrap() {
                    Ok(sf) => Ok(Arc::clone(sf)),
                    Err(msg) => Err(anyhow::anyhow!("{msg}")),
                };
            }
            None => {
                let slot: SfInFlight = Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new()));
                state.entries.insert(key.clone(), SfCacheEntry::Loading(Arc::clone(&slot)));
                slot
            }
        }
    };

    // Panic guard ensures waiters are always woken and stale `Loading` entries removed.
    struct InFlightGuard {
        key: SfKey,
        inflight: SfInFlight,
        finished: bool,
    }
    impl Drop for InFlightGuard {
        fn drop(&mut self) {
            if !self.finished {
                {
                    let mut state = sf_cache().lock().unwrap_or_else(|e| e.into_inner());
                    if matches!(state.entries.get(&self.key), Some(SfCacheEntry::Loading(_))) {
                        state.entries.remove(&self.key);
                    }
                }
                let (lock, cvar) = &*self.inflight;
                *lock.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(Err("soundfont decode aborted".into()));
                cvar.notify_all();
            }
        }
    }
    let mut guard = InFlightGuard {
        key: key.clone(),
        inflight: Arc::clone(&inflight),
        finished: false,
    };

    // Perform I/O and decoding completely outside the cache mutex.
    on_before_decode();
    let decoded = (|| -> anyhow::Result<Arc<rustysynth::SoundFont>> {
        let mut file = std::fs::File::open(path)
            .with_context(|| format!("cannot open SF2 at {}", path.display()))?;
        SOUNDFONT_DECODE_COUNT.fetch_add(1, Ordering::Relaxed);
        let sf = rustysynth::SoundFont::new(&mut file)
            .with_context(|| format!("cannot read SF2 at {}", path.display()))?;
        Ok(Arc::new(sf))
    })();

    let (lock, cvar) = &*inflight;
    match decoded {
        Ok(sf) => {
            {
                let mut state = sf_cache().lock().unwrap_or_else(|e| e.into_inner());
                state.clock = state.clock.wrapping_add(1);
                let now = state.clock;
                state.entries.insert(
                    key,
                    SfCacheEntry::Ready {
                        sf: Arc::clone(&sf),
                        bytes: file_bytes,
                        last_used: now,
                    },
                );
                evict_sf_cache_lru(&mut state, max_bytes, max_entries);
            }
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(Ok(Arc::clone(&sf)));
            guard.finished = true;
            cvar.notify_all();
            Ok(sf)
        }
        Err(err) => {
            {
                let mut state = sf_cache().lock().unwrap_or_else(|e| e.into_inner());
                if matches!(state.entries.get(&key), Some(SfCacheEntry::Loading(_))) {
                    state.entries.remove(&key);
                }
            }
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(Err(err.to_string()));
            guard.finished = true;
            cvar.notify_all();
            Err(err)
        }
    }
}

/// Bounded process-wide SoundFont cache keyed by `(path, len, mtime)`.
fn cached_soundfont(path: &str) -> Option<Arc<rustysynth::SoundFont>> {
    load_cached_soundfont(std::path::Path::new(path)).ok()
}

/// Build on a worker and report assets that could not be loaded.
pub fn build_strips_report(specs: &[StripSpec], main_sf2: &std::path::Path, sample_rate: u32)
    -> (Vec<Strip>, Vec<Arc<StripMeter>>, Vec<String>) {
    use rustysynth::{SoundFont, Synthesizer, SynthesizerSettings};
    let mut errors = Vec::new();
    let settings = SynthesizerSettings::new(sample_rate as i32);
    let mut fonts: std::collections::HashMap<String, Option<Arc<SoundFont>>> =
        std::collections::HashMap::new();
    let main_key = main_sf2.to_string_lossy().to_string();

    let load_font = |path: &str,
                         fonts: &mut std::collections::HashMap<String, Option<Arc<SoundFont>>>|
     -> Option<Arc<SoundFont>> {
        fonts
            .entry(path.to_string())
            .or_insert_with(|| cached_soundfont(path))
            .clone()
    };
    let mut main_font: Option<Option<Arc<SoundFont>>> = None;
    let mut sfz_instruments: std::collections::HashMap<String, Arc<super::sfz::SfzInstrument>> =
        std::collections::HashMap::new();
    let mut sfz_samples: std::collections::HashMap<std::path::PathBuf, Arc<super::sfz::SampleBuf>> =
        std::collections::HashMap::new();

    let mut strips = Vec::new();
    let mut meters = Vec::new();
    for spec in specs.iter().take(MAX_STRIPS) {
        let mut strip = Strip::with_clip_capacity(sample_rate, spec.clip_voice_capacity);
        strip.audio_track.clone_from(&spec.audio_track);
        match &spec.kind {
            StripKind::Melodic { font, bank, preset } | StripKind::Drum { font, bank, preset } => {
                let drum = matches!(spec.kind, StripKind::Drum { .. });
                let sf = font
                    .as_deref()
                    .and_then(|p| load_font(p, &mut fonts))
                    .or_else(|| main_font.get_or_insert_with(|| load_font(&main_key, &mut fonts)).clone());
                if let Some(path) = font {
                    if fonts.get(path).is_some_and(|f| f.is_none()) { errors.push(format!("soundfont could not be loaded: {path}")); }
                }
                if sf.is_none() { errors.push(format!("soundfont could not be loaded: {}", main_sf2.display())); }
                if let Some(sf) = sf {
                    if let Ok(mut synth) = Synthesizer::new(&sf, &settings) {
                        let ch = if drum { 9 } else { 0 };
                        synth.process_midi_message(ch, 0xB0, 0, (*bank >> 7) as i32);
                        synth.process_midi_message(ch, 0xB0, 32, (*bank & 0x7F) as i32);
                        synth.process_midi_message(ch, 0xC0, *preset as i32, 0);
                        strip.gm_channel = ch;
                        strip.synth = Some(synth);
                    }
                }
            }
            StripKind::Sampler { pads } => {
                for pad in pads {
                    match super::load_sample_stereo(std::path::Path::new(&pad.path), sample_rate) {
                        Ok((left, right)) => {
                            let mut loaded = SamplerPadAudio::new(Arc::new(left), Arc::new(right), pad.gain);
                            loaded.gate = pad.gate;
                            for variant in &pad.variants {
                                match super::load_sample_stereo(std::path::Path::new(&variant.path), sample_rate) {
                                    Ok((left, right)) => loaded.add_take(variant.min_velocity, variant.max_velocity,
                                        Arc::new(left), Arc::new(right), pad.gain * variant.gain),
                                    Err(e) => errors.push(format!("sampler variant {}: {e}", variant.path)),
                                }
                            }
                            strip.pads.insert(pad.pitch, loaded);
                        }
                        Err(e) => errors.push(format!("sampler pad {}: {e}", pad.path)),
                    }
                }
            }
            StripKind::Sfz { path } => {
                if let Some(inst) = sfz_instruments.get(path) {
                    let mut synth = super::sfz::SfzSynth::new(Arc::clone(inst), sample_rate);
                    synth.set_base_tuning_cents(spec.tuning_cents);
                    strip.sfz = Some(synth);
                } else {
                    match super::sfz::SfzInstrument::load_with_cache(
                        std::path::Path::new(path),
                        sample_rate,
                        &mut sfz_samples,
                    ) {
                        Ok(inst) => {
                            let arc = Arc::new(inst);
                            sfz_instruments.insert(path.clone(), Arc::clone(&arc));
                            let mut synth = super::sfz::SfzSynth::new(arc, sample_rate);
                            synth.set_base_tuning_cents(spec.tuning_cents);
                            strip.sfz = Some(synth);
                        }
                        Err(e) => errors.push(format!("sfz instrument could not be loaded: {path}: {e}")),
                    }
                }
            }
            // CLAP instruments need no build here — the processor is created
            // by the relay's instance diff and looked up by uid at render.
            StripKind::Audio | StripKind::Clap => {}
        }
        strip.clap_instrument = spec.clap_instrument.clone();
        strip.clap_fx = spec.clap_fx.clone();
        strip.gain = spec.gain.clamp(0.0, 2.0);
        strip.pan = spec.pan.clamp(-1.0, 1.0);
        strip.muted = spec.muted;
        // `reverb` = send to the shared reverb bus (CC91 no longer sent).
        strip.send_reverb = spec.effects.reverb.clamp(0.0, 1.0);
        strip.send_delay = spec.effects.send_delay.clamp(0.0, 1.0);
        strip.inserts.configure(&spec.effects);
        strip.pitch_bend_range_semitones = spec.pitch_bend_range_semitones.clamp(1, 24);
        strip.is_frozen = spec.is_frozen;
        strip.sidechain_source = spec.sidechain_source;
        if spec.is_sidechain_source {
            strip.sidechain_out_l = vec![0.0; MAX_BLOCK];
            strip.sidechain_out_r = vec![0.0; MAX_BLOCK];
        }
        if let Some(s) = strip.synth.as_mut() {
            let cc = |v: f32| (v.clamp(0.0, 1.0) * 127.0) as i32;
            let ch = strip.gm_channel;
            s.process_midi_message(ch, 0xB0, 93, cc(spec.effects.chorus));
            s.process_midi_message(ch, 0xB0, 74, cc(spec.effects.cutoff));
            s.process_midi_message(ch, 0xB0, 71, cc(spec.effects.resonance));
            s.process_midi_message(ch, 0xB0, 1,  cc(spec.effects.lfo_depth));
            if strip.pitch_bend_range_semitones != 2 {
                // GM RPN 0 (Pitch Bend Sensitivity): coarse semitones + 0 cents, then null RPN.
                s.process_midi_message(ch, 0xB0, 101, 0);
                s.process_midi_message(ch, 0xB0, 100, 0);
                s.process_midi_message(ch, 0xB0, 6, i32::from(strip.pitch_bend_range_semitones));
                s.process_midi_message(ch, 0xB0, 38, 0);
                s.process_midi_message(ch, 0xB0, 101, 127);
                s.process_midi_message(ch, 0xB0, 100, 127);
            }
            // Microtonal detune: a constant pitch bend held for the strip's life,
            // so every note on this voice sounds `tuning_cents` off 12-TET.
            strip.base_tuning_cents = spec.tuning_cents;
            if spec.tuning_cents != 0.0 {
                let bend = bend14_from_cents_with_range(spec.tuning_cents, strip.pitch_bend_range_semitones);
                s.process_midi_message(ch, 0xE0, bend & 0x7F, (bend >> 7) & 0x7F);
            }
        }
        meters.push(Arc::clone(&strip.meter));
        strips.push(strip);
    }
    // Tracks often share a file; name each problem once.
    let mut seen = std::collections::HashSet::new();
    errors.retain(|error| seen.insert(error.clone()));
    (strips, meters, errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cents_to_bend_maps_center_and_semitones() {
        // 14-bit pitch bend: 8192 is center (no detune). Default synth bend
        // range is ±2 semitones (±200 cents), so ±100 cents == ±half the range.
        assert_eq!(bend14_from_cents(0.0), 8192);
        assert_eq!(bend14_from_cents(100.0), 12288); // +1 semitone
        assert_eq!(bend14_from_cents(-100.0), 4096); // -1 semitone
        assert_eq!(bend14_from_cents(50.0), 10240); // +quarter tone (off 12-TET)
        // Beyond the bend range clamps into the valid 14-bit span.
        assert_eq!(bend14_from_cents(250.0), 16383);
        assert_eq!(bend14_from_cents(-250.0), 0);
        // Wide bend range (±12 semitones = ±1200 cents).
        assert_eq!(bend14_from_cents_with_range(0.0, 12), 8192);
        assert_eq!(bend14_from_cents_with_range(600.0, 12), 12288);
        assert_eq!(bend14_from_cents_with_range(-600.0, 12), 4096);
        assert_eq!(bend14_from_cents_with_range(1200.0, 12), 16383);
        assert_eq!(bend14_from_cents_with_range(-1200.0, 12), 0);
    }

    #[test]
    fn insert_chain_default_is_transparent() {
        let mut c = InsertChain::new(48_000);
        for i in 0..256 {
            let x = ((i as f32) * 0.013).sin() * 0.5;
            let (l, r) = c.process(x, -x);
            assert!((l - x).abs() < 1e-6 && (r + x).abs() < 1e-6, "frame {i}");
        }
    }

    #[test]
    fn insert_chain_drive_saturates_and_bounds() {
        let mut c = InsertChain::new(48_000);
        let fx = crate::project::EffectChain { drive: 1.0, ..Default::default() };
        c.configure(&fx);
        let (l, _) = c.process(0.8, 0.8);
        assert!(l.abs() <= 1.0 && (l - 0.8).abs() > 0.01, "drive must alter and bound, got {l}");
    }

    #[test]
    fn master_limit_transparent_then_bounded() {
        assert_eq!(master_limit(0.25), 0.25);
        assert_eq!(master_limit(-0.5), -0.5);
        assert!(master_limit(10.0) < 1.0 && master_limit(10.0) > 0.9);
        assert!(master_limit(-10.0) > -1.0);
        // continuity at the knee
        assert!((master_limit(0.5001) - 0.5001).abs() < 1e-3);
    }

    fn strip_with_pad(gain: f32, pan: f32) -> Strip {
        // 4-sample constant 0.5 mono pad at pitch 60.
        let buf = Arc::new(vec![0.5f32; 4]);
        let mut s = Strip::new(48_000);
        s.pads.insert(60u8, SamplerPadAudio::new(Arc::clone(&buf), buf, 1.0f32));
        s.gain = gain;
        s.pan = pan;
        s
    }

    fn mixer_with(strips: Vec<Strip>) -> Mixer {
        let mut m = Mixer::new(
            48_000,
            None,
            Arc::new(StripMeter::new()),
            [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())],
        );
        m.handle_event(AudioEvent::SetStrips { strips });
        m
    }

    #[test]
    fn strips_are_isolated_and_metered() {
        let mut m = mixer_with(vec![strip_with_pad(1.0, 0.0), strip_with_pad(1.0, 0.0)]);
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 60, gain: 1.0 });
        let (mut l, mut r) = (vec![0f32; 8], vec![0f32; 8]);
        m.render_block(&mut l, &mut r);
        assert!((l[0] - 0.5).abs() < 1e-6, "got {}", l[0]);
        assert!((m.strips[0].meter.read().0 - 0.5).abs() < 1e-6);
        assert_eq!(m.strips[1].meter.read().0, 0.0, "untouched strip stays silent");
    }

    #[test]
    fn gain_pan_mute_math() {
        // gain 0.5, pan hard right: L = 0.25*(1-1) = 0, R = 0.25*(1+0) = 0.25.
        let mut m = mixer_with(vec![strip_with_pad(0.5, 1.0)]);
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 60, gain: 1.0 });
        let (mut l, mut r) = (vec![0f32; 4], vec![0f32; 4]);
        m.render_block(&mut l, &mut r);
        assert!(l[0].abs() < 1e-6 && (r[0] - 0.25).abs() < 1e-6, "L {} R {}", l[0], r[0]);

        // Mute: silent output, but the voice advances (unmute stays in sync).
        let mut m = mixer_with(vec![strip_with_pad(1.0, 0.0)]);
        m.handle_event(AudioEvent::SetStripMute { strip: 0, muted: true });
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 60, gain: 1.0 });
        let (mut l, mut r) = (vec![0f32; 4], vec![0f32; 4]);
        m.render_block(&mut l, &mut r);
        assert!(l.iter().all(|s| s.abs() < 1e-9));
        m.handle_event(AudioEvent::SetStripMute { strip: 0, muted: false });
        m.render_block(&mut l, &mut r);
        assert!(l.iter().all(|s| s.abs() < 1e-9), "voice advanced while muted; nothing left");
    }

    #[test]
    fn audio_clip_voice_routes_through_strip() {
        let mut m = mixer_with(vec![strip_with_pad(1.0, 0.0)]);
        let buf = Arc::new(vec![0.25f32; 48_000]);
        m.handle_event(AudioEvent::SetAudioClips { clips: vec![(7, Arc::clone(&buf), buf)] });
        m.handle_event(AudioEvent::TriggerAudioClip {
            strip: 0, clip_id: 7, offset_sec: 0.0, len_sec: 0.5, gain: 2.0,
            params: Default::default(),
        });
        // Render past the ~3 ms de-click fade-in (48k → ~144 samples) and
        // check the steady-state mid-voice level: 0.25 * gain 2.0 = 0.5.
        let (mut l, mut r) = (vec![0f32; 512], vec![0f32; 512]);
        m.render_block(&mut l, &mut r);
        assert!((l[400] - 0.5).abs() < 1e-6, "0.25 * clip gain 2.0, got {}", l[400]);
        // The first sample is ramped in (de-click), not full scale.
        assert!(l[0].abs() < 0.5, "clip fades in, got {}", l[0]);
    }

    #[test]
    fn declick_fades_clip_edges_but_keeps_sample_attack() {
        // Sample one-shot: attack preserved (no fade-in) — sample 0 is full.
        let mut m = mixer_with(vec![strip_with_pad(1.0, 0.0)]);
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 60, gain: 1.0 });
        let (mut l, mut r) = (vec![0f32; 8], vec![0f32; 8]);
        m.render_block(&mut l, &mut r);
        assert!((l[0] - 0.5).abs() < 1e-6, "sample attack kept, got {}", l[0]);
        // StopAudioClips ramps a clip out instead of cutting hard.
        let buf = Arc::new(vec![0.5f32; 48_000]);
        m.handle_event(AudioEvent::SetAudioClips { clips: vec![(1, Arc::clone(&buf), buf)] });
        m.handle_event(AudioEvent::TriggerAudioClip { strip: 0, clip_id: 1, offset_sec: 0.0, len_sec: 1.0, gain: 1.0, params: Default::default() });
        let (mut l, mut r) = (vec![0f32; 512], vec![0f32; 512]);
        m.render_block(&mut l, &mut r);   // get past fade-in
        m.handle_event(AudioEvent::StopAudioClips);
        let (mut l2, mut r2) = (vec![0f32; 512], vec![0f32; 512]);
        m.render_block(&mut l2, &mut r2);
        assert!(l2[0].abs() > 1e-6, "stop ramps out (not an instant zero), got {}", l2[0]);
        assert!(l2[300].abs() < 1e-6, "ramp completes within the fade window");
    }

    #[test]
    fn master_sums_and_limits() {
        // Two hot strips (pad 0.5 * gain 2.0 each) sum to 2.0 → limited < 1.0.
        let mut m = mixer_with(vec![strip_with_pad(2.0, 0.0), strip_with_pad(2.0, 0.0)]);
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 60, gain: 1.0 });
        m.handle_event(AudioEvent::TriggerSample { strip: 1, pitch: 60, gain: 1.0 });
        let (mut l, mut r) = (vec![0f32; 4], vec![0f32; 4]);
        m.render_block(&mut l, &mut r);
        assert!(l[0] < 1.0 && l[0] > 0.9, "got {}", l[0]);
        assert!(m.master_meter.read().0 < 1.0);
    }

    #[test]
    fn unknown_strip_event_is_dropped() {
        let mut m = mixer_with(vec![strip_with_pad(1.0, 0.0)]);
        m.handle_event(AudioEvent::TriggerSample { strip: 9, pitch: 60, gain: 1.0 });
        m.handle_event(AudioEvent::SetStripGain { strip: 200, gain: 1.0 });
        let (mut l, mut r) = (vec![0f32; 4], vec![0f32; 4]);
        m.render_block(&mut l, &mut r); // and rendering still works
        assert!(l[0].abs() < 1e-9);
    }

    fn tail_energy(fv: &mut Freeverb, impulse: f32, skip: usize, take: usize) -> f32 {
        let mut e = 0f32;
        for i in 0..(skip + take) {
            let x = if i == 0 { impulse } else { 0.0 };
            let (l, r) = fv.process(x, x);
            if i >= skip {
                e += l.abs() + r.abs();
            }
        }
        e
    }

    #[test]
    fn freeverb_impulse_has_decaying_tail() {
        // Energy exists well after the impulse…
        let early = tail_energy(&mut Freeverb::new_set(48_000, 0.5, 0.5, 1.0), 1.0, 2_000, 24_000);
        assert!(early > 0.01, "no reverb tail, energy {early}");
        // …and a later window has less energy than an earlier one (decay).
        let mut fv2 = Freeverb::new_set(48_000, 0.5, 0.5, 1.0);
        let win1 = tail_energy(&mut fv2, 1.0, 4_800, 9_600);
        let mut fv3 = Freeverb::new_set(48_000, 0.5, 0.5, 1.0);
        let win2 = tail_energy(&mut fv3, 1.0, 48_000, 9_600);
        assert!(win2 < win1, "tail must decay: {win2} !< {win1}");
    }

    #[test]
    fn freeverb_bigger_room_longer_tail() {
        let mut small = Freeverb::new_set(48_000, 0.1, 0.5, 1.0);
        let mut big = Freeverb::new_set(48_000, 0.95, 0.5, 1.0);
        let e_small = tail_energy(&mut small, 1.0, 48_000, 24_000);
        let e_big = tail_energy(&mut big, 1.0, 48_000, 24_000);
        assert!(e_big > e_small * 2.0, "big {e_big} vs small {e_small}");
    }

    #[test]
    fn freeverb_bounded_for_sustained_input() {
        // Worst case (room 1.0 → comb fb 0.98): steady-state gain is
        // 8 combs × 0.015/(1−0.98) = 6.0 per channel. Bounded, never NaN.
        let mut fv = Freeverb::new_set(48_000, 1.0, 0.0, 1.0);
        let mut max = 0f32;
        for _ in 0..96_000 {
            let (l, r) = fv.process(0.5, 0.5);
            max = max.max(l.abs()).max(r.abs());
            assert!(l.is_finite() && r.is_finite());
        }
        assert!(max < 8.0, "runaway reverb, peak {max}");
    }

    fn mixer_with_returns(strips: Vec<Strip>) -> (Mixer, [Arc<StripMeter>; 2]) {
        let rm = [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())];
        let mut m = Mixer::new(
            48_000,
            None,
            Arc::new(StripMeter::new()),
            [Arc::clone(&rm[0]), Arc::clone(&rm[1])],
        );
        m.handle_event(AudioEvent::SetStrips { strips });
        (m, rm)
    }

    #[test]
    fn send_feeds_reverb_return_post_fader() {
        let mut s = strip_with_pad(1.0, 0.0);
        s.send_reverb = 1.0;
        let (mut m, rm) = mixer_with_returns(vec![s]);
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 60, gain: 1.0 });
        let (mut l, mut r) = (vec![0f32; 4096], vec![0f32; 4096]);
        m.render_block(&mut l, &mut r);
        m.render_block(&mut l, &mut r); // tail block: the 4-sample pad is long gone
        assert!(rm[0].read().0 > 0.0, "reverb return meter silent");
        assert!(l.iter().any(|s| s.abs() > 1e-6), "no wet tail on master");

        // Post-fader: gain 0 → nothing reaches the bus.
        let mut s = strip_with_pad(0.0, 0.0);
        s.send_reverb = 1.0;
        let (mut m, rm) = mixer_with_returns(vec![s]);
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 60, gain: 1.0 });
        let (mut l, mut r) = (vec![0f32; 4096], vec![0f32; 4096]);
        m.render_block(&mut l, &mut r);
        assert_eq!(rm[0].read().0, 0.0, "post-fader send must be silent at gain 0");
    }

    #[test]
    fn muted_return_meters_but_does_not_sum() {
        let mut s = strip_with_pad(1.0, 0.0);
        s.send_delay = 1.0;
        let (mut m, rm) = mixer_with_returns(vec![s]);
        let mut returns = crate::project::Returns::default();
        returns.delay.time_ms = 1; // echo lands inside the first block
        returns.delay.muted = true;
        m.handle_event(AudioEvent::SetReturns { returns: returns.clone() });
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 60, gain: 1.0 });
        let (mut l, mut r) = (vec![0f32; 4096], vec![0f32; 4096]);
        m.render_block(&mut l, &mut r);
        assert!(rm[1].read().0 > 0.0, "muted return still meters");
        // Master only contains the 4-sample dry pad; everything after is silent.
        assert!(l[64..].iter().all(|s| s.abs() < 1e-9), "muted return leaked to master");

        // Unmute via SetReturns → wet appears on master.
        returns.delay.muted = false;
        m.handle_event(AudioEvent::SetReturns { returns });
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 60, gain: 1.0 });
        m.render_block(&mut l, &mut r);
        assert!(l[64..].iter().any(|s| s.abs() > 1e-9), "unmuted return now sums");
    }

    #[test]
    fn set_strip_effects_updates_sends() {
        let (mut m, _rm) = mixer_with_returns(vec![strip_with_pad(1.0, 0.0)]);
        let fx = crate::project::EffectChain { reverb: 0.8, send_delay: 0.3, ..Default::default() };
        m.handle_event(AudioEvent::SetStripEffects { strip: 0, effects: fx });
        assert_eq!(m.strips[0].send_reverb, 0.8);
        assert_eq!(m.strips[0].send_delay, 0.3);
    }

    #[test]
    fn ping_pong_echoes_alternate_and_decay() {
        let sr = 48_000u32;
        let mut d = PingPongDelay::new(sr);
        d.set(100, 0.5); // 100 ms = 4800 samples
        let n = 4_800usize;
        let mut out_l = Vec::new();
        let mut out_r = Vec::new();
        for i in 0..(n * 3 + 8) {
            let x = if i == 0 { 1.0 } else { 0.0 };
            let (l, r) = d.process(x, x);
            out_l.push(l);
            out_r.push(r);
        }
        // First echo on L at n (R silent); second on R at 2n, quieter via fb.
        assert!(out_l[n].abs() > 0.4, "L echo at n, got {}", out_l[n]);
        assert!(out_r[n].abs() < 1e-6, "R silent at n, got {}", out_r[n]);
        assert!(out_r[2 * n].abs() > 0.1, "R echo at 2n, got {}", out_r[2 * n]);
        assert!(out_r[2 * n].abs() < out_l[n].abs(), "echoes decay");
    }

    #[test]
    fn spatial_echo_defaults_keep_legacy_samples() {
        let mut legacy=PingPongDelay::new(8000);
        let mut modern=PingPongDelay::new(8000);
        legacy.set(123,0.47);
        let config=crate::project::DelayReturn { time_ms:123, feedback:0.47, ..Default::default() };
        modern.configure(&config,91.);
        for i in 0..10000 {
            let x=if i%911==0 {0.7} else {0.};
            assert_eq!(legacy.process(x,x*0.3),modern.process(x,x*0.3));
        }
    }

    #[test]
    fn stereo_echo_width_tone_and_tempo_are_audible() {
        use crate::project::{DelayReturn,EchoMode,EchoDivision};
        let mut d=PingPongDelay::new(8000);
        let mut config=DelayReturn { time_ms:10,mode:EchoMode::Stereo,feedback:0.,..Default::default() };
        d.configure(&config,120.);
        let mut out=(0.,0.);
        for i in 0..=80 {out=d.process(if i==0 {1.} else {0.},if i==0 {0.25} else {0.});}
        assert_eq!(out,(1.,0.25),"stereo mode preserves independent channels");
        let mut mono=PingPongDelay::new(8000); config.width=0.; mono.configure(&config,120.);
        for i in 0..=80 {out=mono.process(if i==0 {1.} else {0.},0.);assert_eq!(out.0,out.1);}
        let mut plain=PingPongDelay::new(8000); config.width=1.; plain.configure(&config,120.);
        let mut dark=PingPongDelay::new(8000); config.high_cut_hz=500.; dark.configure(&config,120.);
        let (mut bright_energy,mut dark_energy)=(0.,0.);
        for i in 0..2000 {let x=if i%2==0 {1.} else {-1.};let a=plain.process(x,0.);let b=dark.process(x,0.);if i>200 {bright_energy+=a.0*a.0;dark_energy+=b.0*b.0;}}
        assert!(dark_energy<bright_energy*0.1,"tone filtering must change audio");
        let (mut m,_)=mixer_with_returns(Vec::new());
        let mut returns=crate::project::Returns::default(); returns.delay.sync=Some(EchoDivision::Quarter);
        m.handle_event(AudioEvent::SetReturns {returns});
        m.handle_event(AudioEvent::SetTempo {bpm:60.});
        let ReturnFx::Delay(d)=&m.returns[1].fx else {panic!("echo")};
        assert_eq!(d.delay_samples,m.sample_rate as usize);
    }

    #[test]
    fn reverb_predelay_shifts_the_impulse_and_keeps_storage() {
        let mut dry=Freeverb::new(8000); let mut spaced=Freeverb::new(8000);
        spaced.predelay.set(25);
        let mut expected=Vec::new(); let mut actual=Vec::new();
        for i in 0..3000 {let x=if i==0 {1.} else {0.};expected.push(dry.process(x,0.));actual.push(spaced.process(x,0.));}
        assert!(actual[..200].iter().all(|&(l,r)|l==0.&&r==0.));
        assert_eq!(&actual[200..],&expected[..2800]);
        let mut echo=PingPongDelay::new(8000);
        let address=echo.buf_l.as_ptr();let size=echo.buf_l.len();
        let config=crate::project::DelayReturn { time_ms:7,modulation_ms:20.,modulation_hz:8.,feedback:0.95,low_cut_hz:200.,high_cut_hz:3000.,..Default::default() };
        echo.configure(&config,20.);
        for i in 0..20000 {
            if i%500==0 {echo.set(1+(i%12000) as u32,0.95);}
            let (l,r)=echo.process(if i%97==0 {0.25} else {0.},0.);
            assert!(l.is_finite()&&r.is_finite());
        }
        assert_eq!(echo.buf_l.as_ptr(),address);assert_eq!(echo.buf_l.len(),size);
    }

    fn testplug(name: &str) -> Option<String> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/debug")
            .join(name);
        if p.exists() {
            Some(p.to_string_lossy().to_string())
        } else {
            assert!(std::env::var_os("DAW_REQUIRE_TEST_ASSETS").is_none(), "required audio test assets missing"); eprintln!("skip: {name} not built (cargo build --workspace)");
            None
        }
    }

    #[test]
    fn clap_fx_processes_strip_audio() {
        let Some(path) = testplug("libdaw_clap_testplug_gain.so") else { return };
        let mut inst =
            crate::audio::clap::ClapInstance::load(&path, "test.gain", 48_000, 8192).unwrap();
        let gid = inst.handle.param_infos[0].id;
        let mut s = strip_with_pad(1.0, 0.0);
        s.clap_fx = vec!["c1".into()];
        let mut m = mixer_with(vec![s]);
        m.handle_event(AudioEvent::AddClapInstance {
            uid: "c1".into(),
            processor: inst.processor.take().unwrap(),
        });
        m.handle_event(AudioEvent::SetClapParam { uid: "c1".into(), param_id: gid, value: 2.0 });
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 60, gain: 1.0 });
        let (mut l, mut r) = (vec![0f32; 8], vec![0f32; 8]);
        m.render_block(&mut l, &mut r);
        // 0.5 pad × clap gain 2.0 = 1.0 → shaped by the master limiter.
        let expect = master_limit(1.0);
        assert!((l[0] - expect).abs() < 1e-6, "pad 0.5 doubled by clap gain → limited {expect}, got {}", l[0]);
        if let Some(p) = m.remove_clap("c1") {
            inst.handle.deactivate(p);
        }
    }

    #[test]
    fn live_input_uses_the_audio_tracks_clap_insert_and_stops_when_disabled() {
        use crate::audio::{input::InputChannels, track_monitor::{self, MonitorSwitch}};
        let Some(path) = testplug("libdaw_clap_testplug_gain.so") else { return };
        let mut plugin = super::super::clap::ClapInstance::load(&path, "test.gain", 48_000, 8192).unwrap();
        let param_id = plugin.handle.param_infos[0].id;
        let mut vocals = Strip::new(48_000);
        vocals.audio_track = Some("vocals".into());
        vocals.clap_fx.push("c1".into());
        let mut mixer = mixer_with(vec![Strip::new(48_000), vocals]);
        mixer.handle_event(AudioEvent::AddClapInstance { uid: "c1".into(), processor: plugin.processor.take().unwrap() });
        mixer.handle_event(AudioEvent::SetClapParam { uid: "c1".into(), param_id, value: 2.0 });

        let switch = Arc::new(MonitorSwitch::default());
        let (mut writer, input) = track_monitor::channel(48_000, switch.clone());
        mixer.handle_event(AudioEvent::SetTrackMonitor { track_id: "vocals".into(), input: Box::new(input) });
        switch.set_enabled(true);
        let source = [0.25, 0.125].repeat(8);
        for _ in 0..3 { writer.write(&source, 2, InputChannels::Stereo(0, 1)); }
        let (mut left, mut right) = ([0.; 8], [0.; 8]);
        mixer.render_block(&mut left, &mut right);
        assert!((left[0] - master_limit(0.5)).abs() < 1e-6);
        assert!((right[0] - master_limit(0.25)).abs() < 1e-6);
        assert!(mixer.strips[0].meter.read().0 == 0.0);

        mixer.strips.swap(0, 1);
        mixer.render_block(&mut left, &mut right);
        assert!((left[0] - master_limit(0.5)).abs() < 1e-6);
        switch.set_enabled(false);
        mixer.render_block(&mut left, &mut right);
        assert_eq!(left, [0.0; 8]);
        assert_eq!(right, [0.0; 8]);
        plugin.handle.deactivate(mixer.remove_clap("c1").unwrap());
    }

    #[test]
    fn clap_instrument_strip_follows_notes() {
        let Some(path) = testplug("libdaw_clap_testplug_tone.so") else { return };
        let mut inst =
            crate::audio::clap::ClapInstance::load(&path, "test.tone", 48_000, 8192).unwrap();
        let mut s = Strip::new(48_000);
        s.clap_instrument = Some("c9".into());
        let mut m = mixer_with(vec![s]);
        m.handle_event(AudioEvent::AddClapInstance {
            uid: "c9".into(),
            processor: inst.processor.take().unwrap(),
        });
        m.handle_event(AudioEvent::NoteOn { strip: 0, pitch: 60, velocity: 100 });
        let (mut l, mut r) = (vec![0f32; 8], vec![0f32; 8]);
        m.render_block(&mut l, &mut r);
        assert!((l[0] - 0.25).abs() < 1e-6, "tone instrument sounds, got {}", l[0]);
        assert_eq!(m.strips[0].meter.pressed_keys(), [1 << 60, 0]);
        m.handle_event(AudioEvent::NoteOff { strip: 0, pitch: 60 });
        m.render_block(&mut l, &mut r);
        assert!(l[0].abs() < 1e-9, "silent after note off, got {}", l[0]);
        assert_eq!(m.strips[0].meter.pressed_keys(), [0; 2]);
        m.handle_event(AudioEvent::NoteOn { strip: 0, pitch: 72, velocity: 100 });
        assert_eq!(m.strips[0].meter.pressed_keys(), [0, 1 << 8]);
        m.handle_event(AudioEvent::Panic);
        assert_eq!(m.strips[0].meter.pressed_keys(), [0; 2]);
        if let Some(p) = m.remove_clap("c9") {
            inst.handle.deactivate(p);
        }
    }

    #[test]
    fn missing_clap_uid_passes_audio_through() {
        let mut s = strip_with_pad(1.0, 0.0);
        s.clap_fx = vec!["ghost".into()];
        let mut m = mixer_with(vec![s]);
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 60, gain: 1.0 });
        let (mut l, mut r) = (vec![0f32; 8], vec![0f32; 8]);
        m.render_block(&mut l, &mut r);
        assert!((l[0] - 0.5).abs() < 1e-6, "missing plugin passes through, got {}", l[0]);
    }

    #[test]
    fn fx_bypass_mutes_inserts_clap_fx_and_returns_while_passing_dry_audio() {
        let mut s = Strip::new(48_000);
        let buf = Arc::new(vec![0.4f32; 4096]);
        s.pads.insert(60, SamplerPadAudio::new(Arc::clone(&buf), buf, 1.0));
        // Heavy drive + reverb send so active FX audibly alters level and adds a tail.
        let fx = crate::project::EffectChain {
            drive: 1.0,
            reverb: 1.0,
            ..Default::default()
        };
        s.inserts.configure(&fx);
        s.send_reverb = 1.0;

        let clap_plug = testplug("libdaw_clap_testplug_gain.so").map(|path| {
            let mut inst = crate::audio::clap::ClapInstance::load(&path, "test.gain", 48_000, 8192).unwrap();
            let gid = inst.handle.param_infos[0].id;
            inst.processor.as_mut().unwrap().queue_param(gid, 0.25);
            s.clap_fx = vec!["fx1".into()];
            inst
        });

        let (mut m, _) = mixer_with_returns(vec![s]);
        let mut handle = clap_plug.map(|mut inst| {
            let proc_ = inst.processor.take().unwrap();
            m.handle_event(AudioEvent::AddClapInstance { uid: "fx1".into(), processor: proc_ });
            inst.handle
        });

        m.handle_event(AudioEvent::SetFxBypass { bypassed: true });
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 60, gain: 1.0 });
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        m.render_block(&mut l, &mut r);
        // Dry sample at frame 128 should pass untouched (~0.4), without drive or 0.25 CLAP gain.
        assert!((l[128] - 0.4).abs() < 1e-4, "dry signal under bypass got {}", l[128]);

        // Unbypass: drive + CLAP gain (0.25) changes level, and return tail builds up.
        m.handle_event(AudioEvent::SetFxBypass { bypassed: false });
        m.render_block(&mut l, &mut r);
        assert!(l[128] < 0.35, "FX should process when unbypassed, got {}", l[128]);

        // Drain past the 4096-sample clip so only the reverb return tail remains, then toggle bypass.
        let (mut tail_l, mut tail_r) = (vec![0.0f32; 4096], vec![0.0f32; 4096]);
        m.render_block(&mut tail_l, &mut tail_r);
        m.render_block(&mut l, &mut r);
        let active_tail: f32 = l.iter().map(|v| v.abs()).sum();
        assert!(active_tail > 0.01, "expected return tail when FX enabled");

        m.handle_event(AudioEvent::SetFxBypass { bypassed: true });
        m.render_block(&mut l, &mut r);
        let bypassed_tail: f32 = l.iter().map(|v| v.abs()).sum();
        assert!(bypassed_tail < 1e-6, "return tail should be silenced under bypass, got {bypassed_tail}");

        if let Some(mut h) = handle.take() {
            h.deactivate(m.remove_clap("fx1").unwrap());
        }
    }

    #[test]
    fn strip_meter_round_trip_and_clip_latch() {
        let m = StripMeter::new();
        m.store(0.42);
        let (p, c) = m.read();
        assert!((p - 0.42).abs() < 1e-6 && !c);
        m.store(1.0);
        assert!(m.read().1);
        m.reset_clip();
        assert!(!m.read().1);
    }
}

#[cfg(test)]
mod sampler_expression_tests {
    use super::*;
    fn buffer(v: f32) -> Arc<Vec<f32>> { Arc::new(vec![v; 512]) }
    fn strip() -> Strip {
        let mut s = Strip::new(44100);
        let mut pad = SamplerPadAudio::new(buffer(0.05), buffer(0.05), 1.);
        pad.add_take(1, 63, buffer(0.1), buffer(0.1), 1.);
        pad.add_take(1, 63, buffer(0.2), buffer(0.2), 1.);
        pad.add_take(80, 127, buffer(0.4), buffer(0.4), 1.);
        s.pads.insert(36, pad);
        s
    }
    fn mixer(s: Strip) -> Mixer {
        let mut m = Mixer::new(44100, None, Default::default(), Default::default());
        m.strips.push(s); m
    }
    #[test]
    fn velocity_layers_rotate_across_different_velocities_and_use_fallback() {
        let mut m = mixer(strip());
        for (velocity, expected) in [(40, 0.1), (48, 0.2), (100, 0.4), (40, 0.1), (70, 0.05)] {
            m.strips[0].sample_voices.clear();
            m.handle_event(AudioEvent::NoteOn { strip: 0, pitch: 36, velocity });
            let mut l = [0.;1]; let mut r = [0.;1]; m.render_block(&mut l, &mut r);
            assert!((l[0] - expected * velocity as f32 / 127.).abs() < 1e-6, "velocity {velocity}: {}", l[0]);
        }
    }
    #[test]
    fn overlapping_takes_keep_their_sound_and_panic_resets_rotation() {
        let mut m = mixer(strip());
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 36, gain: 40./127. });
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 36, gain: 40./127. });
        let mut l=[0.;1];let mut r=[0.;1];m.render_block(&mut l,&mut r);
        assert!((l[0] - 0.3*40./127.).abs()<1e-6);
        m.handle_event(AudioEvent::Panic);
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 36, gain: 0. });
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 36, gain: 40./127. });
        m.render_block(&mut l,&mut r);
        assert!((l[0] - 0.1*40./127.).abs()<1e-6);
    }
    /// A strip playing a long constant sample: any output change is the fader.
    fn held(value: f32, gate: bool) -> Mixer {
        let buf = Arc::new(vec![value; 44100]);
        let mut s = Strip::new(44100);
        let mut pad = SamplerPadAudio::new(buf.clone(), buf, 1.);
        pad.gate = gate;
        s.pads.insert(36, pad);
        let mut m = mixer(s);
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 36, gain: 1. });
        m
    }
    fn max_step(block: &[f32], previous: f32) -> f32 {
        let mut last = previous;
        block.iter().fold(0f32, |worst, &x| { let d = (x - last).abs(); last = x; worst.max(d) })
    }
    #[test]
    fn fader_mute_and_pan_changes_glide_instead_of_stepping() {
        let mut m = held(0.5, false);
        let (mut l, mut r) = (vec![0.; 8192], vec![0.; 8192]);
        m.render_block(&mut l, &mut r);
        assert!(l.iter().all(|x| (x - 0.5).abs() < 1e-6), "a new strip starts at its fader, with no fade-in");
        // A fader drop used to jump 0.5 -> 0.1 in one sample (a click).
        m.handle_event(AudioEvent::SetStripGain { strip: 0, gain: 0.2 });
        m.render_block(&mut l, &mut r);
        assert!(max_step(&l, 0.5) < 0.01, "fader step {}", max_step(&l, 0.5));
        assert!((l[8191] - 0.1).abs() < 1e-6, "settles on the exact fader value: {}", l[8191]);
        // Mute fades out, then the strip is silent and skipped.
        m.handle_event(AudioEvent::SetStripMute { strip: 0, muted: true });
        m.render_block(&mut l, &mut r);
        assert!(max_step(&l, 0.1) < 0.01 && l[0] > 0.05);
        assert_eq!(l[8191], 0.0);
        // Unmute fades back in to the fader.
        m.handle_event(AudioEvent::SetStripMute { strip: 0, muted: false });
        m.render_block(&mut l, &mut r);
        assert!(max_step(&l, 0.0) < 0.01 && (l[8191] - 0.1).abs() < 1e-6);
        // Pan right glides the left channel down.
        m.handle_event(AudioEvent::SetStripPan { strip: 0, pan: 1.0 });
        m.render_block(&mut l, &mut r);
        assert!(max_step(&l, 0.1) < 0.01 && l[8191] == 0.0 && (r[8191] - 0.1).abs() < 1e-6);
    }
    #[test]
    fn lfo_modulation_reaches_synthless_strips_and_clears() {
        let mut m = held(0.5, false);
        let (mut l, mut r) = (vec![0.; 8192], vec![0.; 8192]);
        // Volume and pan replace the fader/pan on a sampler strip.
        m.handle_event(AudioEvent::Modulate { strip: 0, cc: 7, value: Some(0.5) });
        m.render_block(&mut l, &mut r);
        assert!((l[8191] - 0.25).abs() < 1e-6, "volume LFO value is the fader: {}", l[8191]);
        m.handle_event(AudioEvent::Modulate { strip: 0, cc: 10, value: Some(0.0) });
        m.render_block(&mut l, &mut r);
        assert!((l[8191] - 0.25).abs() < 1e-6 && r[8191] == 0.0, "pan LFO hard left");
        for cc in [7, 10] { m.handle_event(AudioEvent::Modulate { strip: 0, cc, value: None }); }
        m.render_block(&mut l, &mut r);
        assert!((l[8191] - 0.5).abs() < 1e-6 && (r[8191] - 0.5).abs() < 1e-6, "cleared LFO returns to the fader: {} {}", l[8191], r[8191]);
    }
    #[test]
    fn cutoff_lfo_sweeps_the_insert_filter_and_returns_to_the_configured_cutoff() {
        // Alternating +-1 is the highest frequency: a closed filter removes it.
        let buf = Arc::new((0..44100).map(|i| if i % 2 == 0 { 0.4 } else { -0.4 }).collect::<Vec<f32>>());
        let mut s = Strip::new(44100);
        s.pads.insert(36, SamplerPadAudio::new(buf.clone(), buf, 1.));
        let mut m = mixer(s);
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 36, gain: 1. });
        let (mut l, mut r) = (vec![0.; 8192], vec![0.; 8192]);
        let level = |block: &[f32]| block[block.len() - 256..].iter().fold(0f32, |a, x| a.max(x.abs()));
        m.render_block(&mut l, &mut r);
        assert!(level(&l) > 0.399, "open filter passes the signal");
        m.handle_event(AudioEvent::Modulate { strip: 0, cc: 74, value: Some(0.2) });
        m.render_block(&mut l, &mut r);
        assert!(level(&l) < 0.03, "closed filter: {}", level(&l));
        assert!(l[0].abs() > 0.2, "the sweep glides rather than snapping shut: {}", l[0]);
        m.handle_event(AudioEvent::Modulate { strip: 0, cc: 74, value: None });
        m.render_block(&mut l, &mut r);
        assert!(level(&l) > 0.39, "cleared LFO reopens to the track's cutoff: {}", level(&l));
    }
    #[test]
    fn gated_pad_releases_on_note_off_and_one_shots_ignore_it() {
        let (mut l, mut r) = (vec![0.; 8192], vec![0.; 8192]);
        let mut one_shot = held(0.2, false);
        one_shot.handle_event(AudioEvent::NoteOff { strip: 0, pitch: 36 });
        one_shot.render_block(&mut l, &mut r);
        assert!((l[8191] - 0.2).abs() < 1e-6, "a one-shot plays through note-off");

        let mut gated = held(0.2, true);
        // Two overlapping hits; one note-off releases only the older one.
        gated.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 36, gain: 1. });
        gated.render_block(&mut l[..64], &mut r[..64]);
        assert!((l[63] - 0.4).abs() < 1e-6);
        gated.handle_event(AudioEvent::NoteOff { strip: 0, pitch: 36 });
        gated.render_block(&mut l, &mut r);
        assert!(max_step(&l, 0.4) < 0.01, "release fades, no click");
        assert!((l[8191] - 0.2).abs() < 1e-6, "the newer hit keeps sounding: {}", l[8191]);
        assert_eq!(gated.strips[0].sample_voices.len(), 1, "the released voice is freed");
        gated.handle_event(AudioEvent::NoteOff { strip: 0, pitch: 36 });
        gated.render_block(&mut l, &mut r);
        assert_eq!(l[8191], 0.0);
        assert!(gated.strips[0].sample_voices.is_empty());
    }
    #[test]
    fn dense_sampler_input_keeps_voice_storage_bounded() {
        let mut s=strip();let capacity=s.sample_voices.capacity();
        let before=SAMPLER_VOICE_STEALS.load(std::sync::atomic::Ordering::Relaxed);
        for _ in 0..MAX_SAMPLE_VOICES+10 { s.trigger_sample(36, 0.5); }
        assert_eq!(s.sample_voices.len(),MAX_SAMPLE_VOICES);
        assert_eq!(s.sample_voices.capacity(),capacity);
        assert!(SAMPLER_VOICE_STEALS.load(std::sync::atomic::Ordering::Relaxed)>=before+10);
    }

    #[test]
    fn stereo_soft_knee_compressor_bypasses_and_preserves_stereo_image() {
        let mut byp = Compressor::bypass();
        assert_eq!(byp.process_stereo(0.8, -0.4), (0.8, -0.4));

        let mut comp = Compressor::new(-20.0, 4.0, 2.0, 100.0, 44_100.0);
        let mut last = (0.0f32, 0.0f32);
        for _ in 0..4000 {
            last = comp.process_stereo(0.8, 0.4);
        }
        assert!(last.0 < 0.45 && last.0 > 0.15, "compressed L should be attenuated, got {}", last.0);
        assert!((last.0 / last.1 - 2.0).abs() < 1e-4, "stereo L/R ratio must stay 2:1, got {} / {}", last.0, last.1);
    }

    #[test]
    fn dsp_curve_helpers_match_audio_processing() {
        let mut fx = crate::project::EffectChain::default();
        assert!(eq_filter_magnitude_db(&fx, 1000.0, 48_000.0).abs() < 1e-4);

        fx.eq_mid_freq = 2500.0;
        fx.eq_mid_gain = -4.0;
        let mid_db = eq_filter_magnitude_db(&fx, 2500.0, 48_000.0);
        assert!((mid_db + 4.0).abs() < 0.2, "mid cut magnitude {mid_db}");

        fx.cutoff = 0.5;
        assert!(eq_filter_magnitude_db(&fx, 12_000.0, 48_000.0) < -8.0);

        // Soft-knee compressor continuity at thr - 3, thr, and far above thr.
        assert!((compressor_output_db(-30.0, -20.0, 4.0) - (-30.0)).abs() < 1e-4);
        assert!((compressor_output_db(-23.0, -20.0, 4.0) - (-23.0)).abs() < 1e-4);
        let at_thr = compressor_output_db(-20.0, -20.0, 4.0);
        assert!(at_thr < -20.0 && at_thr > -23.0, "soft knee at threshold: {at_thr}");
        assert!((compressor_output_db(0.0, -20.0, 4.0) - (-15.0)).abs() < 1e-4);
        assert_eq!(compressor_output_db(-5.0, -20.0, 1.0), -5.0);

        assert_eq!(drive_transfer(0.5, 0.0), 0.5);
        assert!((drive_transfer(0.5, 1.0) - (5.0f32).tanh()).abs() < 1e-5);
    }

    #[test]
    fn strip_meter_reports_compressor_gr_and_vis_tap_captures_target_strip() {
        let tap_target = Arc::new(AtomicU8::new(1));
        let tap_buf = Arc::new(Mutex::new(crate::dsp::output::OutputHistory::default()));
        let mut m = Mixer::new(44100, None, Default::default(), Default::default());
        m.set_vis_tap(Arc::clone(&tap_target), Arc::clone(&tap_buf));

        let buf0 = Arc::new(vec![0.15; 4410]);
        let mut s0 = Strip::new(44100);
        s0.pads.insert(36, SamplerPadAudio::new(buf0.clone(), buf0, 1.0));
        let meter0 = Arc::clone(&s0.meter);

        let buf1 = Arc::new(vec![0.5; 4410]);
        let mut s1 = Strip::new(44100);
        s1.pads.insert(38, SamplerPadAudio::new(buf1.clone(), buf1, 1.0));
        let fx1 = crate::project::EffectChain {
            comp_threshold: -20.0,
            comp_ratio: 4.0,
            comp_attack_ms: 0.5,
            ..Default::default()
        };
        s1.inserts.configure(&fx1);
        let meter1 = Arc::clone(&s1.meter);

        m.strips.push(s0);
        m.strips.push(s1);
        m.handle_event(AudioEvent::TriggerSample { strip: 0, pitch: 36, gain: 1.0 });
        m.handle_event(AudioEvent::TriggerSample { strip: 1, pitch: 38, gain: 1.0 });

        let (mut l, mut r) = (vec![0.0; 256], vec![0.0; 256]);
        m.render_block(&mut l, &mut r);

        let (in0, gr0) = meter0.read_comp();
        let (in1, gr1) = meter1.read_comp();
        assert!(in0 > -20.0 && gr0 == 0.0, "uncompressed strip0: in={in0} gr={gr0}");
        assert!(in1 > -10.0 && gr1 > 5.0, "compressed strip1: in={in1} gr={gr1}");

        // Tap target 1 captures strip 1 (~0.18..0.5), NOT strip 0 + strip 1 sum.
        let tapped: Vec<_> = tap_buf.lock().unwrap().recent(256).collect();
        assert_eq!(tapped.len(), 256);
        assert!(tapped[255][0] < 0.35 && l[255] > tapped[255][0] + 0.10, "master={}, tapped={}", l[255], tapped[255][0]);
    }

    #[test]
    fn single_flight_soundfont_coalesces_concurrent_loads_and_allows_retry_and_replacement() {
        let dir = std::env::temp_dir().join(format!("daw-e2-sf2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Missing file fails cleanly without poisoning cache; corrupt file wakes all concurrent waiters.
        let missing = dir.join("missing.sf2");
        assert!(load_cached_soundfont(&missing).is_err());

        let bad = dir.join("bad.sf2");
        std::fs::write(&bad, b"not a valid sf2").unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let mut bad_handles = Vec::new();
        for _ in 0..3 {
            let p = bad.clone();
            let b = Arc::clone(&barrier);
            bad_handles.push(std::thread::spawn(move || {
                b.wait();
                load_cached_soundfont(&p)
            }));
        }
        for h in bad_handles {
            assert!(h.join().unwrap().is_err(), "all waiters must wake with failure");
        }
        // Cache must not retain a failed Loading entry; retry still runs cleanly.
        assert!(load_cached_soundfont(&bad).is_err());

        // 2. If local GeneralUser.sf2 is present, verify 3 simultaneous loads via Barrier
        //    decode ONCE, share Arc::ptr_eq, have private Synthesizer state, and replacement re-decodes.
        let repo_sf2 = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/GeneralUser.sf2");
        if repo_sf2.exists() {
            // Hardlink or symlink into temp dir (distinct canonical path if copied; use symlink? canonicalize follows symlinks,
            // so clear cache entry for this path and test directly on a fresh cold key!).
            let sf2_copy = dir.join("test.sf2");
            // Use hardlink or copy; copy only if hardlink fails so we have an isolated temp file we can replace.
            if std::fs::hard_link(&repo_sf2, &sf2_copy).is_err() {
                std::fs::copy(&repo_sf2, &sf2_copy).unwrap();
            }
            let canon = std::fs::canonicalize(&sf2_copy).unwrap();
            {
                let mut state = sf_cache().lock().unwrap();
                state.entries.retain(|k, _| k.0 != canon);
            }
            let before_decodes = soundfont_decode_count();
            let barrier = Arc::new(std::sync::Barrier::new(3));
            let mut handles = Vec::new();
            for _ in 0..3 {
                let p = sf2_copy.clone();
                let b = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    b.wait();
                    load_cached_soundfont(&p).unwrap()
                }));
            }
            let loaded: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let after_decodes = soundfont_decode_count();
            assert_eq!(after_decodes - before_decodes, 1, "3 concurrent loads must decode exactly once");
            assert!(Arc::ptr_eq(&loaded[0], &loaded[1]));
            assert!(Arc::ptr_eq(&loaded[1], &loaded[2]));

            // Each synthesizer keeps private state while sharing immutable SoundFont data.
            let settings = rustysynth::SynthesizerSettings::new(44_100);
            let mut synth_a = rustysynth::Synthesizer::new(&loaded[0], &settings).unwrap();
            let mut synth_b = rustysynth::Synthesizer::new(&loaded[1], &settings).unwrap();
            synth_a.note_on(0, 60, 100);
            let (mut la, mut ra, mut lb, mut rb) = (vec![0.0; 128], vec![0.0; 128], vec![0.0; 128], vec![0.0; 128]);
            synth_a.render(&mut la, &mut ra);
            synth_b.render(&mut lb, &mut rb);
            assert!(la.iter().any(|x| x.abs() > 1e-4), "synth_a sounds");
            assert!(lb.iter().all(|x| *x == 0.0), "synth_b stays silent (private state)");

            // Missing-then-restored file: remove, verify error, restore, verify reload succeeds.
            std::fs::remove_file(&sf2_copy).unwrap();
            assert!(load_cached_soundfont(&sf2_copy).is_err());
            if std::fs::hard_link(&repo_sf2, &sf2_copy).is_err() {
                std::fs::copy(&repo_sf2, &sf2_copy).unwrap();
            }
            let restored = load_cached_soundfont(&sf2_copy).unwrap();
            assert!(Arc::ptr_eq(&restored, &loaded[0]) || restored.get_presets().len() == loaded[0].get_presets().len());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clip_voice_capacity_precomputes_overlaps_counts_overloads_and_retires_off_thread() {
        use ringbuf::{traits::{Consumer, Split}, HeapRb};

        let mut proj = crate::project::Project::default_project();
        proj.tracks.clear();
        proj.patterns.clear();
        proj.arrangement.clear();
        proj.add_track(crate::project::TrackType::Audio);
        let tid = proj.tracks[0].id.clone();
        // 24 overlapping clips on the same track -> StripSpec must precompute >= 32 slots.
        for i in 0..24 {
            proj.audio_clips.push(crate::project::AudioClip {
                track: tid.clone(),
                path: "take.wav".into(),
                start_sec: i as f64 * 0.1,
                offset_sec: 0.0,
                len_sec: 5.0,
                gain: 1.0,
                ..Default::default()
            });
        }
        assert_eq!(max_overlapping_clips_for_track(&proj, &tid, false), 24);
        let specs = StripSpec::from_project(&proj);
        assert!(specs[0].clip_voice_capacity >= 32);

        // Bounded strip with capacity 2: triggering 3 clips increments CLIP_VOICE_OVERLOADS,
        // does not grow clip_voices, and hands evicted Arc buffers to retired_clips -> retire_tx.
        let sr = 44_100u32;
        let mut mixer = Mixer::new(
            sr,
            None,
            Arc::new(StripMeter::new()),
            [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())],
        );
        mixer.strips.push(Strip::with_clip_capacity(sr, 2));
        let buf = Arc::new(vec![0.25f32; 2048]);
        let mut map = std::collections::HashMap::new();
        map.insert(1u32, (Arc::clone(&buf), Arc::clone(&buf)));
        mixer.handle_event(AudioEvent::PreparedAudioClips { clips: map });

        let before_overloads = CLIP_VOICE_OVERLOADS.load(Ordering::Relaxed);
        for _ in 0..3 {
            mixer.handle_event(AudioEvent::TriggerAudioClip {
                strip: 0,
                clip_id: 1,
                offset_sec: 0.0,
                len_sec: 0.04,
                gain: 1.0,
                params: Default::default(),
            });
        }
        assert_eq!(mixer.strips[0].clip_voices.len(), 2);
        assert_eq!(mixer.strips[0].clip_voices.capacity(), 2);
        assert_eq!(CLIP_VOICE_OVERLOADS.load(Ordering::Relaxed), before_overloads + 1);
        assert_eq!(mixer.retired_clips.len(), 1);

        // Replace audio_clips with empty map and drop our local ref; flushing retired_clips
        // moves the evicted Arc into retire_tx rather than dropping it on the callback.
        let (mut retire_tx, mut retire_rx) = HeapRb::new(16).split();
        mixer.audio_clips.clear();
        drop(buf);
        mixer.flush_retired_clips(&mut retire_tx);
        assert!(mixer.retired_clips.is_empty());
        assert!(matches!(retire_rx.try_pop(), Some(AudioEvent::RetireAudioBuffer { .. })));
    }
}

/// L5 · Zero-allocation deterministic topological sort of strips into `out`,
/// ensuring every sidechain source renders before strips that key off it.
/// Cycles (which `Project::validate` already rejects) fall back safely without looping.
pub fn compute_strip_routing_order_into(strips: &[Strip], out: &mut [usize; MAX_STRIPS]) -> usize {
    let n = strips.len().min(MAX_STRIPS);
    let mut visited = [false; MAX_STRIPS];
    let mut written = 0usize;

    for _pass in 0..n {
        let mut progress = false;
        for i in 0..n {
            if visited[i] {
                continue;
            }
            let ready = match strips[i].sidechain_source {
                Some(src) if src < n && src != i => visited[src],
                _ => true,
            };
            if ready {
                out[written] = i;
                written += 1;
                visited[i] = true;
                progress = true;
            }
        }
        if !progress {
            break;
        }
    }
    // Append any remaining strips (e.g. if a test constructs an unvalidated cycle).
    for i in 0..n {
        if !visited[i] && written < MAX_STRIPS {
            out[written] = i;
            written += 1;
        }
    }
    written
}

/// L5 · Off-callback topological order over `StripSpec`s, rejecting cycles explicitly.
pub fn compute_strip_routing_order(specs: &[StripSpec]) -> Result<Vec<usize>, String> {
    let n = specs.len();
    let mut visited = vec![false; n];
    let mut order = Vec::with_capacity(n);
    for _pass in 0..n {
        let mut progress = false;
        for i in 0..n {
            if visited[i] {
                continue;
            }
            let ready = match specs[i].sidechain_source {
                Some(src) if src < n && src != i => visited[src],
                Some(src) if src == i => return Err(format!("strip {i} sidechains from itself")),
                _ => true,
            };
            if ready {
                order.push(i);
                visited[i] = true;
                progress = true;
            }
        }
        if !progress {
            break;
        }
    }
    if order.len() != n {
        return Err("sidechain routing cycle detected".into());
    }
    Ok(order)
}

/// L4 · Off-thread retained audio memory accounting distinguishing shared vs
/// private audio buffers without double-counting shared clips (e.g. 100 shared clips).
pub fn compute_audio_memory_report(
    strips: &[Strip],
    audio_clips: &std::collections::HashMap<u32, (Arc<Vec<f32>>, Arc<Vec<f32>>)>,
) -> AudioMemoryReport {
    // Map raw buffer pointer -> (byte_len, reference_count_seen_in_mixer)
    let mut seen: std::collections::HashMap<usize, (u64, usize)> = std::collections::HashMap::new();
    let mut total_references = 0usize;

    let mut count_buf = |arc: &Arc<Vec<f32>>| {
        total_references += 1;
        let ptr = Arc::as_ptr(arc) as usize;
        let bytes = (arc.capacity() * std::mem::size_of::<f32>()) as u64;
        let entry = seen.entry(ptr).or_insert((bytes, 0));
        entry.1 += 1;
    };

    for (l, r) in audio_clips.values() {
        count_buf(l);
        count_buf(r);
    }
    for st in strips {
        for pad in st.pads.values() {
            count_buf(&pad.fallback.left);
            count_buf(&pad.fallback.right);
            for layer in &pad.layers {
                for take in &layer.takes {
                    count_buf(&take.left);
                    count_buf(&take.right);
                }
            }
        }
        for v in &st.clip_voices {
            count_buf(&v.left);
            count_buf(&v.right);
        }
    }

    let mut shared_bytes = 0u64;
    let mut private_bytes = 0u64;
    for &(bytes, refs) in seen.values() {
        if refs > 1 {
            shared_bytes += bytes;
        } else {
            private_bytes += bytes;
        }
    }

    AudioMemoryReport {
        shared_bytes,
        private_bytes,
        total_unique_bytes: shared_bytes + private_bytes,
        unique_buffers: seen.len(),
        total_references,
    }
}

#[cfg(test)]
mod l4_l5_mixer_tests {
    use super::*;

    #[test]
    fn l4_memory_report_deduplicates_100_shared_clips_and_timing_counters_work() {
        let shared_l = Arc::new(vec![0.1f32; 4096]);
        let shared_r = Arc::new(vec![0.1f32; 4096]);
        let priv_l = Arc::new(vec![0.2f32; 1024]);
        let priv_r = Arc::new(vec![0.2f32; 1024]);

        let mut clips = std::collections::HashMap::new();
        for id in 0..100u32 {
            clips.insert(id, (Arc::clone(&shared_l), Arc::clone(&shared_r)));
        }
        clips.insert(100, (Arc::clone(&priv_l), Arc::clone(&priv_r)));

        let s0 = Strip::new(44_100);
        s0.meter.set_diagnostics_enabled(true);
        let m0 = Arc::clone(&s0.meter);

        let report = compute_audio_memory_report(&[s0], &clips);
        let expected_shared = (4096 * 4 * 2) as u64;
        let expected_private = (1024 * 4 * 2) as u64;
        assert_eq!(report.shared_bytes, expected_shared, "100 shared clips must be counted ONCE");
        assert_eq!(report.private_bytes, expected_private);
        assert_eq!(report.total_unique_bytes, expected_shared + expected_private);
        assert_eq!(report.unique_buffers, 4);
        assert_eq!(report.total_references, 202);

        // Removing the private clip drops private_bytes to 0 immediately.
        clips.remove(&100);
        let report2 = compute_audio_memory_report(&[], &clips);
        assert_eq!(report2.private_bytes, 0);
        assert_eq!(report2.shared_bytes, expected_shared);

        // Verify per-strip timing diagnostics record block counts & non-negative ns.
        let mut s_diag = Strip::new(44_100);
        s_diag.meter = Arc::clone(&m0);
        let mut mx = Mixer::new(44_100, None, Arc::new(StripMeter::new()), [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())]);
        mx.handle_event(AudioEvent::SetStrips { strips: vec![s_diag] });
        let mut ol = vec![0.0f32; 256];
        let mut or = vec![0.0f32; 256];
        mx.render_block(&mut ol, &mut or);
        mx.render_block(&mut ol, &mut or);
        let snap = m0.read_timing();
        assert_eq!(snap.blocks, 2);
    }

    #[test]
    fn l5_sidechain_routing_topological_order_ducks_bass_and_respects_mute() {
        // Place Bass at strip 0 and Kick (sidechain source) at strip 1 (reverse track order!)
        // to prove topological routing renders Kick BEFORE Bass!
        let sr = 44_100u32;
        let mut bass = Strip::new(sr);
        let bass_fx = crate::project::EffectChain {
            comp_threshold: -24.0,
            comp_ratio: 8.0,
            comp_attack_ms: 1.0,
            comp_release_ms: 50.0,
            ..Default::default()
        };
        bass.inserts.configure(&bass_fx);
        bass.sidechain_source = Some(1);
        bass.gain = 1.0;
        let bass_meter = Arc::clone(&bass.meter);

        let mut kick = Strip::new(sr);
        kick.sidechain_out_l = vec![0.0; MAX_BLOCK];
        kick.sidechain_out_r = vec![0.0; MAX_BLOCK];
        kick.gain = 1.0;

        let bass_buf = Arc::new(vec![0.15f32; 2048]); // below -16 dB -> minimal self-comp
        let kick_buf = Arc::new(vec![0.95f32; 2048]); // loud kick impulse -> drives heavy ducking!
        bass.clip_voices.push(ClipVoice {
            left: Arc::clone(&bass_buf),
            right: Arc::clone(&bass_buf),
            src_start: 0,
            src_end: 2048,
            out_pos: 0,
            out_len: 2048,
            fade_in: 0,
            fade_out: 0,
            gain: 1.0,
            reversed: false,
            rate: 1.0,
            preserve_pitch: true,
        });
        kick.clip_voices.push(ClipVoice {
            left: Arc::clone(&kick_buf),
            right: Arc::clone(&kick_buf),
            src_start: 0,
            src_end: 2048,
            out_pos: 0,
            out_len: 2048,
            fade_in: 0,
            fade_out: 0,
            gain: 1.0,
            reversed: false,
            rate: 1.0,
            preserve_pitch: true,
        });

        let mut mx = Mixer::new(sr, None, Arc::new(StripMeter::new()), [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())]);
        mx.handle_event(AudioEvent::SetStrips { strips: vec![bass, kick] });
        assert_eq!(mx.routing_order[0], 1, "kick must render before bass");
        assert_eq!(mx.routing_order[1], 0);

        let mut ol = vec![0.0f32; 512];
        let mut or = vec![0.0f32; 512];
        mx.render_block(&mut ol, &mut or);
        let (sc_in_db, sc_gr_db) = bass_meter.read_comp();
        assert!(sc_in_db > -3.0 && sc_gr_db > 12.0, "loud kick must drive bass compressor GR > 12 dB (in={sc_in_db}, gr={sc_gr_db})");

        // Muting the kick removes the sidechain key signal -> gain reduction recovers toward 0!
        mx.strips[1].muted = true;
        mx.strips[1].gain_l = 0.0;
        mx.strips[1].gain_r = 0.0;
        for _ in 0..8 {
            mx.render_block(&mut ol, &mut or);
        }
        let (_, gr_muted) = bass_meter.read_comp();
        assert!(gr_muted < sc_gr_db - 8.0, "muting sidechain source must release bass ducking (gr_muted={gr_muted})");
    }

    #[test]
    fn clip_voice_supports_reverse_varispeed_and_pitch_preserving_stretch() {
        let sr = 48_000u32;
        let n = 4800usize; // 0.1s ramp 0.0 -> 1.0
        let ramp: Vec<f32> = (0..n).map(|i| i as f32 / n as f32).collect();
        let buf = Arc::new(ramp);

        let rev = ClipVoice {
            left: Arc::clone(&buf),
            right: Arc::clone(&buf),
            src_start: 0,
            src_end: n,
            out_pos: 0,
            out_len: n,
            fade_in: 0,
            fade_out: 0,
            gain: 1.0,
            reversed: true,
            rate: 1.0,
            preserve_pitch: false,
        };
        assert!(rev.sample_at(10).0 > 0.98);
        assert!(rev.sample_at(n - 10).0 < 0.02);

        let fast = ClipVoice {
            left: Arc::clone(&buf),
            right: Arc::clone(&buf),
            src_start: 0,
            src_end: n,
            out_pos: 0,
            out_len: n / 2,
            fade_in: 0,
            fade_out: 0,
            gain: 1.0,
            reversed: false,
            rate: 2.0,
            preserve_pitch: false,
        };
        assert!((fast.sample_at(n / 4).0 - 0.5).abs() < 0.01);

        let freq = 440.0f32;
        let sine: Vec<f32> = (0..sr as usize)
            .map(|i| (std::f32::consts::TAU * freq * i as f32 / sr as f32).sin())
            .collect();
        let sine_buf = Arc::new(sine);
        let stretched = ClipVoice {
            left: Arc::clone(&sine_buf),
            right: Arc::clone(&sine_buf),
            src_start: 0,
            src_end: sr as usize,
            out_pos: 0,
            out_len: (sr as usize) * 2,
            fade_in: 0,
            fade_out: 0,
            gain: 1.0,
            reversed: false,
            rate: 0.5,
            preserve_pitch: true,
        };
        let mut crossings = 0usize;
        let mut prev = stretched.sample_at(4096).0;
        for k in 4097..(4096 + sr as usize / 2) {
            let cur = stretched.sample_at(k).0;
            if prev <= 0.0 && cur > 0.0 {
                crossings += 1;
            }
            prev = cur;
        }
        let est_hz = crossings as f32 * 2.0;
        assert!(
            (est_hz - 440.0).abs() < 35.0,
            "pitch-preserving stretch must stay near 440 Hz, got {est_hz} Hz"
        );
    }
}
