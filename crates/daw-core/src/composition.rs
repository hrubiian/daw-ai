//! Compact, deterministic instructions compiled to normal project patterns.
//! No changes to the on-disk format or to the real-time audio path.
use crate::{
    generative::scale_intervals,
    mini_notation,
    project::{
        phrase::{isolate_and_transform_phrase, PhraseTransform},
        ArrangementSlot, Note, Pattern, PianoRollPattern, Project, TrackType,
    },
    sequencer::engine::{
        arranged_track_patterns, humanize_velocity, pattern_length_ticks, swung_step_tick,
        PatternEventIndex,
    },
    session::Edit,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};

const MAX_NOTES: usize = 8192;
const MAX_PARTS: usize = 16;

/// A bar repeats over the requested range. Separate alternating bars with |.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "composition-schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Part {
    /// Existing instrument track ID.
    pub track: String,
    /// Equal steps per bar. Scale degrees 1–9, . rest, - sustain. Example 1..35..1
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rhythm: Option<String>,
    /// Alternative to rhythm. Example: bd*4, ~ sd ~ sd, hh*8
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mini: Option<String>,
    /// Pitch for degree 1, e.g. A or Eb3. Default song key, octave 2.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    /// Default song scale.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale: Option<String>,
    /// MIDI velocity 1–127, default 96.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vel: Option<u8>,
    /// Deterministic velocity variation 0–1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub humanize: Option<f32>,
    /// "kick" or track ID. Copy attacks or snap rhythm within half a step. Write guide first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub follow: Option<String>,
    /// Allow replacing a clip in the requested bars.
    #[serde(default)]
    pub replace: bool,
}

fn pitch_base(part: &Part, song: &Project) -> Result<(u8, &'static [i32])> {
    let root = part.root.as_ref().unwrap_or(&song.project.key);
    let bytes = root.as_bytes();
    ensure!(
        bytes
            .first()
            .is_some_and(|c| matches!(c.to_ascii_uppercase(), b'A'..=b'G')),
        "invalid root {root}"
    );
    let name_len = if matches!(bytes.get(1), Some(b'#' | b'b')) {
        2
    } else {
        1
    };
    ensure!(
        bytes.len() == name_len || root[name_len..].parse::<i8>().is_ok(),
        "invalid root {root}"
    );
    let name = if bytes.len() == name_len {
        format!("{root}2")
    } else {
        root.clone()
    };
    let pitch =
        mini_notation::resolve_token(&name).with_context(|| format!("invalid root {root}"))?;
    let scale = part
        .scale
        .as_ref()
        .unwrap_or(&song.project.scale)
        .to_ascii_lowercase();
    // Do not silently fall back to major on a typo.
    let intervals = scale_intervals(&scale);
    ensure!(
        matches!(scale.as_str(), "major" | "ionian") || intervals != scale_intervals("major"),
        "unknown scale {scale}"
    );
    Ok((pitch, intervals))
}

/// Index the requested range only. Avoid walking every tick from the song start.
fn guide_hits(song: &Project, id: &str, kick: bool, start: u32, end: u32) -> Result<Vec<u32>> {
    let strip = song
        .tracks
        .iter()
        .position(|t| t.id == id && t.track_type != TrackType::Audio)
        .with_context(|| format!("unknown MIDI guide {id}"))?;
    let mut hits = BTreeSet::new();
    let mut last_end = start;
    for clip in arranged_track_patterns(song, id)
        .into_iter()
        .filter(|c| c.start < end && c.end > start)
    {
        ensure!(
            clip.start.max(start) >= last_end,
            "overlapping guide clips on {id}"
        );
        last_end = clip.end;
        let len = pattern_length_ticks(clip.pattern).max(1);
        let index = PatternEventIndex::build(clip.pattern, strip as u8, song.project.swing, 0.);
        let mut origin = clip.start + (start.saturating_sub(clip.start) / len) * len;
        let limit = end.min(clip.end);
        while origin < limit {
            for &(tick, _, pitch, _, _) in index.all_notes() {
                let at = origin.saturating_add(tick);
                if at >= limit {
                    break;
                }
                if at >= start && (!kick || matches!(pitch, 35 | 36)) {
                    hits.insert(at - start);
                    ensure!(hits.len() <= MAX_NOTES, "guide has too many hits");
                }
            }
            if !clip.repeats {
                break;
            }
            origin = origin.saturating_add(len);
        }
    }
    ensure!(
        !hits.is_empty(),
        "no matching attacks on {id} in these bars"
    );
    Ok(hits.into_iter().collect())
}

fn degree_bar(src: &str, ticks: u32, root: u8, scale: &[i32], vel: u8) -> Result<Vec<Note>> {
    let n = src.len() as u32;
    ensure!(
        n > 0 && n <= ticks.min(128),
        "expected 1–128 steps fitting one bar"
    );
    let mut notes = Vec::new();
    let mut i = 0;
    while i < n {
        let step = src.as_bytes()[i as usize];
        if step == b'.' {
            i += 1;
            continue;
        }
        ensure!(
            step.is_ascii_digit() && step != b'0',
            "use 1–9 for degrees, . for rests and - after a note"
        );
        let d = (step - b'1') as usize;
        let pitch = i32::from(root) + scale[d % scale.len()] + 12 * (d / scale.len()) as i32;
        ensure!(pitch <= 127, "degree exceeds MIDI pitch 127");
        let tick = i * ticks / n;
        i += 1;
        while i < n && src.as_bytes()[i as usize] == b'-' {
            i += 1;
        }
        notes.push(Note {
            tick,
            duration: i * ticks / n - tick,
            pitch: pitch as u8,
            vel,
        });
    }
    Ok(notes)
}

fn mini_bar(src: &str, ticks: u32, vel: u8) -> Result<Vec<Note>> {
    let events = mini_notation::parse(src).map_err(anyhow::Error::msg)?;
    ensure!(events.len() <= MAX_NOTES, "too many notes in a bar");
    events
        .into_iter()
        .map(|ev| {
            let pitch = mini_notation::resolve_token(&ev.value)
                .with_context(|| format!("unknown instrument or note {}", ev.value))?;
            let tick = (ev.begin * f64::from(ticks)).round() as u32;
            let end = (ev.end * f64::from(ticks)).round() as u32;
            ensure!(
                end > tick && end <= ticks,
                "mini subdivision is shorter than one tick"
            );
            Ok(Note {
                pitch,
                tick,
                duration: end - tick,
                vel,
            })
        })
        .collect()
}

fn expand(
    song: &Project,
    part: &Part,
    strip: usize,
    start: u32,
    bars: u32,
    hits: &[u32],
    budget: usize,
) -> Result<Vec<Note>> {
    let ticks = song.ticks_per_bar();
    let vel = part.vel.unwrap_or(96);
    let feel = part.humanize.unwrap_or(0.);
    ensure!(
        (1..=127).contains(&vel) && (0.0..=1.).contains(&feel),
        "vel must be 1–127, humanize 0–1"
    );
    let length = bars * ticks;
    let mut notes = Vec::new();
    if let Some(source) = part.mini.as_ref().or(part.rhythm.as_ref()) {
        ensure!(source.len() <= 2048, "part exceeds 2048 bytes");
        let key = if part.mini.is_some() {
            ensure!(
                part.rhythm.is_none()
                    && part.root.is_none()
                    && part.scale.is_none()
                    && part.follow.is_none(),
                "mini already specifies pitches and timing"
            );
            None
        } else {
            Some(pitch_base(part, song)?)
        };
        let mut cycle = Vec::new();
        let mut remaining = budget;
        for src in source.split('|').map(str::trim) {
            ensure!(
                !src.is_empty() && cycle.len() < bars as usize,
                "empty or extra bar"
            );
            let row = match key {
                Some((root, scale)) => degree_bar(src, ticks, root, scale, vel)?,
                None => mini_bar(src, ticks, vel)?,
            };
            remaining = remaining
                .checked_sub(row.len())
                .context("composition exceeds note budget")?;
            cycle.push((row, ticks / (2 * src.len() as u32)));
        }
        for bar in 0..bars {
            let (row, radius) = &cycle[bar as usize % cycle.len()];
            ensure!(
                notes.len() + row.len() <= budget,
                "composition exceeds {MAX_NOTES} notes"
            );
            for event in row {
                let mut note = event.clone();
                note.tick += bar * ticks;
                if !hits.is_empty() {
                    let pos = hits.partition_point(|&t| t < note.tick);
                    if let Some(&hit) = hits[pos.saturating_sub(1)..(pos + 1).min(hits.len())]
                        .iter()
                        .filter(|&&t| t / ticks == bar && t.abs_diff(note.tick) <= *radius)
                        .min_by_key(|&&t| t.abs_diff(note.tick))
                    {
                        note.tick = hit;
                        note.duration = note.duration.min((bar + 1) * ticks - hit);
                    }
                }
                notes.push(note);
            }
        }
    } else {
        ensure!(!hits.is_empty(), "provide rhythm, mini or follow");
        ensure!(
            hits.len() <= budget,
            "composition exceeds {MAX_NOTES} notes"
        );
        let (pitch, _) = pitch_base(part, song)?;
        for (i, &tick) in hits.iter().enumerate() {
            let gap = hits.get(i + 1).copied().unwrap_or(length) - tick;
            notes.push(Note {
                tick,
                pitch,
                vel,
                duration: gap.min((ticks / 16).max(1)),
            });
        }
    }
    ensure!(!notes.is_empty(), "part contains no notes");
    notes.sort_by_key(|n| (n.tick, n.pitch));
    ensure!(
        notes
            .windows(2)
            .all(|w| (w[0].tick, w[0].pitch) != (w[1].tick, w[1].pitch)),
        "duplicate pitch at the same tick"
    );
    for n in &mut notes {
        n.vel = humanize_velocity(n.vel, strip as u8, n.pitch, start + n.tick, feel);
    }
    Ok(notes)
}

fn place(song: &mut Project, part: &Part, start: u32, bars: u32, notes: Vec<Note>) -> Result<()> {
    let ticks = song.ticks_per_bar();
    let lo = start * ticks;
    let hi = lo + bars * ticks;
    let mut gain = 1.;
    let mut conflicts = arranged_track_patterns(song, &part.track)
        .into_iter()
        .filter(|c| c.start < hi && c.end > lo);
    if let Some(clip) = conflicts.next() {
        ensure!(
            part.replace,
            "{} already has music in these bars. Set replace:true to replace it",
            part.track
        );
        ensure!(
            conflicts.next().is_none(),
            "multiple clips in range on {}. Target one clip at a time",
            part.track
        );
        if clip.start < lo || clip.end > hi {
            ensure!(
                clip.start <= lo && clip.end >= hi,
                "range cuts a clip edge on {}",
                part.track
            );
            // Phrase isolation verifies every track's scheduled events. Bound that
            // work for interactive requests to avoid scanning huge timelines.
            ensure!(
                u64::from(song.song_bars()) * u64::from(ticks) * song.tracks.len() as u64
                    <= 4_000_000,
                "song too large for inline phrase isolation. Target the full clip"
            );
            *song = isolate_and_transform_phrase(
                song,
                &part.track,
                start,
                start + bars,
                &[],
                true,
                &PhraseTransform::ReplaceNotes { notes },
            )?
            .project;
            return Ok(());
        }
        ensure!(
            clip.start == lo,
            "replacement must start at the existing clip boundary"
        );
        gain = clip.gain;
        if let Pattern::PianoRoll(p) = clip.pattern {
            let id = p.id.clone();
            if p.length_ticks() == hi - lo
                && clip.end == hi
                && song.arrangement.iter().filter(|c| c.pattern == id).count() == 1
                && !song
                    .tracks
                    .iter()
                    .any(|t| t.id != part.track && t.patterns.contains(&id))
            {
                return Edit::SetNotes {
                    pattern_id: id,
                    notes,
                }
                .apply(song);
            }
            ensure!(
                p.cc_events.is_empty() && p.pitch_bends.is_empty(),
                "replacement would detach expression data. Target the exact unshared pattern"
            );
        }
    }
    // Retain a shared or differently sized source in the pattern browser.
    let ids: HashSet<_> = song.patterns.iter().map(Pattern::id).collect();
    let id = (1..=ids.len() + 1)
        .map(|i| format!("p{i}"))
        .find(|s| !ids.contains(s.as_str()))
        .unwrap();
    Edit::AddPianoRoll {
        track_id: part.track.clone(),
        pattern_id: id.clone(),
        name: format!("{} • {}–{}", part.track, start + 1, start + bars),
        bars: bars as u8,
        notes,
    }
    .apply(song)?;
    Edit::PlaceClip {
        track_id: part.track.clone(),
        pattern_id: id,
        bar: start,
        offset_ticks: 0,
        len_bars: None,
        gain,
    }
    .apply(song)
}

fn next_pattern_id(song: &Project) -> String {
    let ids: HashSet<_> = song.patterns.iter().map(Pattern::id).collect();
    (1..=ids.len() + 1)
        .map(|i| format!("p{i}"))
        .find(|s| !ids.contains(s.as_str()))
        .unwrap()
}

/// Copy `[rel_start, rel_end)` of a (looping) pattern into a piano roll that
/// sounds the same. Step swing is baked into the note ticks, because piano rolls
/// do not follow the song swing.
#[allow(clippy::too_many_arguments)]
fn slice_pattern_to_piano_roll(
    pat: &Pattern,
    project_swing: f32,
    id: String,
    name: String,
    tpb: u32,
    rel_start: u32,
    rel_end: u32,
    bars: u8,
) -> PianoRollPattern {
    let pat_len = pattern_length_ticks(pat).max(1);
    let mut notes = Vec::new();
    let mut cc_events = Vec::new();
    let mut pitch_bends = Vec::new();
    let mut origin = (rel_start / pat_len) * pat_len;
    while origin < rel_end {
        match pat {
            Pattern::PianoRoll(pr) => {
                for n in pr.active_notes() {
                    let abs_t = origin.saturating_add(n.tick);
                    if abs_t >= rel_start && abs_t < rel_end {
                        let dur = n.duration.min(rel_end - abs_t).max(1);
                        notes.push(Note {
                            pitch: n.pitch,
                            tick: abs_t - rel_start,
                            duration: dur,
                            vel: n.vel,
                        });
                    }
                }
                for cc in &pr.cc_events {
                    let abs_t = origin.saturating_add(cc.tick);
                    if abs_t >= rel_start && abs_t < rel_end {
                        let mut pt = *cc;
                        pt.tick = abs_t - rel_start;
                        cc_events.push(pt);
                    }
                }
                for pb in &pr.pitch_bends {
                    let abs_t = origin.saturating_add(pb.tick);
                    if abs_t >= rel_start && abs_t < rel_end {
                        let mut pt = *pb;
                        pt.tick = abs_t - rel_start;
                        pitch_bends.push(pt);
                    }
                }
            }
            Pattern::Step(sp) => {
                let steps = sp.steps.max(1) as u32;
                let step_len = (pat_len / steps).max(1);
                let swing = sp.swing.unwrap_or(project_swing);
                let dur = ((step_len as f32) * sp.gate.clamp(0.05, 1.0))
                    .round()
                    .max(1.0) as u32;
                for row in &sp.rows {
                    for i in 0..steps {
                        let Some(vel) = row.step_velocity(i as usize) else {
                            continue;
                        };
                        let abs_t = origin.saturating_add(swung_step_tick(i, swing));
                        if abs_t >= rel_start && abs_t < rel_end {
                            notes.push(Note {
                                pitch: row.pitch,
                                tick: abs_t - rel_start,
                                duration: dur.min(rel_end - abs_t).max(1),
                                vel,
                            });
                        }
                    }
                }
            }
        }
        origin = origin.saturating_add(pat_len);
    }
    notes.sort_by_key(|n| (n.tick, n.pitch));
    match pat {
        Pattern::PianoRoll(pr) => PianoRollPattern {
            id,
            name,
            bars,
            ticks_per_bar: tpb,
            notes,
            legato: pr.legato,
            cc_events,
            pitch_bends,
            legato_overlap_ticks: pr.legato_overlap_ticks,
            legato_max_gap_ticks: pr.legato_max_gap_ticks,
            swing: pr.swing,
        },
        Pattern::Step(_) => PianoRollPattern {
            id,
            name,
            bars,
            ticks_per_bar: tpb,
            notes,
            legato: false,
            cc_events: Vec::new(),
            pitch_bends: Vec::new(),
            legato_overlap_ticks: 0,
            legato_max_gap_ticks: None,
            swing: None,
        },
    }
}

/// Horizon placement for rolling jam edits: trims clips crossing `lo` or `hi`
/// (preserving bars outside `[lo, hi)` verbatim), removes interior overlaps,
/// and inserts the new clip cleanly.
fn place_horizon(
    song: &mut Project,
    part: &Part,
    start: u32,
    bars: u32,
    notes: Vec<Note>,
) -> Result<()> {
    let ticks = song.ticks_per_bar();
    let lo = start * ticks;
    let hi = lo + bars * ticks;
    let mut gain = 1.0f32;
    let mut saw_conflict = false;
    let mut kept_slots: Vec<ArrangementSlot> = Vec::with_capacity(song.arrangement.len() + 2);
    let mut pending_patterns: Vec<PianoRollPattern> = Vec::new();
    let original_slots = std::mem::take(&mut song.arrangement);
    let mut next_id_idx = 1usize;
    let mut alloc_id = |existing: &[Pattern], pending: &[PianoRollPattern]| -> String {
        loop {
            let cand = format!("p{next_id_idx}");
            next_id_idx += 1;
            if existing.iter().all(|p| p.id() != cand) && pending.iter().all(|p| p.id != cand) {
                return cand;
            }
        }
    };

    for slot in original_slots {
        if slot.track != part.track {
            kept_slots.push(slot);
            continue;
        }
        let Some(pat) = song.patterns.iter().find(|p| p.id() == slot.pattern) else {
            kept_slots.push(slot);
            continue;
        };
        let pat_len = pattern_length_ticks(pat).max(1);
        let slot_start = slot.start_tick_in(ticks);
        let slot_len = slot
            .len_bars
            .map_or(pat_len, |b| b.max(1).saturating_mul(ticks));
        let slot_end = slot_start.saturating_add(slot_len);
        if slot_start >= hi || slot_end <= lo {
            kept_slots.push(slot);
            continue;
        }
        if !saw_conflict {
            gain = slot.gain;
            saw_conflict = true;
        }
        ensure!(
            part.replace,
            "{} already has music in these bars. Set replace:true to replace it",
            part.track
        );

        // Preserve left portion [slot_start, lo) verbatim.
        if slot_start < lo {
            if slot.offset_ticks == 0 {
                let left_bars = (lo - slot_start) / ticks;
                if left_bars > 0 {
                    kept_slots.push(ArrangementSlot {
                        track: slot.track.clone(),
                        pattern: slot.pattern.clone(),
                        bar: slot.bar,
                        offset_ticks: 0,
                        len_bars: Some(left_bars),
                        gain: slot.gain,
                    });
                }
            } else {
                let left_len = lo - slot_start;
                let left_bars = left_len.div_ceil(ticks);
                ensure!(left_bars <= u8::MAX as u32, "trimmed clip exceeds 255 bars");
                let pid = alloc_id(&song.patterns, &pending_patterns);
                let sliced = slice_pattern_to_piano_roll(
                    pat,
                    song.project.swing,
                    pid.clone(),
                    format!("{} • trim", part.track),
                    ticks,
                    0,
                    left_len,
                    left_bars as u8,
                );
                pending_patterns.push(sliced);
                kept_slots.push(ArrangementSlot {
                    track: slot.track.clone(),
                    pattern: pid,
                    bar: slot.bar,
                    offset_ticks: slot.offset_ticks,
                    len_bars: Some(left_bars),
                    gain: slot.gain,
                });
            }
        }

        // Preserve right portion [hi, slot_end) verbatim.
        if slot_end > hi {
            let right_len = slot_end - hi;
            let right_bars = right_len.div_ceil(ticks);
            let rel_start = hi - slot_start;
            if slot.offset_ticks == 0 && rel_start.is_multiple_of(pat_len) && right_len.is_multiple_of(ticks) {
                kept_slots.push(ArrangementSlot {
                    track: slot.track.clone(),
                    pattern: slot.pattern.clone(),
                    bar: start + bars,
                    offset_ticks: 0,
                    len_bars: Some(right_bars),
                    gain: slot.gain,
                });
            } else {
                ensure!(right_bars <= u8::MAX as u32, "trimmed clip exceeds 255 bars");
                let pid = alloc_id(&song.patterns, &pending_patterns);
                let sliced = slice_pattern_to_piano_roll(
                    pat,
                    song.project.swing,
                    pid.clone(),
                    format!("{} • tail", part.track),
                    ticks,
                    rel_start,
                    slot_end - slot_start,
                    right_bars as u8,
                );
                pending_patterns.push(sliced);
                kept_slots.push(ArrangementSlot {
                    track: slot.track.clone(),
                    pattern: pid,
                    bar: start + bars,
                    offset_ticks: 0,
                    len_bars: None,
                    gain: slot.gain,
                });
            }
        }
    }

    song.arrangement = kept_slots;
    for pr in pending_patterns {
        let pid = pr.id.clone();
        if let Some(track) = song.tracks.iter_mut().find(|t| t.id == part.track) {
            track.patterns.push(pid);
        }
        song.patterns.push(Pattern::PianoRoll(pr));
    }

    let id = next_pattern_id(song);
    Edit::AddPianoRoll {
        track_id: part.track.clone(),
        pattern_id: id.clone(),
        name: format!("{} • {}–{}", part.track, start + 1, start + bars),
        bars: bars as u8,
        notes,
    }
    .apply(song)?;
    Edit::PlaceClip {
        track_id: part.track.clone(),
        pattern_id: id,
        bar: start,
        offset_ticks: 0,
        len_bars: None,
        gain,
    }
    .apply(song)
}

/// Operates only on an unpublished batch candidate. Any error discards the entire candidate.
pub(crate) fn apply_staged(
    song: &mut Project,
    bars: [u32; 2],
    parts: &[Part],
) -> Result<()> {
    apply_staged_inner(song, bars, parts, false)
}

/// Horizon variant for rolling jam edits: trims overlapping edges and replaces
/// interior overlaps instead of failing on multi-clip or partial-edge ranges.
pub(crate) fn apply_staged_horizon(
    song: &mut Project,
    bars: [u32; 2],
    parts: &[Part],
) -> Result<()> {
    apply_staged_inner(song, bars, parts, true)
}

fn apply_staged_inner(
    song: &mut Project,
    [first, last]: [u32; 2],
    parts: &[Part],
    horizon: bool,
) -> Result<()> {
    ensure!(
        first > 0 && last >= first && last - first < 64,
        "bars must be one-based inclusive, 1–64 bars"
    );
    ensure!(
        (1..=MAX_PARTS).contains(&parts.len()),
        "expected 1–{MAX_PARTS} parts"
    );
    let ticks = song.ticks_per_bar();
    let end = last.checked_mul(ticks).context("bar range overflow")?;
    let start = (first - 1) * ticks;
    let bars = last - first + 1;
    ensure!(
        !song.arrangement.is_empty() || song.tracks.iter().all(|t| t.patterns.is_empty()),
        "place implicit looping patterns in Arrange before composing"
    );
    let mut seen = HashSet::new();
    let mut budget = MAX_NOTES;
    for (index, part) in parts.iter().enumerate() {
        ensure!(seen.insert(&part.track), "duplicate target {}", part.track);
        let strip = song
            .tracks
            .iter()
            .position(|t| {
                t.id == part.track && t.track_type != TrackType::Audio && t.freeze.is_none()
            })
            .with_context(|| {
                format!(
                    "expected an unfrozen instrument track ID, got {}",
                    part.track
                )
            })?;
        let mut hits = Vec::new();
        if let Some(guide) = &part.follow {
            let kick = guide == "kick";
            let id = if kick {
                let mut drums = song
                    .tracks
                    .iter()
                    .filter(|t| t.track_type == TrackType::Drum);
                let drum = drums.next().context("kick requires a drum track")?;
                ensure!(
                    drums.next().is_none(),
                    "multiple drum tracks. Specify a guide track ID for all its attacks"
                );
                &drum.id
            } else {
                guide
            };
            ensure!(
                !parts[index..].iter().any(|p| &p.track == id),
                "put guide {id} before {} and avoid self-follow",
                part.track
            );
            hits = guide_hits(song, id, kick, start, end)?;
        }
        let notes = expand(song, part, strip, start, bars, &hits, budget)?;
        budget -= notes.len();
        if horizon {
            place_horizon(song, part, first - 1, bars, notes)?;
        } else {
            place(song, part, first - 1, bars, notes)?;
        }
        if part.follow.is_some() {
            // The guide's attacks already carry its feel. Swing left on a reused
            // pattern would move the follower off them again.
            let id = song
                .arrangement
                .iter()
                .find(|c| c.track == part.track && c.start_tick_in(ticks) == start)
                .context("missing composed clip")?
                .pattern
                .clone();
            song.set_pattern_swing(&id, None).map_err(anyhow::Error::msg)?;
        }
    }
    Ok(())
}

/// Compile into an owned candidate. Only a validated, complete song can leave this function.
pub fn compose(mut song: Project, bars: [u32; 2], parts: &[Part]) -> Result<Project> {
    song.validate()?;
    apply_staged(&mut song, bars, parts)?;
    song.validate()?;
    Ok(song)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{format::project_revision, phrase::capture_track_scheduled_events};
    use serde_json::json;

    fn parts(value: serde_json::Value) -> Vec<Part> {
        serde_json::from_value(value).unwrap()
    }
    fn quickstart() -> Project {
        serde_json::from_str(include_str!("../../../examples/quickstart.daw.json")).unwrap()
    }
    fn notes<'a>(song: &'a Project, id: &str, bar: u32) -> &'a [Note] {
        let clip = song
            .arrangement
            .iter()
            .find(|c| c.track == id && c.bar == bar)
            .unwrap();
        let Some(Pattern::PianoRoll(p)) = song.patterns.iter().find(|p| p.id() == clip.pattern)
        else {
            panic!()
        };
        &p.notes
    }

    #[test]
    fn horizon_edit_keeps_the_drum_feel_of_the_bars_around_it() {
        use crate::project::phrase::{capture_track_scheduled_events, ScheduledEventTuple};
        let mut song = Project::default_project();
        song.project.swing = 0.6;
        song.patterns.push(serde_json::from_value(serde_json::json!({
            "type": "step", "id": "hats", "name": "Hats", "bars": 1, "steps": 16, "rows": [
                {"name": "hh", "pitch": 42, "vel": 100, "steps": [40,0,1,1,40,0,1,1,40,0,1,1,40,0,1,1]}]
        })).unwrap());
        song.tracks[0].patterns = vec!["hats".into()];
        song.arrangement = vec![ArrangementSlot {
            track: "t1".into(), pattern: "hats".into(), bar: 0, offset_ticks: 240, len_bars: Some(3), gain: 1.0,
        }];
        // Bar 2 is replaced; the half bar before it and everything after it stay.
        let kept = |song: &Project| -> Vec<(u32, u8, u8)> {
            capture_track_scheduled_events(song, "t1", 480 * 4).into_iter().filter_map(|e| match e {
                ScheduledEventTuple::NoteOn { tick, pitch, velocity, .. } if !(480..960).contains(&tick) => Some((tick, pitch, velocity)),
                _ => None,
            }).collect()
        };
        let before = kept(&song);
        assert!(before.iter().any(|n| n.2 == 40) && before.iter().any(|n| n.0 % 30 != 0));
        let part: Part = serde_json::from_value(serde_json::json!({"track": "t1", "mini": "bd*4", "replace": true})).unwrap();
        apply_staged_horizon(&mut song, [2, 2], &[part]).unwrap();
        song.validate().unwrap();
        assert_eq!(kept(&song), before);
    }

    #[test]
    fn degree_cycles_ties_meter_and_reproducibility() {
        let mut p = Project::default_project();
        p.project.time_signature = [3, 4];
        p.arrangement.clear();
        p.patterns.clear();
        for tr in &mut p.tracks {
            tr.patterns.clear();
        }
        let input = parts(
            json!([{"track":"t2","rhythm":"1-3.|5..8","root":"A","scale":"minor","humanize":0.6}]),
        );
        let a = compose(p.clone(), [3, 5], &input).unwrap();
        let b = compose(p, [3, 5], &input).unwrap();
        assert_eq!(project_revision(&a).unwrap(), project_revision(&b).unwrap());
        let events = notes(&a, "t2", 2);
        assert_eq!(
            events
                .iter()
                .map(|n| (n.pitch, n.tick, n.duration))
                .collect::<Vec<_>>(),
            [
                (45, 0, 180),
                (48, 180, 90),
                (52, 360, 90),
                (57, 630, 90),
                (45, 720, 180),
                (48, 900, 90)
            ]
        );
        assert!(events.iter().any(|n| n.vel != 96));
    }

    #[test]
    fn followers_use_new_guide_hits_including_between_beats() {
        let input = parts(
            json!([{"track":"t1","mini":"bd ~ ~ bd ~ ~ bd ~, hh*8","replace":true},
                              {"track":"t2","follow":"kick","replace":true}]),
        );
        let song = compose(Project::default_project(), [1, 2], &input).unwrap();
        assert_eq!(
            notes(&song, "t2", 0)
                .iter()
                .map(|n| n.tick)
                .collect::<Vec<_>>(),
            [0, 180, 360, 480, 660, 840]
        );
        let next = compose(
            song.clone(),
            [1, 2],
            &parts(json!([{"track":"t2","rhythm":"1.35","follow":"kick","replace":true}])),
        )
        .unwrap();
        assert_eq!(
            notes(&next, "t2", 0)
                .iter()
                .map(|n| n.tick)
                .collect::<Vec<_>>(),
            [0, 180, 360, 480, 660, 840]
        );
        assert_eq!(song.patterns.len(), next.patterns.len());
        let orig = Project::default_project();
        let one = compose(
            orig,
            [3, 3],
            &parts(json!([{"track":"t2","mini":"a2 c3, e3 g3"}])),
        )
        .unwrap();
        assert_eq!(notes(&one, "t2", 2).len(), 4);
    }

    #[test]
    fn a_follower_keeps_the_guide_timing_when_its_pattern_had_swing() {
        let input = parts(json!([{"track":"t1","mini":"bd*8","replace":true},
                                 {"track":"t2","follow":"kick","replace":true}]));
        let mut song = compose(Project::default_project(), [1, 2], &input).unwrap();
        let id = song.arrangement.iter().find(|c| c.track == "t2" && c.bar == 0).unwrap().pattern.clone();
        song.set_pattern_swing(&id, Some(0.6)).unwrap();
        for part in [json!([{"track":"t2","follow":"kick","replace":true}]),
                     json!([{"track":"t2","rhythm":"11111111","follow":"kick","replace":true}])] {
            let next = compose(song.clone(), [1, 2], &parts(part)).unwrap();
            assert_eq!(
                guide_hits(&next, "t2", false, 0, 960).unwrap(),
                guide_hits(&next, "t1", true, 0, 960).unwrap(),
            );
        }
        // Without a guide the pattern keeps the swing the musician gave it.
        let next = compose(song, [1, 2], &parts(json!([{"track":"t2","rhythm":"11111111","replace":true}]))).unwrap();
        let Some(Pattern::PianoRoll(p)) = next.patterns.iter().find(|p| p.id() == id) else { panic!() };
        assert_eq!(p.swing, Some(0.6));
    }

    #[test]
    fn quickstart_isolates_second_pass_and_reads_looped_step_guide() {
        let p = quickstart();
        let next = compose(
            p.clone(),
            [5, 8],
            &parts(json!([{"track":"bass","follow":"kick","replace":true}])),
        )
        .unwrap();
        let before = capture_track_scheduled_events(&p, "bass", 1920);
        assert_eq!(before, capture_track_scheduled_events(&next, "bass", 1920));
        for id in ["drums", "keys"] {
            assert_eq!(
                capture_track_scheduled_events(&p, id, 3840),
                capture_track_scheduled_events(&next, id, 3840)
            );
        }
        let kicks: Vec<_> = capture_track_scheduled_events(&p, "drums", 3840)
            .into_iter()
            .filter_map(|ev| match ev {
                crate::project::phrase::ScheduledEventTuple::NoteOn {
                    tick, pitch: 36, ..
                } if tick >= 1920 => Some(tick - 1920),
                _ => None,
            })
            .collect();
        assert_eq!(
            notes(&next, "bass", 4)
                .iter()
                .map(|n| n.tick)
                .collect::<Vec<_>>(),
            kicks
        );
    }

    #[test]
    fn reject_bad_inputs_instead_of_silently_reinterpreting_them() {
        for invalid in [
            json!({"rhythm":"---"}),
            json!({"rhythm":"..."}),
            json!({"rhythm":"1","scale":"huh"}),
            json!({"rhythm":"1","root":"bd"}),
            json!({"rhythm":"1","root":"G11"}),
            json!({"rhythm":"1","vel":0}),
            json!({"mini":"notanote"}),
            json!({"mini":"c4, c4"}),
            json!({"mini":"bd","rhythm":"1"}),
            json!({"follow":"t2"}),
            json!({"rhythm":"1","humanize":2}),
            json!({"rhythm":"1||5"}),
            json!({"mini":"bd*256"}),
        ] {
            let mut spec = invalid.clone();
            spec["track"] = "t2".into();
            assert!(
                compose(Project::default_project(), [3, 66], &parts(json!([spec]))).is_err(),
                "{invalid}"
            );
        }
        let ok = parts(json!([{"track":"t2","rhythm":"1"}]));
        for bars in [[0, 1], [3, 2], [1, 2], [3, 67], [u32::MAX, u32::MAX]] {
            assert!(compose(Project::default_project(), bars, &ok).is_err());
        }
        assert!(compose(
            Project::default_project(),
            [3, 4],
            &parts(json!([{"track":"t2","follow":"kick"},{"track":"t1","mini":"bd"}]))
        )
        .is_err());
        assert!(serde_json::from_value::<Part>(json!({"track":"t2","rythm":"1"})).is_err());
    }
}
