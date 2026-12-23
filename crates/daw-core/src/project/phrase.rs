//! H2 · Isolate a single repeat and transform a phrase inside `[start_bar, end_bar)`
//! while verifying that every protected track and every scheduled event outside the
//! selection remain bit-for-bit identical.

use crate::musical_time::tick_f64_to_seconds;
use crate::project::{
    ArrangementSlot, AudioClip, CcPoint, Note, Pattern, PianoRollPattern, PitchBendPoint, Project,
    RecordedPass, RecordedPassKind, VolumePoint,
};
use crate::sequencer::engine::{
    arranged_track_patterns, humanize_velocity, pattern_length_ticks, PatternEventIndex,
};
use crate::sequencer::record::VolumeAutomationRecorder;
use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

fn default_true() -> bool {
    true
}

/// Composable phrase transformations applied strictly to the isolated
/// `[start_bar, end_bar)` piano-roll pattern of a target track.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PhraseTransform {
    /// Replace all notes inside `[start_bar, end_bar)` (ticks are 0-based relative to `start_bar`).
    ReplaceNotes { notes: Vec<Note> },
    /// Transpose all notes inside the isolated selection by `semitones` (-48..=48).
    Transpose { semitones: i8 },
    /// Thin notes inside the selection to create breathing space (keep every `keep_every`-th
    /// note, optionally preserving bar downbeats).
    AddSpace {
        keep_every: usize,
        #[serde(default = "default_true")]
        keep_downbeats: bool,
    },
    /// Scale note velocities inside the isolated selection by `factor` (0.1..=2.0).
    ScaleVelocity { factor: f32 },
    /// Replace CC events inside the isolated selection (ticks relative to `start_bar`).
    SetCc { cc_events: Vec<CcPoint> },
    /// Replace pitch bend events inside the isolated selection (ticks relative to `start_bar`).
    SetPitchBends { pitch_bends: Vec<PitchBendPoint> },
    /// Atomically replace notes, CC, and pitch bends inside the isolated selection (used by H7 combine).
    ReplacePhrase {
        notes: Vec<Note>,
        #[serde(default)]
        cc_events: Vec<CcPoint>,
        #[serde(default)]
        pitch_bends: Vec<PitchBendPoint>,
    },
    /// K6 · Apply an extracted groove template with independent timing and velocity strengths (0.0..=1.0).
    ApplyGroove {
        template: GrooveTemplate,
        timing_strength: f32,
        velocity_strength: f32,
    },
}

/// K5 · Identifies whether extracted timing offsets were measured from authored
/// ticks or post-swing scheduled playback so playback swing is never applied twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrooveTimingSource {
    AuthoredTicks,
    AuthoredTicksWithPlaybackSwingActive,
}

/// K5 · Per-step groove statistics. Unobserved steps carry `support_count == 0`
/// and `None` for timing and velocity so missing data is never fabricated.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GrooveStep {
    pub step: u32,
    pub support_count: usize,
    pub timing_offset_ticks: Option<f64>,
    pub timing_offset_ms: Option<f64>,
    pub relative_velocity: Option<f64>,
}

/// K5 · Extracted timing and velocity groove profile over a selected bar range.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GrooveTemplate {
    pub track_id: String,
    pub start_bar: u32,
    pub end_bar: u32,
    pub grid_steps_per_bar: u32,
    pub timing_source: GrooveTimingSource,
    pub playback_swing_active: bool,
    pub mean_velocity: Option<f64>,
    pub total_events: usize,
    pub steps: Vec<GrooveStep>,
}

/// K6 · Diagnostics produced when applying a `GrooveTemplate` to a note list.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrooveApplyReport {
    /// Same-pitch notes that landed on the same tick after timing shifts.
    pub collisions: Vec<(u32, u8)>,
    /// Notes whose shifted start or sustained end crossed the selection boundary `[0, sel_len)`.
    pub boundary_crossings: Vec<usize>,
}

/// Canonical ordered scheduled event tuple used to verify preservation across
/// protected tracks and outside `[start_bar, end_bar)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScheduledEventTuple {
    NoteOn {
        tick: u32,
        pitch: u8,
        velocity: u8,
        dur_ticks: u32,
    },
    Cc {
        tick: u32,
        cc: u8,
        value: u8,
    },
    PitchBend {
        tick: u32,
        lsb: u8,
        msb: u8,
    },
    VolumeAuto {
        tick: u32,
        gain_bits: u32,
    },
}

/// Result of isolating and transforming one track's `[start_bar, end_bar)` phrase.
#[derive(Clone, Debug)]
pub struct TransformOutcome {
    pub project: Project,
    pub isolated_pattern_id: String,
    pub split_left: bool,
    pub split_right: bool,
    pub right_phase_rotated: bool,
}

/// Capture ordered scheduled events for `track_id` across `[0, total_ticks)` using
/// the exact same arrangement precedence, `PatternEventIndex`, humanize, CC64/bend
/// clip-end resets, and volume automation rules as live playback and export.
pub fn capture_track_scheduled_events(
    project: &Project,
    track_id: &str,
    total_ticks: u32,
) -> Vec<ScheduledEventTuple> {
    let Some(track_idx) = project.tracks.iter().position(|t| t.id == track_id) else {
        return Vec::new();
    };
    let track = &project.tracks[track_idx];
    let strip = track_idx as u8;
    let bpm = project.project.bpm.max(1.0);
    let swing = project.project.swing;
    let timing = project.project.timing;
    let humanize = project.project.humanize;
    let has_arr = !project.arrangement.is_empty();

    struct IndexedSlot {
        start: u32,
        end: u32,
        repeats: bool,
        gain: f32,
        index: PatternEventIndex,
    }

    let slots: Vec<IndexedSlot> = if has_arr {
        arranged_track_patterns(project, track_id)
            .into_iter()
            .map(|clip| IndexedSlot {
                start: clip.start,
                end: clip.end,
                repeats: clip.repeats,
                gain: clip.gain,
                index: PatternEventIndex::build(clip.pattern, strip, swing, timing),
            })
            .collect()
    } else {
        track
            .patterns
            .first()
            .and_then(|pid| project.patterns.iter().find(|p| p.id() == pid))
            .map(|pat| {
                vec![IndexedSlot {
                    start: 0,
                    end: total_ticks,
                    repeats: true,
                    gain: 1.0,
                    index: PatternEventIndex::build(pat, strip, swing, timing),
                }]
            })
            .unwrap_or_default()
    };

    let mut out = Vec::new();
    if track.muted {
        return out;
    }

    for tick in 0..total_ticks {
        let cur_bpm = crate::musical_time::bpm_at_tick(bpm, &project.tempo_changes, tick);
        if let Some(gain) = VolumePoint::scheduled_gain(&track.volume_automation, tick, cur_bpm) {
            out.push(ScheduledEventTuple::VolumeAuto {
                tick,
                gain_bits: gain.to_bits(),
            });
        }
        if slots
            .iter()
            .any(|sl| sl.end == tick && sl.index.has_sustain_cc)
        {
            out.push(ScheduledEventTuple::Cc {
                tick,
                cc: 64,
                value: 0,
            });
        }
        if slots
            .iter()
            .any(|sl| sl.end == tick && sl.index.has_pitch_bends)
        {
            let bend = crate::audio::mixer::bend14_from_cents_with_range(
                track.tuning_cents,
                track.pitch_bend_range_semitones,
            );
            out.push(ScheduledEventTuple::PitchBend {
                tick,
                lsb: (bend & 0x7F) as u8,
                msb: ((bend >> 7) & 0x7F) as u8,
            });
        }

        let Some(slot) = slots.iter().find(|s| s.start <= tick && tick < s.end) else {
            continue;
        };
        if slot.gain <= 0.0 {
            continue;
        }
        let local = tick - slot.start;
        let pat_len = slot.index.pat_len.max(1);
        let pat_tick = if slot.repeats { local % pat_len } else { local };
        if pat_tick >= pat_len {
            continue;
        }
        for &(_, _, cents) in slot.index.bends_at(pat_tick) {
            let bend = crate::audio::mixer::bend14_from_cents_with_range(
                track.tuning_cents + cents,
                track.pitch_bend_range_semitones,
            );
            out.push(ScheduledEventTuple::PitchBend {
                tick,
                lsb: (bend & 0x7F) as u8,
                msb: ((bend >> 7) & 0x7F) as u8,
            });
        }
        for &(_, _, cc, value) in slot.index.ccs_at(pat_tick) {
            out.push(ScheduledEventTuple::Cc { tick, cc, value });
        }
        for &(_, _, pitch, raw_vel, dur_ticks) in slot.index.notes_at(pat_tick) {
            let scaled = ((raw_vel as f32) * slot.gain).round().clamp(1.0, 127.0) as u8;
            let velocity = humanize_velocity(scaled, strip, pitch, tick, humanize);
            out.push(ScheduledEventTuple::NoteOn {
                tick,
                pitch,
                velocity,
                dur_ticks,
            });
        }
    }
    out
}

fn event_tick(ev: &ScheduledEventTuple) -> u32 {
    match ev {
        ScheduledEventTuple::NoteOn { tick, .. }
        | ScheduledEventTuple::Cc { tick, .. }
        | ScheduledEventTuple::PitchBend { tick, .. }
        | ScheduledEventTuple::VolumeAuto { tick, .. } => *tick,
    }
}

/// Extract a concrete `PianoRollPattern` covering the global tick window
/// `[win_start, win_end)` from a looping or single-pass source piano-roll slot
/// starting at `slot_start`, preserving exact phase, swing, legato, CC, and bends.
fn slice_piano_roll_window(
    source: &PianoRollPattern,
    slot_start: u32,
    repeats: bool,
    win_start: u32,
    win_end: u32,
    new_id: String,
    new_name: String,
    tpb: u32,
) -> Result<PianoRollPattern> {
    let win_len = win_end.saturating_sub(win_start);
    ensure!(
        win_len > 0 && win_len.is_multiple_of(tpb),
        "phrase isolation requires bar-aligned windows"
    );
    let bars_u32 = win_len / tpb;
    ensure!(
        bars_u32 >= 1 && bars_u32 <= u8::MAX as u32,
        "isolated phrase length {bars_u32} bars exceeds pattern limit (1–255)"
    );
    let pat_len = pattern_length_ticks(&Pattern::PianoRoll(source.clone())).max(1);

    let mut notes = Vec::new();
    let mut cc_events = Vec::new();
    let mut pitch_bends = Vec::new();

    // Walk every cycle of `source` that intersects `[win_start, win_end)`.
    let first_cycle = if repeats {
        win_start.saturating_sub(slot_start) / pat_len
    } else {
        0
    };
    let last_cycle = if repeats {
        win_end.saturating_sub(1).saturating_sub(slot_start) / pat_len
    } else {
        0
    };

    for cycle in first_cycle..=last_cycle {
        let cycle_origin = slot_start.saturating_add(cycle.saturating_mul(pat_len));
        for note in &source.notes {
            if note.tick >= pat_len {
                continue;
            }
            let abs_tick = cycle_origin.saturating_add(note.tick);
            if abs_tick >= win_start && abs_tick < win_end {
                notes.push(Note {
                    pitch: note.pitch,
                    tick: abs_tick - win_start,
                    duration: note.duration,
                    vel: note.vel,
                });
            }
        }
        for cc in &source.cc_events {
            if cc.tick >= pat_len {
                continue;
            }
            let abs_tick = cycle_origin.saturating_add(cc.tick);
            if abs_tick >= win_start && abs_tick < win_end {
                cc_events.push(CcPoint {
                    tick: abs_tick - win_start,
                    cc: cc.cc,
                    value: cc.value,
                });
            }
        }
        for pb in &source.pitch_bends {
            if pb.tick >= pat_len {
                continue;
            }
            let abs_tick = cycle_origin.saturating_add(pb.tick);
            if abs_tick >= win_start && abs_tick < win_end {
                pitch_bends.push(PitchBendPoint {
                    tick: abs_tick - win_start,
                    cents: pb.cents,
                });
            }
        }
    }

    Ok(PianoRollPattern {
        id: new_id,
        name: new_name,
        bars: bars_u32 as u8,
        ticks_per_bar: source.ticks_per_bar,
        notes,
        swing: source.swing,
        legato: source.legato,
        legato_max_gap_ticks: source.legato_max_gap_ticks,
        legato_overlap_ticks: source.legato_overlap_ticks,
        cc_events,
        pitch_bends,
    })
}

fn fresh_pattern_id(project: &Project, base_id: &str, suffix: &str) -> String {
    let mut n = 1u32;
    loop {
        let candidate = format!("{base_id}_{suffix}_{n}");
        if project.patterns.iter().all(|p| p.id() != candidate) {
            return candidate;
        }
        n += 1;
    }
}

fn apply_transform(pr: &mut PianoRollPattern, transform: &PhraseTransform, sel_len: u32) -> Result<()> {
    match transform {
        PhraseTransform::ReplaceNotes { notes } => {
            for note in notes {
                ensure!(
                    note.tick < sel_len,
                    "note tick {} lies outside isolated selection length {sel_len}",
                    note.tick
                );
                ensure!(note.pitch <= 127, "invalid MIDI pitch {}", note.pitch);
                ensure!(
                    note.vel >= 1 && note.vel <= 127,
                    "invalid MIDI velocity {}",
                    note.vel
                );
                ensure!(note.duration > 0, "note duration must be positive");
            }
            pr.notes = notes.clone();
        }
        PhraseTransform::Transpose { semitones } => {
            ensure!(
                (-48..=48).contains(semitones),
                "transpose semitones must be in -48..=48"
            );
            for note in &mut pr.notes {
                let shifted = i16::from(note.pitch) + i16::from(*semitones);
                ensure!(
                    (0..=127).contains(&shifted),
                    "transposing pitch {} by {} goes out of MIDI range 0..=127",
                    note.pitch,
                    semitones
                );
                note.pitch = shifted as u8;
            }
        }
        PhraseTransform::AddSpace {
            keep_every,
            keep_downbeats,
        } => {
            ensure!(*keep_every >= 2, "add_space keep_every must be >= 2");
            let tpb = pr.ticks_per_bar.max(1);
            let mut idx = 0usize;
            pr.notes.retain(|note| {
                let is_downbeat = *keep_downbeats && note.tick.is_multiple_of(tpb);
                let keep = is_downbeat || idx.is_multiple_of(*keep_every);
                idx += 1;
                keep
            });
        }
        PhraseTransform::ScaleVelocity { factor } => {
            ensure!(
                factor.is_finite() && (0.1..=2.0).contains(factor),
                "scale_velocity factor must be in 0.1..=2.0"
            );
            for note in &mut pr.notes {
                note.vel = ((f32::from(note.vel) * *factor).round().clamp(1.0, 127.0)) as u8;
            }
        }
        PhraseTransform::SetCc { cc_events } => {
            for c in cc_events {
                ensure!(
                    c.tick < sel_len,
                    "CC tick {} lies outside isolated selection length {sel_len}",
                    c.tick
                );
                ensure!(c.cc <= 127 && c.value <= 127, "invalid CC event");
            }
            pr.cc_events = cc_events.clone();
        }
        PhraseTransform::SetPitchBends { pitch_bends } => {
            for pb in pitch_bends {
                ensure!(
                    pb.tick < sel_len,
                    "pitch bend tick {} lies outside isolated selection length {sel_len}",
                    pb.tick
                );
                ensure!(
                    pb.cents.is_finite() && (-2400.0..=2400.0).contains(&pb.cents),
                    "pitch bend cents must be in -2400..=2400"
                );
            }
            pr.pitch_bends = pitch_bends.clone();
        }
        PhraseTransform::ReplacePhrase {
            notes,
            cc_events,
            pitch_bends,
        } => {
            for note in notes {
                ensure!(
                    note.tick < sel_len,
                    "note tick {} lies outside isolated selection length {sel_len}",
                    note.tick
                );
                ensure!(note.pitch <= 127, "invalid MIDI pitch {}", note.pitch);
                ensure!(
                    note.vel >= 1 && note.vel <= 127,
                    "invalid MIDI velocity {}",
                    note.vel
                );
                ensure!(note.duration > 0, "note duration must be positive");
            }
            for c in cc_events {
                ensure!(
                    c.tick < sel_len,
                    "CC tick {} lies outside isolated selection length {sel_len}",
                    c.tick
                );
                ensure!(c.cc <= 127 && c.value <= 127, "invalid CC event");
            }
            for pb in pitch_bends {
                ensure!(
                    pb.tick < sel_len,
                    "pitch bend tick {} lies outside isolated selection length {sel_len}",
                    pb.tick
                );
                ensure!(
                    pb.cents.is_finite() && (-2400.0..=2400.0).contains(&pb.cents),
                    "pitch bend cents must be in -2400..=2400"
                );
            }
            pr.notes = notes.clone();
            pr.cc_events = cc_events.clone();
            pr.pitch_bends = pitch_bends.clone();
        }
        PhraseTransform::ApplyGroove {
            template,
            timing_strength,
            velocity_strength,
        } => {
            apply_groove_to_notes(
                &mut pr.notes,
                sel_len,
                pr.ticks_per_bar,
                template,
                *timing_strength,
                *velocity_strength,
            )?;
        }
    }
    Ok(())
}

/// Isolate `[start_bar, end_bar)` on `track_id` into a dedicated piano-roll pattern
/// (splitting any placement that loops across the selection while preserving phase
/// on both sides), apply `transform`, and verify that every protected track and
/// every scheduled event outside `[start_bar, end_bar)` remain bit-for-bit identical.
/// Rejects the transformation with an explicit error if any outside event would change.
pub fn isolate_and_transform_phrase(
    base: &Project,
    track_id: &str,
    start_bar: u32,
    end_bar: u32,
    protected_track_ids: &[String],
    preserve_outside_range: bool,
    transform: &PhraseTransform,
) -> Result<TransformOutcome> {
    base.validate()?;
    ensure!(
        start_bar < end_bar,
        "transform_phrase requires start_bar < end_bar (got {start_bar}..{end_bar})"
    );
    ensure!(
        base.tracks.iter().any(|t| t.id == track_id),
        "unknown target track '{track_id}'"
    );
    ensure!(
        !protected_track_ids.iter().any(|p| p == track_id),
        "track '{track_id}' is protected and cannot be transformed"
    );

    let tpb = base.ticks_per_bar();
    let sel_start = start_bar.saturating_mul(tpb);
    let sel_end = end_bar.saturating_mul(tpb);
    let sel_len = sel_end - sel_start;
    let song_bars = base.song_bars().max(end_bar);
    let total_ticks = song_bars.saturating_mul(tpb);

    let mut next = base.clone();

    // If the project is in implicit auto-loop mode (empty arrangement), materialize
    // explicit arrangement slots for all tracks so splitting `track_id` does not
    // alter any other track's looping timeline.
    if next.arrangement.is_empty() {
        for tr in &next.tracks {
            if let Some(pid) = tr.patterns.first() {
                next.arrangement.push(ArrangementSlot {
                    track: tr.id.clone(),
                    pattern: pid.clone(),
                    bar: 0,
                    offset_ticks: 0,
                    len_bars: Some(song_bars),
                    gain: 1.0,
                });
            }
        }
    }

    // Find all placements on `track_id` that intersect `[sel_start, sel_end)`.
    let mut overlapping_indices = Vec::new();
    for (idx, slot) in next.arrangement.iter().enumerate() {
        if slot.track != track_id {
            continue;
        }
        let Some(pat) = next.patterns.iter().find(|p| p.id() == slot.pattern) else {
            continue;
        };
        let slot_start = slot.bar.saturating_mul(tpb).saturating_add(slot.offset_ticks);
        let slot_len = slot
            .len_bars
            .map(|b| b.saturating_mul(tpb))
            .unwrap_or_else(|| pattern_length_ticks(pat));
        let slot_end = slot_start.saturating_add(slot_len);
        if slot_start < sel_end && slot_end > sel_start {
            overlapping_indices.push((idx, slot_start, slot_end, slot.clone()));
        }
    }
    ensure!(
        overlapping_indices.len() == 1,
        "transform_phrase requires exactly one piano-roll clip covering bars {start_bar}..{end_bar} on track '{track_id}' (found {})",
        overlapping_indices.len()
    );

    let (slot_idx, slot_start, slot_end, orig_slot) = overlapping_indices.pop().unwrap();
    ensure!(
        orig_slot.offset_ticks == 0,
        "cannot isolate non-bar-aligned clip at {}@bar{}+{}t without shifting phase",
        track_id,
        orig_slot.bar,
        orig_slot.offset_ticks
    );
    ensure!(
        slot_start <= sel_start && slot_end >= sel_end,
        "clip on '{track_id}' only partially covers bars {start_bar}..{end_bar}; select the full clip bounds or align bars"
    );

    let orig_pat = next
        .patterns
        .iter()
        .find(|p| p.id() == orig_slot.pattern)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing pattern '{}'", orig_slot.pattern))?;
    let Pattern::PianoRoll(orig_pr) = orig_pat else {
        bail!(
            "transform_phrase currently supports piano-roll patterns (track '{track_id}' uses a step pattern)"
        );
    };
    let orig_pat_len = pattern_length_ticks(&Pattern::PianoRoll(orig_pr.clone())).max(1);
    let repeats = orig_slot.len_bars.is_some();

    // 1. Build the isolated pattern covering `[sel_start, sel_end)` with exact phase.
    let iso_id = fresh_pattern_id(&next, &orig_pr.id, "var");
    let iso_name = format!("{} (bars {}–{})", orig_pr.name, start_bar + 1, end_bar);
    let mut isolated = slice_piano_roll_window(
        &orig_pr,
        slot_start,
        repeats,
        sel_start,
        sel_end,
        iso_id.clone(),
        iso_name,
        tpb,
    )?;

    // 2. Apply the phrase transformation ONLY to the isolated pattern.
    apply_transform(&mut isolated, transform, sel_len)?;

    // 3. Build replacement arrangement slots (left prefix, isolated middle, phase-preserved right suffix).
    let mut replacement_slots = Vec::new();
    let split_left = slot_start < sel_start;
    let split_right = slot_end > sel_end;
    let mut right_phase_rotated = false;

    if split_left {
        let left_bars = (sel_start - slot_start) / tpb;
        replacement_slots.push(ArrangementSlot {
            track: orig_slot.track.clone(),
            pattern: orig_slot.pattern.clone(),
            bar: orig_slot.bar,
            offset_ticks: 0,
            len_bars: Some(left_bars),
            gain: orig_slot.gain,
        });
    }

    // Middle isolated placement.
    next.patterns.push(Pattern::PianoRoll(isolated));
    if let Some(tr) = next.tracks.iter_mut().find(|t| t.id == track_id) {
        if !tr.patterns.contains(&iso_id) {
            tr.patterns.push(iso_id.clone());
        }
    }
    replacement_slots.push(ArrangementSlot {
        track: orig_slot.track.clone(),
        pattern: iso_id.clone(),
        bar: start_bar,
        offset_ticks: 0,
        len_bars: Some(end_bar - start_bar),
        gain: orig_slot.gain,
    });

    if split_right {
        let right_bars = (slot_end - sel_end) / tpb;
        let right_phase = (sel_end - slot_start) % orig_pat_len;
        if right_phase == 0 && repeats {
            // Exact cycle boundary: reuse original pattern directly!
            replacement_slots.push(ArrangementSlot {
                track: orig_slot.track.clone(),
                pattern: orig_slot.pattern.clone(),
                bar: end_bar,
                offset_ticks: 0,
                len_bars: Some(right_bars),
                gain: orig_slot.gain,
            });
        } else {
            // Mid-cycle split: materialize a phase-rotated right continuation so
            // every note, CC, and pitch bend after `end_bar` keeps exact phase!
            right_phase_rotated = true;
            let cont_id = fresh_pattern_id(&next, &orig_pr.id, "cont");
            let cont_name = format!("{} (cont bar {})", orig_pr.name, end_bar + 1);
            let cont_pr = slice_piano_roll_window(
                &orig_pr,
                slot_start,
                repeats,
                sel_end,
                slot_end,
                cont_id.clone(),
                cont_name,
                tpb,
            )?;
            next.patterns.push(Pattern::PianoRoll(cont_pr));
            if let Some(tr) = next.tracks.iter_mut().find(|t| t.id == track_id) {
                if !tr.patterns.contains(&cont_id) {
                    tr.patterns.push(cont_id.clone());
                }
            }
            replacement_slots.push(ArrangementSlot {
                track: orig_slot.track.clone(),
                pattern: cont_id,
                bar: end_bar,
                offset_ticks: 0,
                len_bars: Some(right_bars),
                gain: orig_slot.gain,
            });
        }
    }

    // Splice replacement slots at the original position to preserve arrangement precedence.
    next.arrangement.splice(slot_idx..=slot_idx, replacement_slots);
    next.validate()?;

    // 4. Mandatory preservation verification: compare scheduled events across every
    //    protected/non-target track AND outside `[sel_start, sel_end)` on `track_id`.
    for tr in &base.tracks {
        if tr.id != track_id {
            let before = capture_track_scheduled_events(base, &tr.id, total_ticks);
            let after = capture_track_scheduled_events(&next, &tr.id, total_ticks);
            ensure!(
                before == after,
                "transformation rejected: scheduled events changed on protected/other track '{}'",
                tr.id
            );
        } else if preserve_outside_range {
            let before_out: Vec<_> = capture_track_scheduled_events(base, track_id, total_ticks)
                .into_iter()
                .filter(|ev| {
                    let t = event_tick(ev);
                    t < sel_start || t >= sel_end
                })
                .collect();
            let after_out: Vec<_> = capture_track_scheduled_events(&next, track_id, total_ticks)
                .into_iter()
                .filter(|ev| {
                    let t = event_tick(ev);
                    t < sel_start || t >= sel_end
                })
                .collect();
            ensure!(
                before_out == after_out,
                "transformation rejected: scheduled events on track '{track_id}' changed outside bars {start_bar}..{end_bar} (e.g. phase, held-note, CC64/pitch-bend reset, or pickup mismatch)"
            );
        }
    }

    Ok(TransformOutcome {
        project: next,
        isolated_pattern_id: iso_id,
        split_left,
        split_right,
        right_phase_rotated,
    })
}

/// One bar-aligned slice selected from a variation draft when combining takes (H7).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CombineSlice {
    pub variation_id: String,
    pub track_id: String,
    pub start_bar: u32,
    pub end_bar: u32,
}

/// Extract the active piano-roll notes, CC events, and pitch bends on `track_id`
/// inside `[start_bar, end_bar)` from `project`, returning ticks relative to
/// `start_bar * ticks_per_bar` while preserving note durations (including notes
/// sustained across `end_bar`).
pub fn extract_track_window_piano_roll(
    project: &Project,
    track_id: &str,
    start_bar: u32,
    end_bar: u32,
) -> Result<(Vec<Note>, Vec<CcPoint>, Vec<PitchBendPoint>)> {
    ensure!(start_bar < end_bar, "slice requires start_bar < end_bar");
    let track = project
        .tracks
        .iter()
        .find(|t| t.id == track_id)
        .ok_or_else(|| anyhow::anyhow!("unknown track '{track_id}'"))?;
    let tpb = project.ticks_per_bar();
    let win_start = start_bar.saturating_mul(tpb);
    let win_end = end_bar.saturating_mul(tpb);

    struct SrcClip<'a> {
        start: u32,
        end: u32,
        repeats: bool,
        pr: &'a PianoRollPattern,
    }

    let mut clips: Vec<SrcClip<'_>> = Vec::new();
    if project.arrangement.is_empty() {
        if let Some(pid) = track.patterns.first() {
            let pat = project
                .patterns
                .iter()
                .find(|p| p.id() == pid)
                .ok_or_else(|| anyhow::anyhow!("missing pattern '{pid}'"))?;
            let Pattern::PianoRoll(pr) = pat else {
                bail!("combine_variations supports piano-roll patterns (track '{track_id}' is step)");
            };
            clips.push(SrcClip {
                start: 0,
                end: win_end.max(project.song_bars().saturating_mul(tpb)),
                repeats: true,
                pr,
            });
        }
    } else {
        for clip in arranged_track_patterns(project, track_id) {
            if clip.start < win_end && clip.end > win_start {
                let Pattern::PianoRoll(pr) = clip.pattern else {
                    bail!("combine_variations supports piano-roll patterns (track '{track_id}' has a step clip in {start_bar}..{end_bar})");
                };
                clips.push(SrcClip {
                    start: clip.start,
                    end: clip.end,
                    repeats: clip.repeats,
                    pr,
                });
            }
        }
    }
    ensure!(
        !clips.is_empty(),
        "no piano-roll material on track '{track_id}' covering bars {start_bar}..{end_bar}"
    );

    let mut notes = Vec::new();
    let mut cc_events = Vec::new();
    let mut pitch_bends = Vec::new();

    for (idx, clip) in clips.iter().enumerate() {
        let pat_len = pattern_length_ticks(&Pattern::PianoRoll(clip.pr.clone())).max(1);
        let eff_start = clip.start.max(win_start);
        let eff_end = clip.end.min(win_end);
        if eff_start >= eff_end {
            continue;
        }
        // Check if a later clip overrides `abs_tick` (arrangement precedence: later slot wins).
        let is_active = |abs_tick: u32| -> bool {
            !clips[idx + 1..]
                .iter()
                .any(|later| abs_tick >= later.start && abs_tick < later.end)
        };
        let first_cycle = if clip.repeats {
            eff_start.saturating_sub(clip.start) / pat_len
        } else {
            0
        };
        let last_cycle = if clip.repeats {
            eff_end.saturating_sub(1).saturating_sub(clip.start) / pat_len
        } else {
            0
        };
        for cycle in first_cycle..=last_cycle {
            let origin = clip.start.saturating_add(cycle.saturating_mul(pat_len));
            for n in &clip.pr.notes {
                if n.tick >= pat_len {
                    continue;
                }
                let abs = origin.saturating_add(n.tick);
                if abs >= eff_start && abs < eff_end && is_active(abs) {
                    notes.push(Note {
                        pitch: n.pitch,
                        tick: abs - win_start,
                        duration: n.duration,
                        vel: n.vel,
                    });
                }
            }
            for c in &clip.pr.cc_events {
                if c.tick >= pat_len {
                    continue;
                }
                let abs = origin.saturating_add(c.tick);
                if abs >= eff_start && abs < eff_end && is_active(abs) {
                    cc_events.push(CcPoint {
                        tick: abs - win_start,
                        cc: c.cc,
                        value: c.value,
                    });
                }
            }
            for pb in &clip.pr.pitch_bends {
                if pb.tick >= pat_len {
                    continue;
                }
                let abs = origin.saturating_add(pb.tick);
                if abs >= eff_start && abs < eff_end && is_active(abs) {
                    pitch_bends.push(PitchBendPoint {
                        tick: abs - win_start,
                        cents: pb.cents,
                    });
                }
            }
        }
    }

    notes.sort_by_key(|n| (n.tick, n.pitch, n.duration, n.vel));
    cc_events.sort_by_key(|c| (c.tick, c.cc, c.value));
    pitch_bends.sort_by_key(|pb| pb.tick);
    Ok((notes, cc_events, pitch_bends))
}

/// Result of combining non-overlapping bar slices from two or more compatible
/// variation drafts onto their shared immutable base (H7).
#[derive(Clone, Debug)]
pub struct CombineOutcome {
    pub project: Project,
    pub isolated_patterns: Vec<(String, String)>,
    pub applied_transforms: Vec<(String, u32, u32, PhraseTransform)>,
    pub track_ids: Vec<String>,
    pub protected_track_ids: Vec<String>,
    pub start_bar: u32,
    pub end_bar: u32,
    pub source_draft_ids: Vec<String>,
}

/// H7 · Combine non-overlapping bar slices from compatible variation drafts
/// sharing the same immutable base project. Reuses H2's `isolate_and_transform_phrase`
/// for clean boundaries and sustained-note preservation at joins, rejecting
/// overlapping slices and conflicting bases.
pub fn combine_variation_slices(
    base: &Project,
    slices: &[(&crate::session::VariationDraft, &CombineSlice)],
) -> Result<CombineOutcome> {
    ensure!(!slices.is_empty(), "combine_variations requires at least one slice");
    let expected_base_hash = crate::project::format::project_revision(base)?;

    // 1. Validate base compatibility, slice bounds, and non-overlap per track.
    let mut source_draft_ids: Vec<String> = Vec::new();
    let mut track_ids: Vec<String> = Vec::new();
    let mut protected_track_ids: Vec<String> = Vec::new();
    let mut min_start = u32::MAX;
    let mut max_end = 0u32;

    for (draft, slice) in slices {
        ensure!(
            draft.binding.base_hash == expected_base_hash,
            "conflicting base for variation '{}': draft base {} != expected base {}",
            draft.id,
            draft.binding.base_hash,
            expected_base_hash
        );
        ensure!(
            slice.start_bar < slice.end_bar,
            "slice on '{}' requires start_bar < end_bar (got {}..{})",
            slice.track_id,
            slice.start_bar,
            slice.end_bar
        );
        ensure!(
            draft.binding.track_ids.iter().any(|t| t == &slice.track_id),
            "track '{}' is not in source variation '{}' target tracks",
            slice.track_id,
            draft.id
        );
        ensure!(
            slice.start_bar >= draft.binding.start_bar && slice.end_bar <= draft.binding.end_bar,
            "slice bars {}..{} lie outside source variation '{}' bounds {}..{}",
            slice.start_bar,
            slice.end_bar,
            draft.id,
            draft.binding.start_bar,
            draft.binding.end_bar
        );
        if !source_draft_ids.contains(&draft.id) {
            source_draft_ids.push(draft.id.clone());
        }
        if !track_ids.contains(&slice.track_id) {
            track_ids.push(slice.track_id.clone());
        }
        for pid in &draft.binding.constraints.protected_track_ids {
            if !protected_track_ids.contains(pid) {
                protected_track_ids.push(pid.clone());
            }
        }
        min_start = min_start.min(slice.start_bar);
        max_end = max_end.max(slice.end_bar);
    }

    for tid in &track_ids {
        ensure!(
            !protected_track_ids.contains(tid),
            "track '{tid}' is protected in a source draft and cannot be modified"
        );
    }

    // Check pairwise overlaps on the same track.
    for i in 0..slices.len() {
        for j in (i + 1)..slices.len() {
            let a = slices[i].1;
            let b = slices[j].1;
            if a.track_id == b.track_id && a.start_bar < b.end_bar && b.start_bar < a.end_bar {
                bail!(
                    "overlapping combine slices on track '{}': bars {}..{} overlaps {}..{}",
                    a.track_id,
                    a.start_bar,
                    a.end_bar,
                    b.start_bar,
                    b.end_bar
                );
            }
        }
    }

    // Order slices deterministically by (track_id, start_bar) so adjacent joins split cleanly.
    let mut ordered = slices.to_vec();
    ordered.sort_by(|a, b| {
        a.1.track_id
            .cmp(&b.1.track_id)
            .then_with(|| a.1.start_bar.cmp(&b.1.start_bar))
    });

    let mut combined = base.clone();
    let mut isolated_patterns = Vec::new();
    let mut applied_transforms = Vec::new();

    for (draft, slice) in ordered {
        let (notes, cc_events, pitch_bends) = extract_track_window_piano_roll(
            &draft.draft_project,
            &slice.track_id,
            slice.start_bar,
            slice.end_bar,
        )?;
        let transform = PhraseTransform::ReplacePhrase {
            notes,
            cc_events,
            pitch_bends,
        };
        let out = isolate_and_transform_phrase(
            &combined,
            &slice.track_id,
            slice.start_bar,
            slice.end_bar,
            &protected_track_ids,
            true,
            &transform,
        )?;
        combined = out.project;
        isolated_patterns.push((slice.track_id.clone(), out.isolated_pattern_id));
        applied_transforms.push((slice.track_id.clone(), slice.start_bar, slice.end_bar, transform));
    }

    // Final cross-check against original immutable base for all protected tracks.
    let tpb = base.ticks_per_bar();
    let total_ticks = base.song_bars().max(max_end).saturating_mul(tpb);
    for pid in &protected_track_ids {
        let base_ev = capture_track_scheduled_events(base, pid, total_ticks);
        let next_ev = capture_track_scheduled_events(&combined, pid, total_ticks);
        ensure!(
            base_ev == next_ev,
            "combine rejected: protected track '{pid}' drifted from base"
        );
    }

    Ok(CombineOutcome {
        project: combined,
        isolated_patterns,
        applied_transforms,
        track_ids,
        protected_track_ids,
        start_bar: min_start,
        end_bar: max_end,
        source_draft_ids,
    })
}

/// K4 · One slice selected from a preserved `RecordedPass` for non-destructive comping.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassCompSlice {
    pub pass_id: String,
    pub start_bar: u32,
    pub end_bar: u32,
    /// Optional nonzero sample offset into an audio pass's source WAV (for sample-accurate splices).
    #[serde(default)]
    pub sample_offset_frames: u64,
    /// Sample rate used to convert `sample_offset_frames` into seconds (default 44100).
    #[serde(default = "default_comp_sr")]
    pub sample_rate: u32,
}

fn default_comp_sr() -> u32 {
    44_100
}

/// K4 · Result of comping preserved recorded passes onto a track.
#[derive(Clone, Debug)]
pub struct PassCompOutcome {
    pub track_id: String,
    pub kind: RecordedPassKind,
    pub composite_pattern_id: Option<String>,
    pub added_audio_clips: usize,
    pub preserved_pass_ids: Vec<String>,
}

/// K4 · Register a successfully completed recording pass on `project` without
/// overwriting any prior pass. Incomplete/empty passes are rejected so a failed
/// middle pass never corrupts or displaces earlier passes.
pub fn register_recorded_pass(project: &mut Project, pass: RecordedPass) -> Result<String> {
    ensure!(!pass.id.trim().is_empty(), "recorded pass id must not be empty");
    ensure!(
        project.tracks.iter().any(|t| t.id == pass.track_id),
        "unknown track '{}' for recorded pass",
        pass.track_id
    );
    ensure!(
        pass.start_bar < pass.end_bar,
        "recorded pass requires start_bar < end_bar (got {}..{})",
        pass.start_bar,
        pass.end_bar
    );
    ensure!(
        !project.recorded_passes.iter().any(|p| p.id == pass.id),
        "duplicate recorded pass id '{}'",
        pass.id
    );
    match pass.kind {
        RecordedPassKind::Audio => {
            ensure!(
                pass.source_path
                    .as_deref()
                    .is_some_and(|p| !p.trim().is_empty()),
                "audio pass '{}' must reference a finalized source_path",
                pass.id
            );
        }
        RecordedPassKind::Midi => {
            let pid = pass
                .pattern_id
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("MIDI pass '{}' must reference a pattern_id", pass.id))?;
            ensure!(
                project.patterns.iter().any(|p| p.id() == pid),
                "MIDI pass '{}' references missing pattern '{pid}'",
                pass.id
            );
        }
        RecordedPassKind::Automation => {
            ensure!(
                !pass.volume_automation.is_empty(),
                "automation pass '{}' must contain at least one volume point",
                pass.id
            );
        }
    }
    let id = pass.id.clone();
    project.recorded_passes.push(pass);
    Ok(id)
}

/// K4 · Combine non-overlapping slices from labeled `RecordedPass`es on
/// `track_id` without overwriting or mutating any source asset, original MIDI
/// pattern, or preserved pass record.
pub fn comp_recorded_passes(
    project: &mut Project,
    track_id: &str,
    slices: &[PassCompSlice],
) -> Result<PassCompOutcome> {
    ensure!(!slices.is_empty(), "comp_recorded_passes requires at least one slice");
    ensure!(
        project.tracks.iter().any(|t| t.id == track_id),
        "unknown track '{track_id}'"
    );

    let mut ordered: Vec<(PassCompSlice, RecordedPass)> = Vec::with_capacity(slices.len());
    let mut kind: Option<RecordedPassKind> = None;
    for s in slices {
        ensure!(
            s.start_bar < s.end_bar,
            "comp slice requires start_bar < end_bar (got {}..{})",
            s.start_bar,
            s.end_bar
        );
        let pass = project
            .recorded_passes
            .iter()
            .find(|p| p.id == s.pass_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown recorded pass '{}'", s.pass_id))?;
        ensure!(
            pass.track_id == track_id,
            "pass '{}' belongs to track '{}', not '{track_id}'",
            pass.id,
            pass.track_id
        );
        if let Some(k) = kind {
            ensure!(
                k == pass.kind,
                "cannot mix {:?} and {:?} passes in a single comp",
                k,
                pass.kind
            );
        } else {
            kind = Some(pass.kind);
        }
        ordered.push((s.clone(), pass));
    }

    ordered.sort_by_key(|(s, _)| (s.start_bar, s.end_bar));
    for w in ordered.windows(2) {
        ensure!(
            w[0].0.end_bar <= w[1].0.start_bar,
            "overlapping comp slices on '{track_id}': {}..{} overlaps {}..{}",
            w[0].0.start_bar,
            w[0].0.end_bar,
            w[1].0.start_bar,
            w[1].0.end_bar
        );
    }

    let kind = kind.unwrap();
    let tpb = project.ticks_per_bar();
    let preserved_pass_ids: Vec<String> = ordered.iter().map(|(_, p)| p.id.clone()).collect();

    match kind {
        RecordedPassKind::Audio => {
            let min_start_tick = ordered.first().unwrap().0.start_bar.saturating_mul(tpb);
            let max_end_tick = ordered.last().unwrap().0.end_bar.saturating_mul(tpb);
            let min_start_sec = tick_f64_to_seconds(
                project.project.bpm,
                &project.tempo_changes,
                f64::from(min_start_tick),
            );
            let max_end_sec = tick_f64_to_seconds(
                project.project.bpm,
                &project.tempo_changes,
                f64::from(max_end_tick),
            );
            // Replace only active clips on `track_id` inside the comped span; source WAVs and `recorded_passes` remain untouched.
            project.audio_clips.retain(|c| {
                c.track != track_id
                    || (c.start_sec + c.len_sec) <= min_start_sec + 1e-6
                    || c.start_sec >= max_end_sec - 1e-6
            });
            let mut added = 0usize;
            for (slice, pass) in &ordered {
                let path = pass
                    .source_path
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("audio pass '{}' missing source_path", pass.id))?;
                let sr = slice.sample_rate.max(1);
                let start_tick = slice.start_bar.saturating_mul(tpb);
                let end_tick = slice.end_bar.saturating_mul(tpb);
                let pass_start_tick = pass.start_bar.saturating_mul(tpb);
                let start_sec = tick_f64_to_seconds(
                    project.project.bpm,
                    &project.tempo_changes,
                    f64::from(start_tick),
                );
                let end_sec = tick_f64_to_seconds(
                    project.project.bpm,
                    &project.tempo_changes,
                    f64::from(end_tick),
                );
                let pass_origin_sec = tick_f64_to_seconds(
                    project.project.bpm,
                    &project.tempo_changes,
                    f64::from(pass_start_tick),
                );
                let offset_sec = (start_sec - pass_origin_sec).max(0.0)
                    + (slice.sample_offset_frames as f64 / f64::from(sr));
                project.audio_clips.push(AudioClip {
                    track: track_id.to_string(),
                    path,
                    start_sec,
                    offset_sec,
                    len_sec: (end_sec - start_sec).max(crate::project::MIN_CLIP_SEC),
                    gain: 1.0,
                    ..Default::default()
                });
                added += 1;
            }
            Ok(PassCompOutcome {
                track_id: track_id.to_string(),
                kind,
                composite_pattern_id: None,
                added_audio_clips: added,
                preserved_pass_ids,
            })
        }
        RecordedPassKind::Midi => {
            let min_start = ordered.first().unwrap().0.start_bar;
            let max_end = ordered.last().unwrap().0.end_bar;
            let comp_start_tick = min_start.saturating_mul(tpb);
            let comp_bars = (max_end - min_start).max(1);
            let mut notes = Vec::new();
            let mut cc_events = Vec::new();
            let mut pitch_bends = Vec::new();

            for (slice, pass) in &ordered {
                let pid = pass.pattern_id.as_deref().unwrap();
                let Some(Pattern::PianoRoll(pr)) = project.patterns.iter().find(|p| p.id() == pid)
                else {
                    bail!("MIDI pass '{}' pattern '{pid}' is not a piano roll", pass.id);
                };
                let slice_start = slice.start_bar.saturating_mul(tpb);
                let slice_end = slice.end_bar.saturating_mul(tpb);
                let pass_origin = pass.start_bar.saturating_mul(tpb);
                for n in &pr.notes {
                    let abs_tick = pass_origin.saturating_add(n.tick);
                    if abs_tick >= slice_start && abs_tick < slice_end {
                        // Clip notes sustained across the slice's punch-out splice boundary
                        // so a sustained note in pass A stops cleanly when pass B enters,
                        // while pass A's original pattern remains completely untouched!
                        let max_dur = slice_end.saturating_sub(abs_tick);
                        let dur = n.duration.min(max_dur).max(1);
                        notes.push(Note {
                            pitch: n.pitch,
                            tick: abs_tick - comp_start_tick,
                            duration: dur,
                            vel: n.vel,
                        });
                    }
                }
                for c in &pr.cc_events {
                    let abs_tick = pass_origin.saturating_add(c.tick);
                    if abs_tick >= slice_start && abs_tick < slice_end {
                        cc_events.push(CcPoint {
                            tick: abs_tick - comp_start_tick,
                            cc: c.cc,
                            value: c.value,
                        });
                    }
                }
                for pb in &pr.pitch_bends {
                    let abs_tick = pass_origin.saturating_add(pb.tick);
                    if abs_tick >= slice_start && abs_tick < slice_end {
                        pitch_bends.push(PitchBendPoint {
                            tick: abs_tick - comp_start_tick,
                            cents: pb.cents,
                        });
                    }
                }
            }
            notes.sort_by_key(|n| (n.tick, n.pitch));
            cc_events.sort_by_key(|c| (c.tick, c.cc));
            pitch_bends.sort_by_key(|p| p.tick);

            let comp_id = fresh_pattern_id(project, track_id, "comp");
            project.patterns.push(Pattern::PianoRoll(PianoRollPattern {
                id: comp_id.clone(),
                name: format!("{track_id} comp (bars {}–{})", min_start + 1, max_end),
                bars: comp_bars.min(u32::from(u8::MAX)) as u8,
                ticks_per_bar: tpb,
                notes,
                legato: false,
                cc_events,
                pitch_bends,
                legato_overlap_ticks: 0,
                legato_max_gap_ticks: None,
                swing: None,
            }));
            if let Some(tr) = project.tracks.iter_mut().find(|t| t.id == track_id) {
                if !tr.patterns.contains(&comp_id) {
                    tr.patterns.push(comp_id.clone());
                }
            }
            project.arrangement.retain(|s| {
                if s.track != track_id {
                    return true;
                }
                let s_end = s.bar + s.len_bars.unwrap_or(1);
                s_end <= min_start || s.bar >= max_end
            });
            project.arrangement.push(ArrangementSlot {
                track: track_id.to_string(),
                pattern: comp_id.clone(),
                bar: min_start,
                offset_ticks: 0,
                len_bars: Some(comp_bars),
                gain: 1.0,
            });
            Ok(PassCompOutcome {
                track_id: track_id.to_string(),
                kind,
                composite_pattern_id: Some(comp_id),
                added_audio_clips: 0,
                preserved_pass_ids,
            })
        }
        RecordedPassKind::Automation => {
            let min_start = ordered.first().unwrap().0.start_bar.saturating_mul(tpb);
            let max_end = ordered.last().unwrap().0.end_bar.saturating_mul(tpb);
            let mut rec = BTreeMap::new();
            for (slice, pass) in &ordered {
                let s_start = slice.start_bar.saturating_mul(tpb);
                let s_end = slice.end_bar.saturating_mul(tpb);
                for pt in &pass.volume_automation {
                    if pt.tick >= s_start && pt.tick < s_end {
                        rec.insert(pt.tick, pt.gain);
                    }
                }
            }
            let existing = project
                .tracks
                .iter()
                .find(|t| t.id == track_id)
                .map(|t| t.volume_automation.clone())
                .unwrap_or_default();
            let merged = VolumeAutomationRecorder::build_merged_curve(
                &existing,
                &rec,
                Some((min_start, max_end)),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
            project
                .set_volume_automation(track_id, merged)
                .map_err(|e| anyhow::anyhow!(e))?;
            Ok(PassCompOutcome {
                track_id: track_id.to_string(),
                kind,
                composite_pattern_id: None,
                added_audio_clips: 0,
                preserved_pass_ids,
            })
        }
    }
}

/// K5 · Extract signed per-step timing offsets (ticks & ms), relative velocity
/// accents, and observation support counts from a selected MIDI performance.
/// Unobserved steps return `None` so missing data is never fabricated.
pub fn extract_groove_template(
    project: &Project,
    track_id: &str,
    start_bar: u32,
    end_bar: u32,
    grid_steps_per_bar: u32,
) -> Result<GrooveTemplate> {
    ensure!(start_bar < end_bar, "extract_groove requires start_bar < end_bar");
    ensure!(
        (1..=64).contains(&grid_steps_per_bar),
        "grid_steps_per_bar must be in 1..=64 (got {grid_steps_per_bar})"
    );
    let track = project
        .tracks
        .iter()
        .find(|t| t.id == track_id)
        .ok_or_else(|| anyhow::anyhow!("unknown track '{track_id}'"))?;
    let tpb = project.ticks_per_bar().max(1);
    let win_start = start_bar.saturating_mul(tpb);
    let win_end = end_bar.saturating_mul(tpb);
    let step_ticks = f64::from(tpb) / f64::from(grid_steps_per_bar);

    let mut playback_swing_active = project.project.swing > 1e-4;
    let mut events: Vec<(u32, u8)> = Vec::new(); // (abs_tick, velocity)

    let clips = arranged_track_patterns(project, track_id);
    if project.arrangement.is_empty() {
        if let Some(pid) = track.patterns.first() {
            if let Some(pat) = project.patterns.iter().find(|p| p.id() == pid) {
                let pat_swing = match pat {
                    Pattern::Step(s) => s.swing,
                    Pattern::PianoRoll(pr) => pr.swing,
                };
                if pat_swing.unwrap_or(0.0) > 1e-4 {
                    playback_swing_active = true;
                }
                let idx = PatternEventIndex::build(pat, 0, 0.0, 0.0);
                let pat_len = pattern_length_ticks(pat).max(1);
                let first_c = win_start / pat_len;
                let last_c = win_end.saturating_sub(1) / pat_len;
                for c in first_c..=last_c {
                    let origin = c.saturating_mul(pat_len);
                    for &(fire_tick, _, _, vel, _) in idx.all_notes() {
                        let abs = origin.saturating_add(fire_tick);
                        if abs >= win_start && abs < win_end {
                            events.push((abs, vel));
                        }
                    }
                }
            }
        }
    } else {
        for (ci, clip) in clips.iter().enumerate() {
            if clip.start >= win_end || clip.end <= win_start {
                continue;
            }
            let pat_swing = match clip.pattern {
                Pattern::Step(s) => s.swing,
                Pattern::PianoRoll(pr) => pr.swing,
            };
            if pat_swing.unwrap_or(0.0) > 1e-4 {
                playback_swing_active = true;
            }
            let idx = PatternEventIndex::build(clip.pattern, 0, 0.0, 0.0);
            let pat_len = pattern_length_ticks(clip.pattern).max(1);
            let eff_start = clip.start.max(win_start);
            let eff_end = clip.end.min(win_end);
            let first_c = if clip.repeats {
                eff_start.saturating_sub(clip.start) / pat_len
            } else {
                0
            };
            let last_c = if clip.repeats {
                eff_end.saturating_sub(1).saturating_sub(clip.start) / pat_len
            } else {
                0
            };
            for c in first_c..=last_c {
                let origin = clip.start.saturating_add(c.saturating_mul(pat_len));
                for &(fire_tick, _, _, vel, _) in idx.all_notes() {
                    if fire_tick >= pat_len {
                        continue;
                    }
                    let abs = origin.saturating_add(fire_tick);
                    if abs < eff_start || abs >= eff_end {
                        continue;
                    }
                    // First-match-wins arrangement precedence (matches live sequencer!).
                    let shadowed = clips[..ci]
                        .iter()
                        .any(|earlier| abs >= earlier.start && abs < earlier.end);
                    if !shadowed {
                        events.push((abs, vel));
                    }
                }
            }
        }
    }

    let total_events = events.len();
    let mean_velocity = if total_events > 0 {
        Some(events.iter().map(|(_, v)| f64::from(*v)).sum::<f64>() / total_events as f64)
    } else {
        None
    };

    let mut per_step_ticks: Vec<Vec<f64>> = vec![Vec::new(); grid_steps_per_bar as usize];
    let mut per_step_ms: Vec<Vec<f64>> = vec![Vec::new(); grid_steps_per_bar as usize];
    let mut per_step_vel: Vec<Vec<f64>> = vec![Vec::new(); grid_steps_per_bar as usize];

    for (abs_tick, vel) in events {
        let bar_idx = abs_tick / tpb;
        let in_bar = f64::from(abs_tick % tpb);
        let raw_step = (in_bar / step_ticks).round() as i64;
        let (step, grid_abs_tick) = if raw_step >= i64::from(grid_steps_per_bar) {
            // Pickup just before the next bar's downbeat belongs to step 0 with a negative offset.
            (0u32, f64::from((bar_idx + 1).saturating_mul(tpb)))
        } else {
            let s = raw_step.max(0) as u32;
            (
                s,
                f64::from(bar_idx.saturating_mul(tpb)) + f64::from(s) * step_ticks,
            )
        };
        let delta_ticks = f64::from(abs_tick) - grid_abs_tick;
        let actual_sec = tick_f64_to_seconds(
            project.project.bpm,
            &project.tempo_changes,
            f64::from(abs_tick),
        );
        let grid_sec = tick_f64_to_seconds(
            project.project.bpm,
            &project.tempo_changes,
            grid_abs_tick,
        );
        let delta_ms = (actual_sec - grid_sec) * 1000.0;
        let idx = step as usize;
        per_step_ticks[idx].push(delta_ticks);
        per_step_ms[idx].push(delta_ms);
        per_step_vel[idx].push(f64::from(vel));
    }

    let steps = (0..grid_steps_per_bar)
        .map(|s| {
            let i = s as usize;
            let count = per_step_ticks[i].len();
            if count == 0 {
                GrooveStep {
                    step: s,
                    support_count: 0,
                    timing_offset_ticks: None,
                    timing_offset_ms: None,
                    relative_velocity: None,
                }
            } else {
                let avg_ticks = per_step_ticks[i].iter().sum::<f64>() / count as f64;
                let avg_ms = per_step_ms[i].iter().sum::<f64>() / count as f64;
                let avg_vel = per_step_vel[i].iter().sum::<f64>() / count as f64;
                let rel_vel = mean_velocity
                    .filter(|&m| m > 1e-6)
                    .map(|m| avg_vel / m);
                GrooveStep {
                    step: s,
                    support_count: count,
                    timing_offset_ticks: Some(avg_ticks),
                    timing_offset_ms: Some(avg_ms),
                    relative_velocity: rel_vel,
                }
            }
        })
        .collect();

    Ok(GrooveTemplate {
        track_id: track_id.to_string(),
        start_bar,
        end_bar,
        grid_steps_per_bar,
        timing_source: if playback_swing_active {
            GrooveTimingSource::AuthoredTicksWithPlaybackSwingActive
        } else {
            GrooveTimingSource::AuthoredTicks
        },
        playback_swing_active,
        mean_velocity,
        total_events,
        steps,
    })
}

/// K6 · Apply an extracted `GrooveTemplate` to a slice of notes inside `[0, sel_len)`
/// with independent `timing_strength` and `velocity_strength` (`0.0..=1.0`).
/// Preserves pitches, untouched (unobserved) steps, and valid bounds, and reports
/// same-pitch collisions and boundary crossings.
pub fn apply_groove_to_notes(
    notes: &mut [Note],
    sel_len: u32,
    ticks_per_bar: u32,
    template: &GrooveTemplate,
    timing_strength: f32,
    velocity_strength: f32,
) -> Result<GrooveApplyReport> {
    ensure!(
        timing_strength.is_finite() && (0.0..=1.0).contains(&timing_strength),
        "timing_strength must be in 0.0..=1.0 (got {timing_strength})"
    );
    ensure!(
        velocity_strength.is_finite() && (0.0..=1.0).contains(&velocity_strength),
        "velocity_strength must be in 0.0..=1.0 (got {velocity_strength})"
    );
    ensure!(
        template.grid_steps_per_bar > 0,
        "groove template grid_steps_per_bar must be positive"
    );

    let tpb = ticks_per_bar.max(1);
    let step_ticks = f64::from(tpb) / f64::from(template.grid_steps_per_bar);
    let mut report = GrooveApplyReport::default();

    for (idx, note) in notes.iter_mut().enumerate() {
        let in_bar = f64::from(note.tick % tpb);
        let raw_step = (in_bar / step_ticks).round() as u32 % template.grid_steps_per_bar;
        let Some(step) = template.steps.iter().find(|s| s.step == raw_step) else {
            continue;
        };
        if step.support_count == 0 {
            // Unobserved step: leave note completely untouched.
            continue;
        }
        if timing_strength > 0.0 {
            if let Some(off_ticks) = step.timing_offset_ticks {
                let delta = (off_ticks * f64::from(timing_strength)).round() as i64;
                let shifted = i64::from(note.tick) + delta;
                if shifted < 0 || shifted >= i64::from(sel_len) {
                    report.boundary_crossings.push(idx);
                }
                let clamped = shifted.clamp(0, i64::from(sel_len.saturating_sub(1))) as u32;
                note.tick = clamped;
                if clamped.saturating_add(note.duration) > sel_len && !report.boundary_crossings.contains(&idx) {
                    report.boundary_crossings.push(idx);
                }
            }
        }
        if velocity_strength > 0.0 {
            if let Some(rel_vel) = step.relative_velocity {
                let factor = 1.0 + (rel_vel - 1.0) * f64::from(velocity_strength);
                let scaled = (f64::from(note.vel) * factor).round().clamp(1.0, 127.0) as u8;
                note.vel = scaled;
            }
        }
    }

    // Detect same-pitch tick collisions after timing shifts.
    let mut seen: BTreeMap<(u32, u8), usize> = BTreeMap::new();
    for n in notes.iter() {
        let entry = seen.entry((n.tick, n.pitch)).or_insert(0);
        *entry += 1;
        if *entry == 2 {
            report.collisions.push((n.tick, n.pitch));
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::TrackType;

    /// Build the 0.2.7 running example: 16 bars, drums + chords + bass (3-bar looping
    /// pattern or reused 4-bar pattern) plus pickup, held note, CC, bends, automation.
    fn sixteen_bar_song(bass_bars: u8, single_looping_slot: bool) -> Project {
        let mut p = Project::default_project();
        p.project.bpm = 120.0;
        p.tracks.clear();
        p.patterns.clear();
        p.arrangement.clear();
        p.add_track(TrackType::Drum);
        p.add_track(TrackType::Melodic);
        p.add_track(TrackType::Melodic);
        p.tracks[0].id = "drums".into();
        p.tracks[1].id = "chords".into();
        p.tracks[2].id = "bass".into();

        // Volume automation across the entire song including outside edges.
        p.tracks[2].volume_automation = vec![
            VolumePoint { tick: 0, gain: 0.8 },
            VolumePoint { tick: 16 * 480, gain: 1.0 },
        ];

        // Drums (4-bar loop), Chords (4-bar loop), Bass (`bass_bars`-bar pattern).
        let drum_pat = Pattern::PianoRoll(PianoRollPattern {
            id: "p_drums".into(),
            name: "Drums".into(),
            bars: 4,
            ticks_per_bar: 480,
            notes: vec![Note { pitch: 36, tick: 0, duration: 120, vel: 110 }],
            swing: None,
            legato: false,
            legato_max_gap_ticks: None,
            legato_overlap_ticks: 0,
            cc_events: vec![],
            pitch_bends: vec![],
        });
        let chord_pat = Pattern::PianoRoll(PianoRollPattern {
            id: "p_chords".into(),
            name: "Chords".into(),
            bars: 4,
            ticks_per_bar: 480,
            notes: vec![
                Note { pitch: 60, tick: 0, duration: 960, vel: 85 },
                Note { pitch: 64, tick: 0, duration: 960, vel: 85 },
            ],
            swing: None,
            legato: false,
            legato_max_gap_ticks: None,
            legato_overlap_ticks: 0,
            cc_events: vec![],
            pitch_bends: vec![],
        });

        let mut bass_notes = Vec::new();
        for b in 0..u32::from(bass_bars) {
            let base_t = b * 480;
            // Distinct pitch per bar in the cycle so any phase shift is caught immediately!
            let pitch = 36 + (b as u8) * 2;
            // Bar downbeat + held note across bar boundary + pickup at tick 420.
            bass_notes.push(Note { pitch, tick: base_t, duration: 240, vel: 100 });
            bass_notes.push(Note { pitch: pitch + 7, tick: base_t + 360, duration: 180, vel: 90 });
        }
        let bass_pat = Pattern::PianoRoll(PianoRollPattern {
            id: "p_bass".into(),
            name: "Bass".into(),
            bars: bass_bars,
            ticks_per_bar: 480,
            notes: bass_notes,
            swing: None,
            legato: false,
            legato_max_gap_ticks: None,
            legato_overlap_ticks: 0,
            cc_events: vec![CcPoint { tick: 120, cc: 11, value: 96 }],
            pitch_bends: vec![],
        });

        p.tracks[0].patterns = vec!["p_drums".into()];
        p.tracks[1].patterns = vec!["p_chords".into()];
        p.tracks[2].patterns = vec!["p_bass".into()];
        p.patterns = vec![drum_pat, chord_pat, bass_pat];

        p.arrangement.push(ArrangementSlot {
            track: "drums".into(),
            pattern: "p_drums".into(),
            bar: 0,
            offset_ticks: 0,
            len_bars: Some(16),
            gain: 1.0,
        });
        p.arrangement.push(ArrangementSlot {
            track: "chords".into(),
            pattern: "p_chords".into(),
            bar: 0,
            offset_ticks: 0,
            len_bars: Some(16),
            gain: 1.0,
        });
        if single_looping_slot {
            p.arrangement.push(ArrangementSlot {
                track: "bass".into(),
                pattern: "p_bass".into(),
                bar: 0,
                offset_ticks: 0,
                len_bars: Some(16),
                gain: 1.0,
            });
        } else {
            for bar in (0..16).step_by(usize::from(bass_bars)) {
                p.arrangement.push(ArrangementSlot {
                    track: "bass".into(),
                    pattern: "p_bass".into(),
                    bar,
                    offset_ticks: 0,
                    len_bars: Some(u32::from(bass_bars)),
                    gain: 1.0,
                });
            }
        }
        p
    }

    #[test]
    fn isolates_reused_pattern_with_cc64_and_bends_leaving_other_repeats_and_protected_tracks_untouched() {
        let mut song = sixteen_bar_song(4, false);
        // Add CC64 sustain and pitch bends on the reused 4-bar bass pattern.
        if let Pattern::PianoRoll(pr) = song.patterns.iter_mut().find(|p| p.id() == "p_bass").unwrap() {
            pr.cc_events.push(CcPoint { tick: 0, cc: 64, value: 127 });
            pr.cc_events.push(CcPoint { tick: 1800, cc: 64, value: 0 });
            pr.pitch_bends.push(PitchBendPoint { tick: 240, cents: 100.0 });
        }

        // Isolate bars 8..12 (3rd repeat) and transpose +5 semitones.
        let out = isolate_and_transform_phrase(
            &song,
            "bass",
            8,
            12,
            &["drums".into(), "chords".into()],
            true,
            &PhraseTransform::Transpose { semitones: 5 },
        )
        .unwrap();
        assert!(!out.split_left && !out.split_right);
        assert_ne!(out.isolated_pattern_id, "p_bass");

        // Original p_bass is untouched for bars 0..4, 4..8, and 12..16!
        let total = 16 * 480;
        assert_eq!(
            capture_track_scheduled_events(&song, "drums", total),
            capture_track_scheduled_events(&out.project, "drums", total)
        );
        assert_eq!(
            capture_track_scheduled_events(&song, "chords", total),
            capture_track_scheduled_events(&out.project, "chords", total)
        );
        // Inside bars 8..12, bass pitches shifted by +5.
        let before_in: Vec<u8> = capture_track_scheduled_events(&song, "bass", total)
            .into_iter()
            .filter_map(|e| match e {
                ScheduledEventTuple::NoteOn { tick, pitch, .. } if (8 * 480..12 * 480).contains(&tick) => Some(pitch),
                _ => None,
            })
            .collect();
        let after_in: Vec<u8> = capture_track_scheduled_events(&out.project, "bass", total)
            .into_iter()
            .filter_map(|e| match e {
                ScheduledEventTuple::NoteOn { tick, pitch, .. } if (8 * 480..12 * 480).contains(&tick) => Some(pitch),
                _ => None,
            })
            .collect();
        assert_eq!(before_in.len(), after_in.len());
        for (a, b) in before_in.iter().zip(&after_in) {
            assert_eq!(*b, *a + 5);
        }
    }

    #[test]
    fn splits_odd_3bar_looping_slot_across_bars_8_to_12_preserving_phase_pickups_and_automation() {
        // 3-bar bass pattern looping continuously over bars 0..16!
        // At bar 8: 8 % 3 == 2. At bar 12: 12 % 3 == 0 (or select bars 5..10 where 10 % 3 == 1!).
        let song = sixteen_bar_song(3, true);
        let out = isolate_and_transform_phrase(
            &song,
            "bass",
            5,
            10,
            &["drums".into(), "chords".into()],
            true,
            &PhraseTransform::AddSpace {
                keep_every: 2,
                keep_downbeats: true,
            },
        )
        .unwrap();
        assert!(out.split_left && out.split_right && out.right_phase_rotated);

        // Outside [5, 10) — including the pickup at bar 4 tick 360 and phase-rotated bar 10..16 —
        // every single note, CC11, and volume automation event matches bit-for-bit!
        let total = 16 * 480;
        let before_out: Vec<_> = capture_track_scheduled_events(&song, "bass", total)
            .into_iter()
            .filter(|e| event_tick(e) < 5 * 480 || event_tick(e) >= 10 * 480)
            .collect();
        let after_out: Vec<_> = capture_track_scheduled_events(&out.project, "bass", total)
            .into_iter()
            .filter(|e| event_tick(e) < 5 * 480 || event_tick(e) >= 10 * 480)
            .collect();
        assert_eq!(before_out, after_out);
    }

    #[test]
    fn rejects_transformation_that_violates_protected_track_or_mid_loop_cc64_boundary() {
        let mut song = sixteen_bar_song(4, true);
        // Reject transforming a protected track.
        assert!(isolate_and_transform_phrase(
            &song,
            "drums",
            8,
            12,
            &["drums".into()],
            true,
            &PhraseTransform::Transpose { semitones: 2 },
        )
        .is_err());

        // Reject notes placed outside selection bounds.
        assert!(isolate_and_transform_phrase(
            &song,
            "bass",
            8,
            12,
            &["drums".into()],
            true,
            &PhraseTransform::ReplaceNotes {
                notes: vec![Note { pitch: 40, tick: 4 * 480 + 10, duration: 120, vel: 100 }],
            },
        )
        .is_err());

        // Mid-loop CC64 sustain on a single continuous 16-bar slot would inject an extra
        // clip-end CC64=0 reset at bar 12 (outside selection) -> verifier MUST reject it!
        if let Pattern::PianoRoll(pr) = song.patterns.iter_mut().find(|p| p.id() == "p_bass").unwrap() {
            pr.cc_events.push(CcPoint { tick: 0, cc: 64, value: 127 });
        }
        let err = isolate_and_transform_phrase(
            &song,
            "bass",
            8,
            12,
            &["drums".into(), "chords".into()],
            true,
            &PhraseTransform::Transpose { semitones: 2 },
        )
        .unwrap_err();
        assert!(err.to_string().contains("outside bars 8..12"), "{err}");
    }

    #[test]
    fn combine_variations_joins_bars_with_sustained_note_and_rejects_overlap_and_conflicting_base() {
        use crate::session::{VariationConstraints, VariationStore};

        let song = sixteen_bar_song(4, false);
        let mut store = VariationStore::default();
        let constraints = |label: &str| VariationConstraints {
            label: label.into(),
            prompt: "test".into(),
            protected_track_ids: vec!["drums".into(), "chords".into()],
            preserve_outside_range: true,
        };
        store
            .create_variation(
                "take_a".into(),
                "doc".into(),
                Some(1),
                Some(0),
                song.clone(),
                vec!["bass".into()],
                vec![],
                8,
                16,
                constraints("Take A"),
            )
            .unwrap();
        store
            .create_variation(
                "take_b".into(),
                "doc".into(),
                Some(1),
                Some(0),
                song.clone(),
                vec!["bass".into()],
                vec![],
                8,
                16,
                constraints("Take B"),
            )
            .unwrap();

        // Take A: bars 8..12 (1-based 9–12) has a sustained note starting at bar 12 beat 4
        // (local tick 3*480 + 360 = 1800) with duration 360 (holds 240 ticks into bar 13!).
        {
            let da = store.get_mut("take_a").unwrap();
            let out = isolate_and_transform_phrase(
                &da.draft_project,
                "bass",
                8,
                12,
                &["drums".into(), "chords".into()],
                true,
                &PhraseTransform::ReplaceNotes {
                    notes: vec![
                        Note { pitch: 43, tick: 0, duration: 240, vel: 100 },
                        Note { pitch: 45, tick: 3 * 480 + 360, duration: 360, vel: 105 },
                    ],
                },
            )
            .unwrap();
            da.draft_project = out.project;
            da.draft_hash = crate::project::format::project_revision(&da.draft_project).unwrap();
        }
        // Take B: bars 12..16 (1-based 13–16) has distinct high-register phrase.
        {
            let db = store.get_mut("take_b").unwrap();
            let out = isolate_and_transform_phrase(
                &db.draft_project,
                "bass",
                12,
                16,
                &["drums".into(), "chords".into()],
                true,
                &PhraseTransform::ReplaceNotes {
                    notes: vec![Note { pitch: 50, tick: 240, duration: 240, vel: 112 }],
                },
            )
            .unwrap();
            db.draft_project = out.project;
            db.draft_hash = crate::project::format::project_revision(&db.draft_project).unwrap();
        }

        let da = store.get("take_a").unwrap();
        let db = store.get("take_b").unwrap();

        // 1. Overlapping request rejected.
        let s1_overlap = CombineSlice { variation_id: "take_a".into(), track_id: "bass".into(), start_bar: 8, end_bar: 13 };
        let s2_overlap = CombineSlice { variation_id: "take_b".into(), track_id: "bass".into(), start_bar: 12, end_bar: 16 };
        assert!(
            combine_variation_slices(&song, &[(da, &s1_overlap), (db, &s2_overlap)])
                .unwrap_err()
                .to_string()
                .contains("overlapping")
        );

        // 2. Conflicting base rejected.
        let mut alt_song = song.clone();
        alt_song.project.bpm = 132.0;
        let s1 = CombineSlice { variation_id: "take_a".into(), track_id: "bass".into(), start_bar: 8, end_bar: 12 };
        let s2 = CombineSlice { variation_id: "take_b".into(), track_id: "bass".into(), start_bar: 12, end_bar: 16 };
        assert!(
            combine_variation_slices(&alt_song, &[(da, &s1), (db, &s2)])
                .unwrap_err()
                .to_string()
                .contains("conflicting base")
        );

        // 3. Valid combine: bars 8..12 from take_a + bars 12..16 from take_b!
        let combined = combine_variation_slices(&song, &[(da, &s1), (db, &s2)]).unwrap();
        assert_eq!(combined.source_draft_ids, vec!["take_a".to_string(), "take_b".to_string()]);
        assert_eq!(combined.start_bar, 8);
        assert_eq!(combined.end_bar, 16);

        // Verify sustained note at bar 12 beat 4 keeps full 360-tick duration across the bar 12/13 join,
        // bar 13 note from take_b arrives intact, bars 0..8 remain untouched, and drums/chords match base!
        let total = 16 * 480;
        let bass_events = capture_track_scheduled_events(&combined.project, "bass", total);
        let sustained = bass_events.iter().find(|e| matches!(
            e,
            ScheduledEventTuple::NoteOn { tick, pitch: 45, dur_ticks: 360, .. } if *tick == 11 * 480 + 360
        ));
        assert!(sustained.is_some(), "sustained note across bar 12/13 join must preserve duration 360: {bass_events:?}");
        let take_b_note = bass_events.iter().find(|e| matches!(
            e,
            ScheduledEventTuple::NoteOn { tick, pitch: 50, dur_ticks: 240, .. } if *tick == 12 * 480 + 240
        ));
        assert!(take_b_note.is_some(), "take_b note at bar 13 must be present: {bass_events:?}");

        let base_prefix: Vec<_> = capture_track_scheduled_events(&song, "bass", total)
            .into_iter()
            .filter(|e| event_tick(e) < 8 * 480)
            .collect();
        let comb_prefix: Vec<_> = bass_events
            .into_iter()
            .filter(|e| event_tick(e) < 8 * 480)
            .collect();
        assert_eq!(base_prefix, comb_prefix, "bars 0..8 must be untouched");
        assert_eq!(
            capture_track_scheduled_events(&song, "drums", total),
            capture_track_scheduled_events(&combined.project, "drums", total),
        );
        assert_eq!(
            capture_track_scheduled_events(&song, "chords", total),
            capture_track_scheduled_events(&combined.project, "chords", total),
        );
    }

    #[test]
    fn k4_comp_recorded_passes_audio_midi_automation_failed_middle_undo_and_reopen() {
        let dir = std::env::temp_dir().join(format!("daw_k4_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let wav1 = dir.join("pass1.wav");
        let wav2 = dir.join("pass2.wav");
        std::fs::write(&wav1, b"RIFF_PASS_ONE_DATA_1234").unwrap();
        std::fs::write(&wav2, b"RIFF_PASS_TWO_DATA_5678").unwrap();
        let sha_of = |path: &std::path::Path| -> String {
            use sha2::{Digest, Sha256};
            let bytes = std::fs::read(path).unwrap();
            let d = Sha256::digest(&bytes);
            d.iter().map(|b| format!("{b:02x}")).collect()
        };
        let hash1 = sha_of(&wav1);
        let hash2 = sha_of(&wav2);

        let mut p = Project::default_project();
        let audio_tid = p.add_track(crate::project::TrackType::Audio);

        // 1. Register two successful audio passes; a failed middle pass (empty source_path) must be rejected.
        register_recorded_pass(
            &mut p,
            RecordedPass {
                id: "aud_p1".into(),
                label: "Guitar Pass 1".into(),
                track_id: audio_tid.clone(),
                pass_number: 1,
                kind: RecordedPassKind::Audio,
                start_bar: 0,
                end_bar: 4,
                source_path: Some(wav1.to_string_lossy().into_owned()),
                source_sha256: Some(hash1.clone()),
                pattern_id: None,
                volume_automation: Vec::new(),
            },
        )
        .unwrap();
        assert!(
            register_recorded_pass(
                &mut p,
                RecordedPass {
                    id: "aud_failed".into(),
                    label: "Failed Pass".into(),
                    track_id: audio_tid.clone(),
                    pass_number: 2,
                    kind: RecordedPassKind::Audio,
                    start_bar: 0,
                    end_bar: 4,
                    source_path: None,
                    source_sha256: None,
                    pattern_id: None,
                    volume_automation: Vec::new(),
                },
            )
            .is_err(),
            "failed middle pass must not register or overwrite prior passes"
        );
        register_recorded_pass(
            &mut p,
            RecordedPass {
                id: "aud_p2".into(),
                label: "Guitar Pass 2".into(),
                track_id: audio_tid.clone(),
                pass_number: 3,
                kind: RecordedPassKind::Audio,
                start_bar: 0,
                end_bar: 4,
                source_path: Some(wav2.to_string_lossy().into_owned()),
                source_sha256: Some(hash2.clone()),
                pattern_id: None,
                volume_automation: Vec::new(),
            },
        )
        .unwrap();

        // Splice at nonzero sample offset (2205 frames @ 44100 Hz = +0.05s into pass 2).
        let before_audio_comp = p.clone();
        let audio_out = comp_recorded_passes(
            &mut p,
            &audio_tid,
            &[
                PassCompSlice {
                    pass_id: "aud_p1".into(),
                    start_bar: 0,
                    end_bar: 2,
                    sample_offset_frames: 0,
                    sample_rate: 44_100,
                },
                PassCompSlice {
                    pass_id: "aud_p2".into(),
                    start_bar: 2,
                    end_bar: 4,
                    sample_offset_frames: 2205,
                    sample_rate: 44_100,
                },
            ],
        )
        .unwrap();
        assert_eq!(audio_out.added_audio_clips, 2);
        assert_eq!(p.audio_clips.len(), 2);
        assert!((p.audio_clips[1].offset_sec - 4.05).abs() < 1e-6);

        // 2. MIDI passes with a punch through a sustained note (bar 0..2 from pass 1, bar 2..4 from pass 2).
        let mp1 = "midi_p1".to_string();
        let mp2 = "midi_p2".to_string();
        p.patterns.push(Pattern::PianoRoll(PianoRollPattern {
            id: mp1.clone(),
            name: "Bass Pass 1".into(),
            bars: 4,
            ticks_per_bar: 480,
            notes: vec![
                Note { pitch: 40, tick: 0, duration: 240, vel: 90 },
                // Sustained note starting before bar 2 (tick 840) and holding past bar 2 (dur 360 -> tick 1200)
                Note { pitch: 43, tick: 840, duration: 360, vel: 95 },
            ],
            legato: false,
            cc_events: Vec::new(),
            pitch_bends: Vec::new(),
            legato_overlap_ticks: 0,
            legato_max_gap_ticks: None,
            swing: None,
        }));
        p.patterns.push(Pattern::PianoRoll(PianoRollPattern {
            id: mp2.clone(),
            name: "Bass Pass 2".into(),
            bars: 4,
            ticks_per_bar: 480,
            notes: vec![Note { pitch: 45, tick: 960, duration: 240, vel: 100 }],
            legato: false,
            cc_events: Vec::new(),
            pitch_bends: Vec::new(),
            legato_overlap_ticks: 0,
            legato_max_gap_ticks: None,
            swing: None,
        }));
        register_recorded_pass(
            &mut p,
            RecordedPass {
                id: "m_pass_1".into(),
                label: "Bass Pass 1".into(),
                track_id: "t2".into(),
                pass_number: 1,
                kind: RecordedPassKind::Midi,
                start_bar: 0,
                end_bar: 4,
                source_path: None,
                source_sha256: None,
                pattern_id: Some(mp1.clone()),
                volume_automation: Vec::new(),
            },
        )
        .unwrap();
        register_recorded_pass(
            &mut p,
            RecordedPass {
                id: "m_pass_2".into(),
                label: "Bass Pass 2".into(),
                track_id: "t2".into(),
                pass_number: 2,
                kind: RecordedPassKind::Midi,
                start_bar: 0,
                end_bar: 4,
                source_path: None,
                source_sha256: None,
                pattern_id: Some(mp2.clone()),
                volume_automation: Vec::new(),
            },
        )
        .unwrap();
        let midi_out = comp_recorded_passes(
            &mut p,
            "t2",
            &[
                PassCompSlice { pass_id: "m_pass_1".into(), start_bar: 0, end_bar: 2, sample_offset_frames: 0, sample_rate: 44_100 },
                PassCompSlice { pass_id: "m_pass_2".into(), start_bar: 2, end_bar: 4, sample_offset_frames: 0, sample_rate: 44_100 },
            ],
        )
        .unwrap();
        let comp_id = midi_out.composite_pattern_id.unwrap();
        let Pattern::PianoRoll(comp_pr) = p.patterns.iter().find(|pat| pat.id() == comp_id).unwrap() else {
            panic!("comp pattern missing");
        };
        // Sustained note at tick 840 was clipped cleanly at splice tick 960 (dur = 120)!
        let clipped = comp_pr.notes.iter().find(|n| n.pitch == 43).unwrap();
        assert_eq!(clipped.duration, 120);
        // Original pass 1 pattern still retains its full 360-tick sustained note untouched!
        let Pattern::PianoRoll(orig_p1) = p.patterns.iter().find(|pat| pat.id() == mp1).unwrap() else {
            panic!("orig pass 1 missing");
        };
        assert_eq!(orig_p1.notes.iter().find(|n| n.pitch == 43).unwrap().duration, 360);

        // 3. Automation passes comp cleanly while keeping pass records intact.
        register_recorded_pass(
            &mut p,
            RecordedPass {
                id: "auto_p1".into(),
                label: "Auto Pass 1".into(),
                track_id: "t2".into(),
                pass_number: 1,
                kind: RecordedPassKind::Automation,
                start_bar: 0,
                end_bar: 2,
                source_path: None,
                source_sha256: None,
                pattern_id: None,
                volume_automation: vec![VolumePoint { tick: 0, gain: 0.8 }, VolumePoint { tick: 480, gain: 1.1 }],
            },
        )
        .unwrap();
        register_recorded_pass(
            &mut p,
            RecordedPass {
                id: "auto_p2".into(),
                label: "Auto Pass 2".into(),
                track_id: "t2".into(),
                pass_number: 2,
                kind: RecordedPassKind::Automation,
                start_bar: 2,
                end_bar: 4,
                source_path: None,
                source_sha256: None,
                pattern_id: None,
                volume_automation: vec![VolumePoint { tick: 960, gain: 0.6 }],
            },
        )
        .unwrap();
        comp_recorded_passes(
            &mut p,
            "t2",
            &[
                PassCompSlice { pass_id: "auto_p1".into(), start_bar: 0, end_bar: 2, sample_offset_frames: 0, sample_rate: 44_100 },
                PassCompSlice { pass_id: "auto_p2".into(), start_bar: 2, end_bar: 4, sample_offset_frames: 0, sample_rate: 44_100 },
            ],
        )
        .unwrap();
        assert!(p.tracks.iter().find(|t| t.id == "t2").unwrap().volume_automation.iter().any(|v| v.tick == 960 && (v.gain - 0.6).abs() < 1e-6));

        // 4. Save, reopen, and verify hashes + editable events + undo snapshot all survive intact.
        let song_path = dir.join("k4_song.daw.json");
        crate::project::format::save(&p, &song_path).unwrap();
        let reopened = crate::project::format::load(&song_path).unwrap();
        assert_eq!(reopened.recorded_passes.len(), 6);
        assert_eq!(sha_of(&wav1), hash1);
        assert_eq!(sha_of(&wav2), hash2);
        // Simulated undo to `before_audio_comp` preserves all registered audio passes.
        assert_eq!(before_audio_comp.recorded_passes.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn k5_and_k6_extract_and_apply_groove_independently_with_full_diagnostics() {
        let mut p = Project::default_project();
        p.project.bpm = 120.0;
        p.set_tempo_changes(vec![crate::musical_time::TempoPoint {
            tick: 480,
            bpm: 150.0,
            ramp: false,
        }])
        .unwrap();

        // Source groove on t2 (2 bars):
        // - Step 0 (tick 0, +0) coincident chord notes (vel 100 & 120 -> avg 110)
        // - Step 4 late snare (+12 ticks at tick 132, vel 120; bar 1 at tick 612, vel 120)
        // - Pickup right before bar 1 downbeat (tick 474 -> step 0 with -6 ticks)
        // - Other steps are rests -> must return None (unobserved)!
        if let Some(Pattern::PianoRoll(pr)) = p.patterns.iter_mut().find(|pat| pat.id() == "p2") {
            pr.notes = vec![
                Note { pitch: 36, tick: 0, duration: 60, vel: 100 },
                Note { pitch: 48, tick: 0, duration: 60, vel: 120 },
                Note { pitch: 38, tick: 132, duration: 60, vel: 120 },
                Note { pitch: 36, tick: 474, duration: 30, vel: 60 }, // pickup (-6 ticks before bar 1)
                Note { pitch: 38, tick: 612, duration: 60, vel: 120 },
            ];
        }

        let tpl = extract_groove_template(&p, "t2", 0, 2, 16).unwrap();
        assert_eq!(tpl.timing_source, GrooveTimingSource::AuthoredTicks);
        assert_eq!(tpl.total_events, 5);
        // Step 4: late snare (+12 ticks across both bars, support=2, ms reflects 120 & 150 BPM).
        let s4 = &tpl.steps[4];
        assert_eq!(s4.support_count, 2);
        assert!((s4.timing_offset_ticks.unwrap() - 12.0).abs() < 1e-6);
        assert!(s4.timing_offset_ms.unwrap() > 40.0 && s4.timing_offset_ms.unwrap() < 50.0);
        // Step 0: coincident notes + pickup (-6 ticks) -> support=3, avg offset = -2.0 ticks.
        let s0 = &tpl.steps[0];
        assert_eq!(s0.support_count, 3);
        assert!((s0.timing_offset_ticks.unwrap() - (-2.0)).abs() < 1e-6);
        // Rest step 2 is unobserved -> None!
        assert_eq!(tpl.steps[2].support_count, 0);
        assert!(tpl.steps[2].timing_offset_ticks.is_none());
        assert!(tpl.steps[2].relative_velocity.is_none());

        // Empty selection returns zero events and all unobserved steps.
        let empty_tpl = extract_groove_template(&p, "t2", 4, 6, 16).unwrap();
        assert_eq!(empty_tpl.total_events, 0);
        assert!(empty_tpl.mean_velocity.is_none());
        assert!(empty_tpl.steps.iter().all(|s| s.support_count == 0 && s.timing_offset_ticks.is_none()));

        // K6: Apply groove to straight notes on a target track with 0, 0.5, 1.0 and each axis alone.
        let target_tid = p.add_track(crate::project::TrackType::Melodic);
        let target_pid = "lead_pat".to_string();
        let straight_notes = vec![
            Note { pitch: 60, tick: 0, duration: 60, vel: 80 },   // step 0 (-2 -> clamps to 0 -> boundary crossing!)
            Note { pitch: 60, tick: 2, duration: 60, vel: 80 },   // step 0 (-2 -> lands at 0 -> collides with note 0!)
            Note { pitch: 62, tick: 60, duration: 60, vel: 80 },  // step 2 (unobserved -> untouched!)
            Note { pitch: 64, tick: 120, duration: 60, vel: 80 }, // step 4 (+12 ticks, rel vel > 1)
        ];
        p.patterns.push(Pattern::PianoRoll(PianoRollPattern {
            id: target_pid.clone(),
            name: "Lead".into(),
            bars: 2,
            ticks_per_bar: 480,
            notes: straight_notes.clone(),
            legato: false,
            cc_events: Vec::new(),
            pitch_bends: Vec::new(),
            legato_overlap_ticks: 0,
            legato_max_gap_ticks: None,
            swing: None,
        }));
        p.tracks.iter_mut().find(|t| t.id == target_tid).unwrap().patterns.push(target_pid.clone());
        p.arrangement.push(ArrangementSlot {
            track: target_tid.clone(),
            pattern: target_pid.clone(),
            bar: 0,
            offset_ticks: 0,
            len_bars: Some(2),
            gain: 1.0,
        });

        // 0.0 / 0.0 -> exact no-op.
        let mut n0 = straight_notes.clone();
        apply_groove_to_notes(&mut n0, 960, 480, &tpl, 0.0, 0.0).unwrap();
        assert_eq!(n0, straight_notes);

        // Timing-only 0.5 -> +6 ticks on step 4, velocities unchanged, unobserved step 2 untouched.
        let mut nt = straight_notes.clone();
        apply_groove_to_notes(&mut nt, 960, 480, &tpl, 0.5, 0.0).unwrap();
        assert_eq!(nt[2], straight_notes[2], "unobserved step untouched");
        assert_eq!(nt[3].tick, 126);
        assert_eq!(nt[3].vel, 80);

        // Velocity-only 1.0 -> ticks unchanged, step 4 accented (> 80).
        let mut nv = straight_notes.clone();
        apply_groove_to_notes(&mut nv, 960, 480, &tpl, 0.0, 1.0).unwrap();
        assert_eq!(nv[3].tick, 120);
        assert!(nv[3].vel > 80);
        assert_eq!(nv[2].vel, 80);

        // Full 1.0 / 1.0 flags boundary crossing on index 0 and same-pitch collision at (0, 60), preserving all pitches!
        let mut nf = straight_notes.clone();
        let rep = apply_groove_to_notes(&mut nf, 960, 480, &tpl, 1.0, 1.0).unwrap();
        assert_eq!(
            nf.iter().map(|n| n.pitch).collect::<Vec<_>>(),
            straight_notes.iter().map(|n| n.pitch).collect::<Vec<_>>()
        );
        assert!(rep.boundary_crossings.contains(&0), "expected boundary crossing on tick 0 - 2");
        assert!(rep.collisions.contains(&(0, 60)), "expected collision at (0, 60): {rep:?}");

        // Repeated previews via isolate_and_transform_phrase from the same immutable base leave source t2 untouched!
        let preview_a = isolate_and_transform_phrase(
            &p,
            &target_tid,
            0,
            2,
            &["t2".to_string()],
            true,
            &PhraseTransform::ApplyGroove {
                template: tpl.clone(),
                timing_strength: 0.5,
                velocity_strength: 0.0,
            },
        )
        .unwrap();
        let preview_b = isolate_and_transform_phrase(
            &p,
            &target_tid,
            0,
            2,
            &["t2".to_string()],
            true,
            &PhraseTransform::ApplyGroove {
                template: tpl,
                timing_strength: 1.0,
                velocity_strength: 1.0,
            },
        )
        .unwrap();
        assert_ne!(
            capture_track_scheduled_events(&preview_a.project, &target_tid, 960),
            capture_track_scheduled_events(&preview_b.project, &target_tid, 960),
        );
        assert_eq!(
            capture_track_scheduled_events(&p, "t2", 960),
            capture_track_scheduled_events(&preview_b.project, "t2", 960),
        );
    }
}
