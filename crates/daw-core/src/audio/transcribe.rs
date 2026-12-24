//! K7 · Offline monophonic melody & onset transcription.
//!
//! Pure, I/O-light DSP intended to run on a worker thread using decoded audio
//! from `audio::sample_file::load_sample_stereo`. Maps detected note boundaries
//! through `musical_time.rs` into editable `Note`s with per-note confidence and
//! explicit `UncertainRegion` markers for review.

use crate::audio::sample_file::load_sample_stereo;
use crate::musical_time::{seconds_to_tick_f64, TempoPoint};
use crate::project::{ArrangementSlot, AudioClip, Note, Pattern, PianoRollPattern, Project, TrackType};
use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// One transcribed MIDI note with pitch confidence and measured F0.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscribedNote {
    pub note: Note,
    /// Confidence in `0.0..=1.0`. Values below `0.65` are flagged as uncertain.
    pub confidence: f32,
    pub mean_hz: f32,
    pub start_sec: f64,
    pub end_sec: f64,
}

/// Time span where pitch detection was noisy, ambiguous, or polyphonic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UncertainRegion {
    pub start_tick: u32,
    pub end_tick: u32,
    pub start_sec: f64,
    pub end_sec: f64,
    pub reason: String,
}

/// Full offline transcription output for an audio clip or take.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptionResult {
    pub notes: Vec<TranscribedNote>,
    /// Detected attack times in timeline seconds from the clip start (used by SR11 rhythm-only mode).
    pub onsets_sec: Vec<f64>,
    pub uncertain_regions: Vec<UncertainRegion>,
    /// Aggregate monophonic pitch reliability (`0.0..=1.0`).
    pub monophonic_confidence: f32,
    pub cancelled: bool,
}

/// Configuration for `transcribe_mono_samples` / `transcribe_audio_file`.
#[derive(Debug, Clone)]
pub struct TranscribeOptions {
    /// Song timeline offset (seconds) where sample 0 sits.
    pub clip_start_sec: f64,
    /// Song base BPM and tempo map used to convert seconds -> ticks.
    pub base_bpm: f64,
    pub tempo_changes: Vec<TempoPoint>,
    /// Minimum MIDI pitch to detect (default 36 = C2 ~65.4 Hz).
    pub min_pitch: u8,
    /// Maximum MIDI pitch to detect (default 96 = C7 ~2093 Hz).
    pub max_pitch: u8,
    /// RMS silence threshold in linear amplitude (default ~ -40 dBFS = 0.01).
    pub silence_rms: f32,
    /// Timeline seconds per second of audio (below 1 for a sped-up clip).
    pub time_scale: f64,
}

impl Default for TranscribeOptions {
    fn default() -> Self {
        Self {
            clip_start_sec: 0.0,
            base_bpm: 120.0,
            tempo_changes: Vec::new(),
            min_pitch: 36,
            max_pitch: 96,
            silence_rms: 0.01,
            time_scale: 1.0,
        }
    }
}

/// Decode an audio file via `audio::sample_file::load_sample_stereo` and
/// transcribe it offline. Respects cooperative cancellation via `cancel`.
pub fn transcribe_audio_file(
    path: &Path,
    sample_rate: u32,
    opts: &TranscribeOptions,
    cancel: Option<&AtomicBool>,
) -> Result<TranscriptionResult> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(TranscriptionResult {
            notes: Vec::new(),
            onsets_sec: Vec::new(),
            uncertain_regions: Vec::new(),
            monophonic_confidence: 0.0,
            cancelled: true,
        });
    }
    let (l, r) = load_sample_stereo(path, sample_rate)?;
    let mono: Vec<f32> = l.iter().zip(&r).map(|(a, b)| 0.5 * (a + b)).collect();
    transcribe_mono_samples(&mono, sample_rate, opts, cancel)
}

/// Transcribe the part of `clip` that is audible on the timeline: its crop,
/// speed and direction are applied, and notes land where the clip plays them.
pub fn transcribe_audio_clip(
    clip: &AudioClip,
    path: &Path,
    sample_rate: u32,
    opts: &TranscribeOptions,
    cancel: Option<&AtomicBool>,
) -> Result<TranscriptionResult> {
    let (l, r) = load_sample_stereo(path, sample_rate)?;
    let mono: Vec<f32> = l.iter().zip(&r).map(|(a, b)| 0.5 * (a + b)).collect();
    transcribe_clip_samples(clip, &mono, sample_rate, opts, cancel)
}

fn transcribe_clip_samples(
    clip: &AudioClip,
    source: &[f32],
    sample_rate: u32,
    opts: &TranscribeOptions,
    cancel: Option<&AtomicBool>,
) -> Result<TranscriptionResult> {
    let sr = f64::from(sample_rate);
    let rate = f64::from(clip.effective_rate());
    let start = ((clip.offset_sec.max(0.0) * sr) as usize).min(source.len());
    let span = (clip.len_sec.max(0.0) * rate * sr).round() as usize;
    let mut heard = source[start..start.saturating_add(span).min(source.len())].to_vec();
    if clip.reversed {
        heard.reverse();
    }
    let mut opts = TranscribeOptions { clip_start_sec: clip.start_sec, ..opts.clone() };
    if clip.preserve_pitch {
        opts.time_scale /= rate;
        transcribe_mono_samples(&heard, sample_rate, &opts, cancel)
    } else {
        // Tape speed changes time and pitch together, like a different sample rate.
        transcribe_mono_samples(&heard, ((sr * rate).round() as u32).max(8_000), &opts, cancel)
    }
}

#[derive(Debug, Clone, Copy)]
struct FrameAnalysis {
    time_sec: f64,
    rms: f32,
    hz: Option<f32>,
    midi_f32: Option<f32>,
    clarity: f32,
    /// Secondary pitch ambiguity indicator (high when overlapping pitches / chords ring).
    polyphony_score: f32,
}

fn hz_to_midi(hz: f32) -> f32 {
    69.0 + 12.0 * (hz / 440.0).log2()
}

fn midi_to_hz(midi: u8) -> f32 {
    440.0 * 2.0f32.powf((f32::from(midi) - 69.0) / 12.0)
}

/// YIN cumulative-mean-normalized difference pitch estimator on one frame.
/// Returns `(Option<f0_hz>, clarity 0..1, polyphony_ambiguity 0..1)`.
fn yin_estimate_frame(
    frame: &[f32],
    sample_rate: u32,
    min_hz: f32,
    max_hz: f32,
) -> (Option<f32>, f32, f32) {
    let half = frame.len() / 2;
    if half < 16 {
        return (None, 0.0, 0.0);
    }
    let tau_min = ((sample_rate as f32 / max_hz).floor() as usize).clamp(2, half - 1);
    let tau_max = ((sample_rate as f32 / min_hz).ceil() as usize).clamp(tau_min + 1, half - 1);

    let mut diff = vec![0.0f32; tau_max + 1];
    for tau in 1..=tau_max {
        let mut sum = 0.0f32;
        for i in 0..half {
            let d = frame[i] - frame[i + tau];
            sum += d * d;
        }
        diff[tau] = sum;
    }

    let mut cmnd = vec![1.0f32; tau_max + 1];
    let mut running = 0.0f32;
    for tau in 1..=tau_max {
        running += diff[tau];
        if running > 1e-12 {
            cmnd[tau] = diff[tau] * (tau as f32) / running;
        }
    }

    // Find the first local dip below threshold (0.25) or global minimum in [tau_min..=tau_max].
    let mut best_tau = tau_min;
    let mut best_val = cmnd[tau_min];
    for tau in (tau_min + 1)..tau_max {
        let v = cmnd[tau];
        if v < best_val {
            best_val = v;
            best_tau = tau;
        }
        if v < 0.25 && v <= cmnd[tau - 1] && v <= cmnd[tau + 1] {
            best_tau = tau;
            best_val = v;
            break;
        }
    }

    // Parabolic interpolation around best_tau for accurate vibrato/pitch tracking.
    let refined_tau = if best_tau > tau_min && best_tau < tau_max {
        let s0 = cmnd[best_tau - 1];
        let s1 = cmnd[best_tau];
        let s2 = cmnd[best_tau + 1];
        let denom = s0 - 2.0 * s1 + s2;
        if denom.abs() > 1e-9 {
            best_tau as f32 + 0.5 * (s0 - s2) / denom
        } else {
            best_tau as f32
        }
    } else {
        best_tau as f32
    };

    let clarity = (1.0 - best_val).clamp(0.0, 1.0);

    // Polyphony / chord overlap heuristic: measure harmonic residual energy at
    // non-integer multiples of `best_tau` (specifically ~0.75*tau..0.85*tau or
    // strong residual CMND floor > 0.14 despite high RMS).
    let polyphony_score = if best_val > 0.15 {
        ((best_val - 0.12) / 0.35).clamp(0.0, 1.0)
    } else {
        // Also check for a deep competing non-harmonic dip at a non-multiple period.
        let mut competing = 0.0f32;
        for tau in (tau_min + 1)..tau_max {
            let ratio = tau as f32 / refined_tau.max(1.0);
            let near_harmonic = (ratio - ratio.round()).abs() < 0.12
                || (1.0 / ratio - (1.0 / ratio).round()).abs() < 0.12;
            if !near_harmonic && cmnd[tau] < 0.35 && cmnd[tau] <= cmnd[tau - 1] && cmnd[tau] <= cmnd[tau + 1] {
                competing = competing.max((0.40 - cmnd[tau]) * 2.5);
            }
        }
        competing.clamp(0.0, 1.0)
    };

    if best_val > 0.55 || refined_tau <= 0.0 {
        (None, clarity, polyphony_score.max(0.5))
    } else {
        (Some(sample_rate as f32 / refined_tau), clarity, polyphony_score)
    }
}

/// Pure DSP monophonic melody + attack transcriber over mono PCM samples (K7).
pub fn transcribe_mono_samples(
    samples: &[f32],
    sample_rate: u32,
    opts: &TranscribeOptions,
    cancel: Option<&AtomicBool>,
) -> Result<TranscriptionResult> {
    ensure!(sample_rate >= 8_000, "sample_rate must be >= 8000 Hz");
    let sr = sample_rate as f64;
    let win_len = ((sample_rate as f64 * 0.046).round() as usize).clamp(512, 4096);
    let hop_len = ((sample_rate as f64 * 0.010).round() as usize).clamp(128, 1024);

    if samples.len() < win_len {
        return Ok(TranscriptionResult {
            notes: Vec::new(),
            onsets_sec: Vec::new(),
            uncertain_regions: Vec::new(),
            monophonic_confidence: 0.0,
            cancelled: false,
        });
    }

    let min_hz = midi_to_hz(opts.min_pitch.min(opts.max_pitch));
    let max_hz = midi_to_hz(opts.max_pitch.max(opts.min_pitch));

    let mut frames: Vec<FrameAnalysis> = Vec::new();
    let mut pos = 0usize;
    while pos + win_len <= samples.len() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(TranscriptionResult {
                notes: Vec::new(),
                onsets_sec: Vec::new(),
                uncertain_regions: Vec::new(),
                monophonic_confidence: 0.0,
                cancelled: true,
            });
        }
        let slice = &samples[pos..pos + win_len];
        let rms = (slice.iter().map(|&s| s * s).sum::<f32>() / slice.len() as f32).sqrt();
        let time_sec = pos as f64 / sr * opts.time_scale;
        if rms < opts.silence_rms {
            frames.push(FrameAnalysis {
                time_sec,
                rms,
                hz: None,
                midi_f32: None,
                clarity: 0.0,
                polyphony_score: 0.0,
            });
        } else {
            let (hz, clarity, poly) = yin_estimate_frame(slice, sample_rate, min_hz, max_hz);
            frames.push(FrameAnalysis {
                time_sec,
                rms,
                hz,
                midi_f32: hz.map(hz_to_midi),
                clarity,
                polyphony_score: poly,
            });
        }
        pos += hop_len;
    }

    let sec_to_tick = |rel_sec: f64| -> u32 {
        seconds_to_tick_f64(
            opts.base_bpm,
            &opts.tempo_changes,
            (opts.clip_start_sec + rel_sec).max(0.0),
        )
        .round()
        .max(0.0) as u32
    };

    // Segment into note / attack spans using silence gating, re-attack energy rises
    // (for repeated notes of the same pitch!), and pitch jumps > 0.85 semitones
    // (leaving ±0.5-semitone vibrato merged as one coherent note).
    struct Span {
        start_idx: usize,
        end_idx: usize,
    }
    let mut spans: Vec<Span> = Vec::new();
    let mut onsets_sec: Vec<f64> = Vec::new();
    let mut cur_start: Option<usize> = None;
    let mut running_midi_sum = 0.0f32;
    let mut running_midi_cnt = 0usize;
    let mut peak_rms = 0.0f32;
    let mut min_rms_since_peak = f32::MAX;

    for i in 0..frames.len() {
        let f = frames[i];
        let active = f.rms >= opts.silence_rms;
        match (cur_start, active) {
            (None, true) => {
                cur_start = Some(i);
                onsets_sec.push(f.time_sec);
                running_midi_sum = 0.0;
                running_midi_cnt = 0;
                peak_rms = f.rms;
                min_rms_since_peak = f.rms;
                if let Some(m) = f.midi_f32 {
                    if f.clarity >= 0.72 {
                        running_midi_sum += m;
                        running_midi_cnt += 1;
                    }
                }
            }
            (Some(s), false) => {
                spans.push(Span { start_idx: s, end_idx: i });
                cur_start = None;
            }
            (Some(s), true) => {
                let len_frames = i - s;
                // Re-attack detection for repeated notes (energy dipped then jumped up sharply).
                let is_reattack = len_frames >= 4
                    && min_rms_since_peak < peak_rms * 0.55
                    && f.rms > min_rms_since_peak * 1.9
                    && i > 0
                    && f.rms > frames[i - 1].rms * 1.35;
                // Pitch jump detection (> 0.85 semitones away from running steady-state mean,
                // skipping the first 2 frames of a noisy attack).
                let is_pitch_jump = len_frames >= 3
                    && running_midi_cnt >= 2
                    && f.clarity >= 0.75
                    && f.midi_f32.is_some_and(|m| {
                        let mean_m = running_midi_sum / running_midi_cnt as f32;
                        (m - mean_m).abs() > 0.85
                    });

                if is_reattack || is_pitch_jump {
                    spans.push(Span { start_idx: s, end_idx: i });
                    cur_start = Some(i);
                    onsets_sec.push(f.time_sec);
                    running_midi_sum = 0.0;
                    running_midi_cnt = 0;
                    peak_rms = f.rms;
                    min_rms_since_peak = f.rms;
                } else {
                    if f.rms > peak_rms {
                        peak_rms = f.rms;
                        min_rms_since_peak = f.rms;
                    } else if f.rms < min_rms_since_peak {
                        min_rms_since_peak = f.rms;
                    }
                }
                if let Some(m) = f.midi_f32 {
                    // Ignore noisy attack transient frames when updating steady pitch mean.
                    if f.clarity >= 0.72 {
                        running_midi_sum += m;
                        running_midi_cnt += 1;
                    }
                }
            }
            (None, false) => {}
        }
    }
    if let Some(s) = cur_start {
        spans.push(Span {
            start_idx: s,
            end_idx: frames.len(),
        });
    }

    let max_rms = frames
        .iter()
        .map(|f| f.rms)
        .fold(0.0f32, f32::max)
        .max(1e-6);

    let mut notes = Vec::new();
    let mut uncertain_regions = Vec::new();
    let mut conf_sum = 0.0f32;
    let mut conf_cnt = 0usize;

    for sp in spans {
        if sp.end_idx <= sp.start_idx {
            continue;
        }
        let span_frames = &frames[sp.start_idx..sp.end_idx];
        let start_sec = span_frames.first().unwrap().time_sec;
        let end_sec = span_frames.last().unwrap().time_sec + (hop_len as f64 / sr * opts.time_scale);
        if end_sec - start_sec < 0.03 {
            continue; // ignore sub-30ms click
        }
        let start_tick = sec_to_tick(start_sec);
        let end_tick = sec_to_tick(end_sec).max(start_tick + 15);

        // Skip leading noisy attack frames (up to 2 frames / 20ms) if steadier frames follow.
        let skip = if span_frames.len() > 4 { 2 } else { 0 };
        let body = &span_frames[skip..];

        let mut pitched: Vec<(f32, f32, f32)> = body
            .iter()
            .filter_map(|f| Some((f.midi_f32?, f.hz?, f.clarity)))
            .collect();

        let avg_poly =
            body.iter().map(|f| f.polyphony_score).sum::<f32>() / body.len().max(1) as f32;
        let avg_clarity = body.iter().map(|f| f.clarity).sum::<f32>() / body.len().max(1) as f32;

        if pitched.is_empty() {
            uncertain_regions.push(UncertainRegion {
                start_tick,
                end_tick,
                start_sec,
                end_sec,
                reason: "unpitched or noisy attack — no clear fundamental".into(),
            });
            conf_cnt += 1;
            continue;
        }

        // Median MIDI pitch (robust against attack glitches and vibrato peaks).
        pitched.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mid = pitched.len() / 2;
        let med_midi = pitched[mid].0;
        let med_hz = pitched[mid].1;
        let pitch_u8 = med_midi.round().clamp(0.0, 127.0) as u8;

        // Compute pitch stability & confidence (penalize polyphonic overlap and low clarity).
        let voiced_ratio = pitched.len() as f32 / body.len().max(1) as f32;
        let confidence = (avg_clarity * voiced_ratio * (1.0 - 0.75 * avg_poly)).clamp(0.0, 1.0);
        conf_sum += confidence;
        conf_cnt += 1;

        let span_peak = span_frames
            .iter()
            .map(|f| f.rms)
            .fold(0.0f32, f32::max);
        let vel = ((span_peak / max_rms) * 95.0 + 25.0).round().clamp(1.0, 127.0) as u8;

        if avg_poly >= 0.30 {
            uncertain_regions.push(UncertainRegion {
                start_tick,
                end_tick,
                start_sec,
                end_sec,
                reason: "overlapping pitches or chord detected — review monophonic pitch".into(),
            });
        } else if confidence < 0.65 {
            uncertain_regions.push(UncertainRegion {
                start_tick,
                end_tick,
                start_sec,
                end_sec,
                reason: "low pitch confidence — noisy or ambiguous note".into(),
            });
        }

        notes.push(TranscribedNote {
            note: Note {
                pitch: pitch_u8,
                tick: start_tick,
                duration: end_tick.saturating_sub(start_tick).max(15),
                vel,
            },
            confidence,
            mean_hz: med_hz,
            start_sec,
            end_sec,
        });
    }

    let monophonic_confidence = if conf_cnt > 0 {
        (conf_sum / conf_cnt as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };

    Ok(TranscriptionResult {
        notes,
        onsets_sec,
        uncertain_regions,
        monophonic_confidence,
        cancelled: false,
    })
}

/// Materialize a `TranscriptionResult` onto a new editable MIDI track & pattern
/// without touching any source audio clip or track (so audio & MIDI can be
/// auditioned independently and undo/cancel preserves the recording).
pub fn materialize_transcribed_midi(
    project: &mut Project,
    name: &str,
    result: &TranscriptionResult,
) -> Result<(String, String)> {
    if result.cancelled {
        bail!("cannot materialize a cancelled transcription");
    }
    let tpb = project.ticks_per_bar().max(1);
    let max_end_tick = result
        .notes
        .iter()
        .map(|n| n.note.tick.saturating_add(n.note.duration))
        .max()
        .unwrap_or(tpb);
    let bars = max_end_tick.div_ceil(tpb).clamp(1, u32::from(u8::MAX));

    let tid = project.add_track(TrackType::Melodic);
    if let Some(tr) = project.tracks.iter_mut().find(|t| t.id == tid) {
        tr.name = name.to_string();
    }
    let pid = format!("tr_{tid}_midi");
    let notes: Vec<Note> = result.notes.iter().map(|tn| tn.note.clone()).collect();
    project.patterns.push(Pattern::PianoRoll(PianoRollPattern {
        id: pid.clone(),
        name: name.to_string(),
        bars: bars as u8,
        ticks_per_bar: tpb,
        notes,
        legato: false,
        cc_events: Vec::new(),
        pitch_bends: Vec::new(),
        legato_overlap_ticks: 0,
        legato_max_gap_ticks: None,
        swing: None,
    }));
    if let Some(tr) = project.tracks.iter_mut().find(|t| t.id == tid) {
        tr.patterns.push(pid.clone());
    }
    project.arrangement.push(ArrangementSlot {
        track: tid.clone(),
        pattern: pid.clone(),
        bar: 0,
        offset_ticks: 0,
        len_bars: Some(bars),
        gain: 1.0,
    });
    Ok((tid, pid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    fn synth_tone(sr: u32, dur_sec: f64, hz: f32, amp: f32) -> Vec<f32> {
        let n = (dur_sec * f64::from(sr)).round() as usize;
        (0..n)
            .map(|i| {
                let t = i as f32 / sr as f32;
                let env = (t / 0.01).min(1.0) * (((dur_sec as f32) - t) / 0.015).clamp(0.0, 1.0);
                amp * env * (TAU * hz * t).sin()
            })
            .collect()
    }

    #[test]
    fn clip_transcription_hears_what_the_timeline_plays() {
        let sr = 44_100u32;
        // 1 s of C5, then 1 s of A4.
        let mut source = synth_tone(sr, 1.0, 523.25, 0.6);
        source.extend(synth_tone(sr, 1.0, 440.0, 0.6));
        let opts = TranscribeOptions::default();
        let run = |clip: &AudioClip| -> Vec<(u8, f64)> {
            let result = transcribe_clip_samples(clip, &source, sr, &opts, None).unwrap();
            result.notes.iter().map(|n| (n.note.pitch, f64::from(n.note.tick) / 240.0)).collect()
        };
        let near = |got: &[(u8, f64)], want: &[(u8, f64)]| {
            assert_eq!(got.len(), want.len(), "{got:?} vs {want:?}");
            for (g, w) in got.iter().zip(want) {
                assert!(g.0 == w.0 && (g.1 - w.1).abs() < 0.08, "{got:?} vs {want:?}");
            }
        };
        let clip = AudioClip { start_sec: 4.0, offset_sec: 1.0, len_sec: 1.0, ..Default::default() };
        near(&run(&clip), &[(69, 4.0)]);
        let whole = AudioClip { start_sec: 4.0, len_sec: 2.0, ..Default::default() };
        near(&run(&whole), &[(72, 4.0), (69, 5.0)]);
        near(&run(&AudioClip { reversed: true, ..whole.clone() }), &[(69, 4.0), (72, 5.0)]);
        // Twice as fast: half the time, and an octave up unless pitch is preserved.
        let fast = AudioClip { len_sec: 1.0, playback_rate: 2.0, preserve_pitch: true, ..whole };
        near(&run(&fast), &[(72, 4.0), (69, 4.5)]);
        near(&run(&AudioClip { preserve_pitch: false, ..fast }), &[(84, 4.0), (81, 4.5)]);
    }

    #[test]
    fn k7_silence_returns_zero_notes() {
        let samples = vec![0.0f32; 44_100];
        let res = transcribe_mono_samples(&samples, 44_100, &TranscribeOptions::default(), None).unwrap();
        assert!(res.notes.is_empty());
        assert!(res.onsets_sec.is_empty());
        assert!(!res.cancelled);
    }

    #[test]
    fn k7_repeated_notes_vibrato_noisy_attack_and_overlapping_pitches() {
        let sr = 44_100u32;
        let opts = TranscribeOptions {
            base_bpm: 120.0,
            // Tempo change at bar 1 (tick 480) to verify tempo-map tick mapping.
            tempo_changes: vec![TempoPoint { tick: 480, bpm: 120.0, ramp: false }],
            ..Default::default()
        };

        // 1. Repeated A4 (MIDI 69, 440 Hz) separated by a brief re-attack dip / rest.
        let mut rep = Vec::new();
        rep.extend(synth_tone(sr, 0.35, 440.0, 0.6));
        rep.extend(vec![0.0f32; (0.08 * sr as f64) as usize]);
        rep.extend(synth_tone(sr, 0.35, 440.0, 0.6));
        let r_rep = transcribe_mono_samples(&rep, sr, &opts, None).unwrap();
        assert_eq!(r_rep.notes.len(), 2, "repeated notes must split into 2 notes: {:?}", r_rep.notes);
        assert_eq!(r_rep.notes[0].note.pitch, 69);
        assert_eq!(r_rep.notes[1].note.pitch, 69);
        assert!(r_rep.notes[0].confidence > 0.75);

        // 2. Vibrato (±35 cents @ 5.5 Hz around C5 = MIDI 72 = 523.25 Hz) stays ONE note.
        let vib_n = (0.6 * sr as f64) as usize;
        let mut phase = 0.0f32;
        let vib: Vec<f32> = (0..vib_n)
            .map(|i| {
                let t = i as f32 / sr as f32;
                let cents = 35.0 * (TAU * 5.5 * t).sin();
                let hz = 523.251 * 2.0f32.powf(cents / 1200.0);
                phase += TAU * hz / sr as f32;
                0.6 * phase.sin()
            })
            .collect();
        let r_vib = transcribe_mono_samples(&vib, sr, &opts, None).unwrap();
        assert_eq!(r_vib.notes.len(), 1, "vibrato must remain a single note: {:?}", r_vib.notes);
        assert_eq!(r_vib.notes[0].note.pitch, 72);

        // 3. Noisy attack (15ms deterministic pseudo-noise burst + steady E4 = MIDI 64 = 329.63 Hz).
        let mut noisy = Vec::new();
        let mut seed = 1234567u32;
        for _ in 0..((0.015 * sr as f64) as usize) {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let n = ((seed >> 8) as f32 / ((1u32 << 24) as f32)) * 2.0 - 1.0;
            noisy.push(0.4 * n);
        }
        noisy.extend(synth_tone(sr, 0.45, 329.628, 0.6));
        let r_noisy = transcribe_mono_samples(&noisy, sr, &opts, None).unwrap();
        assert!(!r_noisy.notes.is_empty());
        assert_eq!(r_noisy.notes[0].note.pitch, 64, "steady pitch recovered after noisy attack");

        // 4. Overlapping pitches (C4 + F#4 tritone chord) -> flagged as uncertain region!
        let chord_n = (0.5 * sr as f64) as usize;
        let chord: Vec<f32> = (0..chord_n)
            .map(|i| {
                let t = i as f32 / sr as f32;
                0.4 * (TAU * 261.626 * t).sin() + 0.4 * (TAU * 369.994 * t).sin()
            })
            .collect();
        let r_chord = transcribe_mono_samples(&chord, sr, &opts, None).unwrap();
        assert!(
            !r_chord.uncertain_regions.is_empty(),
            "overlapping pitches must be marked uncertain for review: {r_chord:?}"
        );

        // 5. Cancellation returns cleanly and leaves project recording untouched.
        let cancel = AtomicBool::new(true);
        let r_cancel = transcribe_mono_samples(&rep, sr, &opts, Some(&cancel)).unwrap();
        assert!(r_cancel.cancelled);
        let mut proj = Project::default_project();
        let orig_clips = proj.audio_clips.clone();
        assert!(materialize_transcribed_midi(&mut proj, "Lead MIDI", &r_cancel).is_err());
        assert_eq!(proj.audio_clips, orig_clips);

        // 6. Materializing creates a separate editable MIDI track so audio/MIDI audition independently.
        let (tid, pid) = materialize_transcribed_midi(&mut proj, "Lead MIDI", &r_rep).unwrap();
        assert!(proj.tracks.iter().any(|t| t.id == tid));
        assert!(proj.patterns.iter().any(|p| p.id() == pid));
        assert_eq!(proj.audio_clips, orig_clips, "source audio clips completely untouched");
    }
}
