//! Versioned, atomic edits and shared history. No frontend or device ownership.
use crate::project::{
    format::project_revision, DelayReturn, EchoDivision, EchoMode, EffectChain, LoopRegion, Note,
    Pattern, PianoRollPattern, Project, Returns, ReverbReturn, TempoPoint, TrackType,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

pub const PROTOCOL_VERSION: u32 = 1;

fn clamp_finite(name: &str, value: f32, min: f32, max: f32) -> anyhow::Result<f32> {
    anyhow::ensure!(value.is_finite(), "{name} must be finite");
    Ok(value.clamp(min, max))
}

/// Sparse patch for a track's `EffectChain`; `None` preserves the existing value.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EffectPatch {
    pub reverb: Option<f32>,
    pub chorus: Option<f32>,
    pub cutoff: Option<f32>,
    pub resonance: Option<f32>,
    pub lfo_depth: Option<f32>,
    pub send_delay: Option<f32>,
    pub delay_time_ms: Option<u32>,
    pub delay_feedback: Option<f32>,
    pub delay_mix: Option<f32>,
    pub drive: Option<f32>,
    pub eq_low_gain: Option<f32>,
    pub eq_mid_gain: Option<f32>,
    pub eq_high_gain: Option<f32>,
    pub eq_mid_freq: Option<f32>,
    pub comp_threshold: Option<f32>,
    pub comp_ratio: Option<f32>,
    pub comp_attack_ms: Option<f32>,
    pub comp_release_ms: Option<f32>,
}

impl EffectPatch {
    pub fn apply_to(&self, fx: &mut EffectChain) -> anyhow::Result<()> {
        if let Some(v) = self.reverb {
            fx.reverb = clamp_finite("reverb", v, 0.0, 1.0)?;
        }
        if let Some(v) = self.chorus {
            fx.chorus = clamp_finite("chorus", v, 0.0, 1.0)?;
        }
        if let Some(v) = self.cutoff {
            fx.cutoff = clamp_finite("cutoff", v, 0.0, 1.0)?;
        }
        if let Some(v) = self.resonance {
            fx.resonance = clamp_finite("resonance", v, 0.0, 1.0)?;
        }
        if let Some(v) = self.lfo_depth {
            fx.lfo_depth = clamp_finite("lfo_depth", v, 0.0, 1.0)?;
        }
        if let Some(v) = self.send_delay {
            fx.send_delay = clamp_finite("send_delay", v, 0.0, 1.0)?;
        }
        if let Some(v) = self.delay_time_ms {
            fx.delay_time_ms = v.clamp(0, 2000);
        }
        if let Some(v) = self.delay_feedback {
            fx.delay_feedback = clamp_finite("delay_feedback", v, 0.0, 0.95)?;
        }
        if let Some(v) = self.delay_mix {
            fx.delay_mix = clamp_finite("delay_mix", v, 0.0, 1.0)?;
        }
        if let Some(v) = self.drive {
            fx.drive = clamp_finite("drive", v, 0.0, 1.0)?;
        }
        if let Some(v) = self.eq_low_gain {
            fx.eq_low_gain = clamp_finite("eq_low_gain", v, -12.0, 12.0)?;
        }
        if let Some(v) = self.eq_mid_gain {
            fx.eq_mid_gain = clamp_finite("eq_mid_gain", v, -12.0, 12.0)?;
        }
        if let Some(v) = self.eq_high_gain {
            fx.eq_high_gain = clamp_finite("eq_high_gain", v, -12.0, 12.0)?;
        }
        if let Some(v) = self.eq_mid_freq {
            fx.eq_mid_freq = clamp_finite("eq_mid_freq", v, 200.0, 8000.0)?;
        }
        if let Some(v) = self.comp_threshold {
            fx.comp_threshold = clamp_finite("comp_threshold", v, -60.0, 0.0)?;
        }
        if let Some(v) = self.comp_ratio {
            fx.comp_ratio = clamp_finite("comp_ratio", v, 1.0, 20.0)?;
        }
        if let Some(v) = self.comp_attack_ms {
            fx.comp_attack_ms = clamp_finite("comp_attack_ms", v, 0.5, 100.0)?;
        }
        if let Some(v) = self.comp_release_ms {
            fx.comp_release_ms = clamp_finite("comp_release_ms", v, 10.0, 1000.0)?;
        }
        Ok(())
    }
}

/// Sparse patch for `ReverbReturn`; `None` preserves the existing value.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReverbReturnPatch {
    pub gain: Option<f32>,
    pub muted: Option<bool>,
    pub room_size: Option<f32>,
    pub damping: Option<f32>,
    pub width: Option<f32>,
    pub predelay_ms: Option<u32>,
    pub low_cut_hz: Option<f32>,
    pub high_cut_hz: Option<f32>,
}

impl ReverbReturnPatch {
    pub fn apply_to(&self, reverb: &mut ReverbReturn) -> anyhow::Result<()> {
        if let Some(v) = self.gain {
            reverb.gain = clamp_finite("reverb.gain", v, 0.0, 1.25)?;
        }
        if let Some(v) = self.muted {
            reverb.muted = v;
        }
        if let Some(v) = self.room_size {
            reverb.room_size = clamp_finite("reverb.room_size", v, 0.0, 1.0)?;
        }
        if let Some(v) = self.damping {
            reverb.damping = clamp_finite("reverb.damping", v, 0.0, 1.0)?;
        }
        if let Some(v) = self.width {
            reverb.width = clamp_finite("reverb.width", v, 0.0, 1.0)?;
        }
        if let Some(v) = self.predelay_ms {
            reverb.predelay_ms = v.clamp(0, 250);
        }
        if let Some(v) = self.low_cut_hz {
            reverb.low_cut_hz = clamp_finite("reverb.low_cut_hz", v, 0.0, 2000.0)?;
        }
        if let Some(v) = self.high_cut_hz {
            reverb.high_cut_hz = clamp_finite("reverb.high_cut_hz", v, 500.0, 20000.0)?;
        }
        Ok(())
    }
}

/// Sparse patch for `DelayReturn`; `None` preserves the existing value.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DelayReturnPatch {
    pub gain: Option<f32>,
    pub muted: Option<bool>,
    pub time_ms: Option<u32>,
    pub feedback: Option<f32>,
    pub sync: Option<EchoDivision>,
    pub mode: Option<EchoMode>,
    pub low_cut_hz: Option<f32>,
    pub high_cut_hz: Option<f32>,
    pub width: Option<f32>,
    pub modulation_ms: Option<f32>,
    pub modulation_hz: Option<f32>,
}

impl DelayReturnPatch {
    pub fn apply_to(&self, delay: &mut DelayReturn) -> anyhow::Result<()> {
        if let Some(v) = self.gain {
            delay.gain = clamp_finite("delay.gain", v, 0.0, 1.25)?;
        }
        if let Some(v) = self.muted {
            delay.muted = v;
        }
        if let Some(v) = self.time_ms {
            if self.sync.is_none() {
                delay.sync = None;
            }
            delay.time_ms = v.clamp(1, 12000);
        }
        if let Some(v) = self.feedback {
            delay.feedback = clamp_finite("delay.feedback", v, 0.0, 0.95)?;
        }
        if let Some(v) = self.sync {
            delay.sync = Some(v);
        }
        if let Some(v) = self.mode {
            delay.mode = v;
        }
        if let Some(v) = self.low_cut_hz {
            delay.low_cut_hz = clamp_finite("delay.low_cut_hz", v, 0.0, 2000.0)?;
        }
        if let Some(v) = self.high_cut_hz {
            delay.high_cut_hz = clamp_finite("delay.high_cut_hz", v, 500.0, 20000.0)?;
        }
        if let Some(v) = self.width {
            delay.width = clamp_finite("delay.width", v, 0.0, 1.0)?;
        }
        if let Some(v) = self.modulation_ms {
            delay.modulation_ms = clamp_finite("delay.modulation_ms", v, 0.0, 20.0)?;
        }
        if let Some(v) = self.modulation_hz {
            delay.modulation_hz = clamp_finite("delay.modulation_hz", v, 0.05, 8.0)?;
        }
        Ok(())
    }
}

/// Sparse patch for shared `Returns` buses; `None` preserves existing settings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReturnsPatch {
    pub reverb: Option<ReverbReturnPatch>,
    pub delay: Option<DelayReturnPatch>,
}

impl ReturnsPatch {
    pub fn apply_to(&self, returns: &mut Returns) -> anyhow::Result<()> {
        if let Some(reverb) = &self.reverb {
            reverb.apply_to(&mut returns.reverb)?;
        }
        if let Some(delay) = &self.delay {
            delay.apply_to(&mut returns.delay)?;
        }
        Ok(())
    }
}

fn has_covering_piano_roll(
    project: &Project,
    track_id: &str,
    start_bar: u32,
    end_bar: u32,
) -> bool {
    let tpb = project.ticks_per_bar();
    let sel_start = start_bar.saturating_mul(tpb);
    let sel_end = end_bar.saturating_mul(tpb);
    if project.arrangement.is_empty() {
        return project
            .tracks
            .iter()
            .find(|t| t.id == track_id && t.track_type != TrackType::Audio)
            .and_then(|t| t.patterns.first())
            .and_then(|pid| project.patterns.iter().find(|p| p.id() == pid))
            .is_some_and(|p| matches!(p, Pattern::PianoRoll(_)));
    }
    let mut matches = project.arrangement.iter().filter(|slot| {
        if slot.track != track_id {
            return false;
        }
        let Some(pat) = project.patterns.iter().find(|p| p.id() == slot.pattern) else {
            return false;
        };
        let slot_start = slot.bar.saturating_mul(tpb).saturating_add(slot.offset_ticks);
        let slot_len = slot
            .len_bars
            .map(|b| b.saturating_mul(tpb))
            .unwrap_or_else(|| crate::sequencer::engine::pattern_length_ticks(pat));
        let slot_end = slot_start.saturating_add(slot_len);
        slot_start < sel_end && slot_end > sel_start
    });
    let Some(slot) = matches.next() else {
        return false;
    };
    if matches.next().is_some() || slot.offset_ticks != 0 {
        return false;
    }
    let Some(pat) = project.patterns.iter().find(|p| p.id() == slot.pattern) else {
        return false;
    };
    let slot_start = slot.bar.saturating_mul(tpb);
    let slot_len = slot
        .len_bars
        .map(|b| b.saturating_mul(tpb))
        .unwrap_or_else(|| crate::sequencer::engine::pattern_length_ticks(pat));
    let slot_end = slot_start.saturating_add(slot_len);
    matches!(pat, Pattern::PianoRoll(_)) && slot_start <= sel_start && slot_end >= sel_end
}

fn apply_swing_to_track(
    project: &mut Project,
    track_id: &str,
    start_bar: u32,
    end_bar: u32,
    swing: f32,
) -> anyhow::Result<()> {
    use crate::project::phrase::{isolate_and_transform_phrase, PhraseTransform};

    let apply_single = |proj: &mut Project, s_bar: u32, e_bar: u32| -> anyhow::Result<()> {
        let outcome = isolate_and_transform_phrase(
            proj,
            track_id,
            s_bar,
            e_bar,
            &[],
            true,
            &PhraseTransform::Transpose { semitones: 0 },
        )?;
        let mut next = outcome.project;
        let Some(Pattern::PianoRoll(pr)) = next
            .patterns
            .iter_mut()
            .find(|p| p.id() == outcome.isolated_pattern_id)
        else {
            anyhow::bail!(
                "isolated pattern '{}' is missing or not a piano roll",
                outcome.isolated_pattern_id
            );
        };
        pr.swing = Some(swing);
        *proj = next;
        Ok(())
    };

    if project.arrangement.is_empty() {
        return apply_single(project, start_bar, end_bar);
    }

    let tpb = project.ticks_per_bar().max(1);
    let sel_start = start_bar.saturating_mul(tpb);
    let sel_end = end_bar.saturating_mul(tpb);
    let mut overlapping: Vec<(u32, u32, u32)> = project
        .arrangement
        .iter()
        .filter(|slot| slot.track == track_id)
        .filter_map(|slot| {
            let pat = project.patterns.iter().find(|p| p.id() == slot.pattern)?;
            let slot_start = slot.bar.saturating_mul(tpb).saturating_add(slot.offset_ticks);
            let slot_len = slot
                .len_bars
                .map(|b| b.saturating_mul(tpb))
                .unwrap_or_else(|| crate::sequencer::engine::pattern_length_ticks(pat));
            let slot_end = slot_start.saturating_add(slot_len);
            (slot_start < sel_end && slot_end > sel_start)
                .then_some((slot_start, slot_end, slot.offset_ticks))
        })
        .collect();

    if overlapping.len() <= 1 {
        return apply_single(project, start_bar, end_bar);
    }

    overlapping.sort_by_key(|(s, e, _)| (*s, *e));
    for (slot_start, slot_end, offset_ticks) in &overlapping {
        anyhow::ensure!(
            *offset_ticks == 0 && slot_start % tpb == 0 && slot_end % tpb == 0,
            "cannot apply swing across non-bar-aligned clip on '{track_id}' covering bars {start_bar}..{end_bar}"
        );
    }
    anyhow::ensure!(
        overlapping[0].0 <= sel_start && overlapping.last().unwrap().1 >= sel_end,
        "clips on '{track_id}' only partially cover bars {start_bar}..{end_bar}"
    );
    for pair in overlapping.windows(2) {
        anyhow::ensure!(
            pair[1].0 == pair[0].1,
            "clips on '{track_id}' must contiguously cover bars {start_bar}..{end_bar} without gaps or overlaps"
        );
    }

    let sub_ranges: Vec<(u32, u32)> = overlapping
        .into_iter()
        .map(|(slot_start, slot_end, _)| {
            (
                (slot_start / tpb).max(start_bar),
                (slot_end / tpb).min(end_bar),
            )
        })
        .collect();
    let mut working = project.clone();
    for (sub_start, sub_end) in sub_ranges {
        apply_single(&mut working, sub_start, sub_end)?;
    }
    *project = working;
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Edit {
    /// Draft-only. The host supplies the exact player and occurrence from the cue.
    CuePart {
        part: Box<crate::composition::Part>,
    },
    /// One-based inclusive display bars. Expand on the host against the checked revision.
    Compose {
        bars: [u32; 2],
        parts: Vec<crate::composition::Part>,
    },
    /// One-based inclusive display bars for rolling jam edits; trims edge-crossing
    /// clips and replaces interior overlaps while preserving outside bars verbatim.
    ComposeHorizon {
        bars: [u32; 2],
        parts: Vec<crate::composition::Part>,
    },
    Replace {
        project: Project,
    },
    Tempo {
        bpm: f64,
    },
    Track {
        id: String,
        volume: Option<f32>,
        pan: Option<f32>,
        muted: Option<bool>,
    },
    ClapParam {
        uid: String,
        param_id: u32,
        value: f64,
    },
    RemoveTrack {
        id: String,
    },
    AddPianoRoll {
        track_id: String,
        pattern_id: String,
        name: String,
        bars: u8,
        notes: Vec<Note>,
    },
    SetNotes {
        pattern_id: String,
        notes: Vec<Note>,
    },
    /// Add a clip or replace the clip at this exact position. Other clips
    /// remain in place, including clips that happen to overlap this one.
    PlaceClip {
        track_id: String,
        pattern_id: String,
        bar: u32,
        #[serde(default)]
        offset_ticks: u32,
        len_bars: Option<u32>,
        #[serde(default = "default_clip_gain")]
        gain: f32,
    },
    RemoveClip {
        track_id: String,
        bar: u32,
        #[serde(default)]
        offset_ticks: u32,
    },
    ResizeClip {
        track_id: String,
        bar: u32,
        #[serde(default)]
        offset_ticks: u32,
        len_bars: u32,
    },
    SetClipGain {
        track_id: String,
        bar: u32,
        #[serde(default)]
        offset_ticks: u32,
        gain: f32,
    },
    MoveClipOffset {
        track_id: String,
        source_bar: u32,
        #[serde(default)]
        source_offset_ticks: u32,
        dest_bar: u32,
        #[serde(default)]
        dest_offset_ticks: u32,
    },
    /// I2 · Replace section markers (checked annotation edit).
    SetSections {
        sections: Vec<crate::project::SectionMarker>,
    },
    /// I2 · Replace chord changes (checked annotation edit).
    SetChords {
        chords: Vec<crate::project::ChordChange>,
    },
    /// Isolate zero-based `[start_bar, end_bar)` on matching piano-roll clips and
    /// write per-pattern `swing` without mutating `ProjectMeta.swing`.
    Swing {
        track_id: Option<String>,
        start_bar: u32,
        end_bar: u32,
        swing: f32,
    },
    /// Insert or replace a tempo change point at `tick`, keeping `tempo_changes` sorted.
    AddTempoChange {
        tick: u32,
        bpm: f64,
        ramp: bool,
    },
    /// Patch a subset of a track's `EffectChain` fields.
    TrackEffects {
        id: String,
        patch: EffectPatch,
    },
    /// Patch a subset of shared `Returns` bus fields.
    Returns {
        patch: ReturnsPatch,
    },
    /// Replace the project's transport loop/punch region.
    LoopRegion(LoopRegion),
}

fn default_clip_gain() -> f32 { 1.0 }

impl Edit {
    pub(crate) fn apply(&self, project: &mut Project) -> anyhow::Result<()> {
        use anyhow::{ensure, Context};
        match self {
            Self::CuePart { .. } => anyhow::bail!("cue_part requires a claimed cue"),
            Self::Compose { bars, parts } => crate::composition::apply_staged(project, *bars, parts)?,
            Self::ComposeHorizon { bars, parts } => {
                crate::composition::apply_staged_horizon(project, *bars, parts)?
            }
            Self::Replace {
                project: replacement,
            } => *project = replacement.clone(),
            Self::Tempo { bpm } => project.project.bpm = *bpm,
            Self::Track {
                id,
                volume,
                pan,
                muted,
            } => {
                let track = project
                    .tracks
                    .iter_mut()
                    .find(|track| &track.id == id)
                    .with_context(|| format!("missing track {id}"))?;
                if let Some(volume) = volume {
                    track.volume = *volume;
                }
                if let Some(pan) = pan {
                    track.pan = *pan;
                }
                if let Some(muted) = muted {
                    track.muted = *muted;
                }
            }
            Self::RemoveTrack { id } => ensure!(project.remove_track(id), "missing track {id}"),
            Self::ClapParam { uid, param_id, value } => {
                ensure!(value.is_finite(), "CLAP parameter must be finite");
                ensure!(project.set_clap_param(uid, *param_id, *value), "missing CLAP slot {uid}");
            }
            Self::AddPianoRoll {
                track_id,
                pattern_id,
                name,
                bars,
                notes,
            } => {
                ensure!(
                    project.patterns.iter().all(|p| p.id() != pattern_id),
                    "pattern {pattern_id} already exists"
                );
                let tpb = project.ticks_per_bar();
                let length = u32::from(*bars) * tpb;
                ensure!(
                    notes.iter().all(|note| note.tick < length),
                    "note starts outside pattern {pattern_id}"
                );
                let track = project
                    .tracks
                    .iter_mut()
                    .find(|t| t.id == *track_id)
                    .with_context(|| format!("missing track {track_id}"))?;
                ensure!(
                    track.track_type != TrackType::Audio,
                    "cannot add a piano roll to audio track {track_id}"
                );
                track.patterns.push(pattern_id.clone());
                project.patterns.push(Pattern::PianoRoll(PianoRollPattern {
                    id: pattern_id.clone(),
                    name: name.clone(),
                    bars: *bars,
                    ticks_per_bar: tpb,
                    notes: notes.clone(),
                    legato: false,
                    cc_events: Vec::new(),
                    pitch_bends: Vec::new(),
                    legato_overlap_ticks: 0,
                    legato_max_gap_ticks: None,
                    swing: None,
                }));
            }
            Self::SetNotes { pattern_id, notes } => {
                let Some(Pattern::PianoRoll(pattern)) =
                    project.patterns.iter_mut().find(|p| p.id() == pattern_id)
                else {
                    anyhow::bail!("no piano-roll pattern '{pattern_id}'");
                };
                let length = pattern.length_ticks();
                ensure!(
                    notes.iter().all(|note| note.tick < length),
                    "note starts outside pattern {pattern_id}"
                );
                pattern.notes.clone_from(notes);
            }
            Self::PlaceClip {
                track_id,
                pattern_id,
                bar,
                offset_ticks,
                len_bars,
                gain,
            } => {
                project.place_clip_exact(
                    track_id,
                    pattern_id,
                    *bar,
                    *offset_ticks,
                    *len_bars,
                    *gain,
                )?;
            }
            Self::RemoveClip {
                track_id,
                bar,
                offset_ticks,
            } => {
                project.remove_clip_exact(track_id, *bar, *offset_ticks)?;
            }
            Self::ResizeClip {
                track_id,
                bar,
                offset_ticks,
                len_bars,
            } => {
                project.resize_clip_exact(track_id, *bar, *offset_ticks, *len_bars)?;
            }
            Self::SetClipGain {
                track_id,
                bar,
                offset_ticks,
                gain,
            } => {
                project.set_clip_gain_exact(track_id, *bar, *offset_ticks, *gain)?;
            }
            Self::MoveClipOffset {
                track_id,
                source_bar,
                source_offset_ticks,
                dest_bar,
                dest_offset_ticks,
            } => {
                project.move_clip_offset_exact(
                    track_id,
                    *source_bar,
                    *source_offset_ticks,
                    *dest_bar,
                    *dest_offset_ticks,
                )?;
            }
            Self::SetSections { sections } => {
                project.sections.clone_from(sections);
            }
            Self::SetChords { chords } => {
                project.chords.clone_from(chords);
            }
            Self::Swing {
                track_id,
                start_bar,
                end_bar,
                swing,
            } => {
                ensure!(
                    start_bar < end_bar,
                    "swing range requires start_bar < end_bar (got {start_bar}..{end_bar})"
                );
                let clamped = clamp_finite("swing", *swing, 0.0, 1.0)?;
                match track_id {
                    Some(tid) => {
                        ensure!(
                            project.tracks.iter().any(|t| t.id == *tid),
                            "missing track {tid}"
                        );
                        apply_swing_to_track(project, tid, *start_bar, *end_bar, clamped)?;
                    }
                    None => {
                        let targets: Vec<String> = project
                            .tracks
                            .iter()
                            .filter(|t| {
                                t.track_type != TrackType::Audio
                                    && has_covering_piano_roll(project, &t.id, *start_bar, *end_bar)
                            })
                            .map(|t| t.id.clone())
                            .collect();
                        ensure!(
                            !targets.is_empty(),
                            "no piano-roll clip covers bars {start_bar}..{end_bar}"
                        );
                        for tid in targets {
                            apply_swing_to_track(project, &tid, *start_bar, *end_bar, clamped)?;
                        }
                    }
                }
            }
            Self::AddTempoChange { tick, bpm, ramp } => {
                ensure!(
                    bpm.is_finite()
                        && (crate::musical_time::MIN_BPM..=crate::musical_time::MAX_BPM)
                            .contains(bpm),
                    "tempo change bpm {bpm} outside {}..={}",
                    crate::musical_time::MIN_BPM,
                    crate::musical_time::MAX_BPM
                );
                let point = TempoPoint {
                    tick: *tick,
                    bpm: *bpm,
                    ramp: *ramp,
                };
                if let Some(existing) = project.tempo_changes.iter_mut().find(|p| p.tick == *tick) {
                    *existing = point;
                } else {
                    ensure!(
                        project.tempo_changes.len() < crate::project::MAX_TEMPO_POINTS,
                        "too many tempo change points"
                    );
                    project.tempo_changes.push(point);
                    project.tempo_changes.sort_by_key(|p| p.tick);
                }
            }
            Self::TrackEffects { id, patch } => {
                let track = project
                    .tracks
                    .iter_mut()
                    .find(|track| &track.id == id)
                    .with_context(|| format!("missing track {id}"))?;
                patch.apply_to(&mut track.effects)?;
            }
            Self::Returns { patch } => {
                patch.apply_to(&mut project.returns)?;
            }
            Self::LoopRegion(region) => {
                project.loop_region = region.clone();
            }
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    Inspect,
    /// Inspect the session and include the latest master-output waveform.
    InspectScope,
    Batch {
        label: String,
        edits: Vec<Edit>,
    },
    Preview {
        label: String,
        edits: Vec<Edit>,
    },
    Undo,
    Redo,
    Play,
    Pause,
    Stop,
    Seek {
        tick: u32,
    },
    /// Play test notes on a track in the running engine (sound design).
    /// Edits nothing; the revision stays.
    Audition {
        track_id: String,
        notes: Vec<crate::audition::AuditionNote>,
    },
    /// SR4 · Opt-in client claim of the next queued Studio Room cue.
    ClaimCue {
        client_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cue_id: Option<String>,
    },
    /// SR4 · Opt-in client return of validated typed edits for a claimed cue.
    ReturnCueDraft {
        reply_id: String,
        cue_id: String,
        client_id: String,
        actor: String,
        label: String,
        base_revision: u64,
        base_hash: String,
        edits: Vec<Edit>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        diff_summary: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compared_render_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compared_base_render_id: Option<String>,
    },
    /// SR4 · List queued/claimed/ready Studio Room cues.
    ListCues,
    /// SR4 · Cancel a pending Studio Room cue.
    CancelCue { cue_id: String },
    /// Begin recording on `track_id` after `count_in_bars`.
    StartRecording {
        track_id: String,
        count_in_bars: u8,
    },
    /// Stop active recording and close the take gate.
    StopRecording,
    /// Persist the open project to disk.
    SaveProject,
    /// Save a labeled checkpoint snapshot of the project.
    SaveCheckpoint {
        label: String,
    },
    /// Apply `edits`, then arm recording on `track_id` at `target_device_frame`.
    ScheduledStartRecording {
        edits: Vec<Edit>,
        track_id: String,
        target_device_frame: Option<u64>,
        count_in_bars: u8,
    },
    /// Apply jam horizon edits without pushing an undo entry.
    ExtendHorizon {
        label: String,
        edits: Vec<Edit>,
    },
    /// Log a live chat/MCP activity line directly into the DAW's Live Log bar.
    LogLiveActivity {
        kind: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LiveClockSnapshot {
    pub bpm: Option<f64>,
    pub confidence: f32,
    pub locked: bool,
    pub feel: String,
    pub density: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_downbeat_frame: Option<u64>,
    pub sample_rate: u32,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    pub version: u32,
    pub operation_id: String,
    pub expected_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_document_generation: Option<u64>,
    pub command: Command,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionError {
    pub code: String,
    pub message: String,
}
impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for SessionError {}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Response {
    pub version: u32,
    pub operation_id: String,
    pub revision: u64,
    pub project_hash: String,
    pub project: Project,
    pub recent_edit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Project>,
    pub project_directory: Option<std::path::PathBuf>,
    /// File name of the open song, once it has been saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_generation: Option<u64>,
    pub engine_status: String,
    #[serde(default)]
    pub loading_audio_resources: bool,
    #[serde(default)]
    pub audio_diagnostics: Option<crate::audio::engine::AudioDiagnostics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub master_scope: Option<Vec<f32>>,
    pub applied_revision: u64,
    pub playback_tick: u32,
    pub playing: bool,
    pub error: Option<SessionError>,
    /// SR4 · Studio Room cues snapshot (additive optional field).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cues: Vec<CueEntry>,
    /// SR4 · Cue claimed by `Command::ClaimCue` (additive optional field).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_cue: Option<CueRequest>,
    /// SR5 · Shared history entries recording actor, affected bars, diff, and revision.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_history: Vec<SharedHistoryEntry>,
    /// Live host recording phase ("idle" | "armed" | "awaiting_roll" | "recording").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording_phase: Option<String>,
    /// Live guitar clock estimate from the armed audio input, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_clock: Option<LiveClockSnapshot>,
}
struct CachedReceipt {
    operation_id: String,
    encoded_request: String,
    version: u32,
    revision: u64,
    project_hash: String,
    project: Arc<Project>,
    recent_edit: String,
    preview: Option<Arc<Project>>,
    project_directory: Option<std::path::PathBuf>,
    engine_status: String,
    loading_audio_resources: bool,
    audio_diagnostics: Option<crate::audio::engine::AudioDiagnostics>,
    master_scope: Option<Vec<f32>>,
    applied_revision: u64,
    playback_tick: u32,
    playing: bool,
    error: Option<SessionError>,
}

impl CachedReceipt {
    fn to_response(&self) -> Response {
        Response {
            version: self.version,
            operation_id: self.operation_id.clone(),
            revision: self.revision,
            project_hash: self.project_hash.clone(),
            project: (*self.project).clone(),
            recent_edit: self.recent_edit.clone(),
            preview: self.preview.as_deref().cloned(),
            project_directory: self.project_directory.clone(),
            project_file: None,
            document_generation: None,
            engine_status: self.engine_status.clone(),
            loading_audio_resources: self.loading_audio_resources,
            audio_diagnostics: self.audio_diagnostics.clone(),
            master_scope: self.master_scope.clone(),
            applied_revision: self.applied_revision,
            playback_tick: self.playback_tick,
            playing: self.playing,
            error: self.error.clone(),
            cues: Vec::new(),
            claimed_cue: None,
            shared_history: Vec::new(),
            recording_phase: None,
            live_clock: None,
        }
    }
}

pub struct Session {
    pub project: Project,
    current_snapshot: Arc<Project>,
    pub revision: u64,
    pub recent_edit: String,
    pub project_directory: Option<std::path::PathBuf>,
    history: VecDeque<(String, Arc<Project>, Option<std::path::PathBuf>)>,
    future: Vec<(String, Arc<Project>, Option<std::path::PathBuf>)>,
    completed: VecDeque<CachedReceipt>,
}
impl Session {
    pub fn new(project: Project) -> anyhow::Result<Self> {
        project.validate()?;
        let current_snapshot = Arc::new(project.clone());
        Ok(Self {
            project,
            current_snapshot,
            revision: 0,
            recent_edit: "session opened".into(),
            project_directory: None,
            history: VecDeque::new(),
            future: Vec::new(),
            completed: VecDeque::new(),
        })
    }
    pub fn has_operation(&self, id: &str) -> bool {
        self.completed.iter().any(|r| r.operation_id == id)
    }

    /// Return a cached receipt for `req.operation_id` (or an
    /// `operation_id_reused` error if the ID was used for a different request).
    pub fn replay_operation(&self, req: &Request) -> Option<Response> {
        let encoded = serde_json::to_string(req).unwrap_or_default();
        self.completed
            .iter()
            .find(|r| r.operation_id == req.operation_id)
            .map(|receipt| {
                if receipt.encoded_request == encoded {
                    receipt.to_response()
                } else {
                    self.failure(
                        req,
                        "operation_id_reused",
                        "operation id was already used for another request",
                    )
                }
            })
    }

    /// Record a completed command receipt in `self.completed` (FIFO-capped at 128)
    /// so retries with the same `operation_id` replay instead of re-executing.
    pub fn cache_operation(&mut self, req: &Request, response: &Response) {
        let encoded = serde_json::to_string(req).unwrap_or_default();
        self.completed.push_back(CachedReceipt {
            operation_id: req.operation_id.clone(),
            encoded_request: encoded,
            version: response.version,
            revision: response.revision,
            project_hash: response.project_hash.clone(),
            project: Arc::clone(&self.current_snapshot),
            recent_edit: response.recent_edit.clone(),
            preview: response.preview.clone().map(Arc::new),
            project_directory: response.project_directory.clone(),
            engine_status: response.engine_status.clone(),
            loading_audio_resources: response.loading_audio_resources,
            audio_diagnostics: response.audio_diagnostics.clone(),
            master_scope: response.master_scope.clone(),
            applied_revision: response.applied_revision,
            playback_tick: response.playback_tick,
            playing: response.playing,
            error: response.error.clone(),
        });
        if self.completed.len() > 128 {
            self.completed.pop_front();
        }
    }
    pub fn snapshot(&self, operation_id: &str) -> Response {
        Response {
            version: PROTOCOL_VERSION,
            operation_id: operation_id.into(),
            revision: self.revision,
            project_hash: project_revision(&self.project).unwrap_or_default(),
            project: self.project.clone(),
            recent_edit: self.recent_edit.clone(),
            preview: None,
            project_directory: self.project_directory.clone(),
            project_file: None,
            document_generation: None,
            engine_status: "pending".into(),
            loading_audio_resources: false,
            audio_diagnostics: None,
            master_scope: None,
            applied_revision: 0,
            playback_tick: 0,
            playing: false,
            error: None,
            cues: Vec::new(),
            claimed_cue: None,
            shared_history: Vec::new(),
            recording_phase: None,
            live_clock: None,
        }
    }
    pub fn execute(&mut self, req: &Request) -> Response {
        self.execute_checked(req, |_, _| Ok(()))
    }

    /// Let the live host check a validated candidate before committing it.
    /// A `None` candidate checks whether transport may start. Pure previews
    /// never commit or invoke the host check.
    pub fn execute_checked(
        &mut self,
        req: &Request,
        check: impl FnOnce(&Project, Option<(&Project, Option<&Path>)>) -> Result<(), SessionError>,
    ) -> Response {
        let encoded = serde_json::to_string(req).unwrap_or_default();
        if let Some(receipt) = self
            .completed
            .iter()
            .find(|r| r.operation_id == req.operation_id)
        {
            if receipt.encoded_request == encoded {
                return receipt.to_response();
            }
            return self.failure(
                req,
                "operation_id_reused",
                "operation id was already used for another request",
            );
        }
        if req.version != PROTOCOL_VERSION {
            return self.failure(
                req,
                "protocol_version",
                "unsupported session protocol version",
            );
        }
        if req.operation_id.is_empty() || req.operation_id.len() > 128 {
            return self.failure(
                req,
                "invalid_operation_id",
                "operation id must contain 1–128 bytes",
            );
        }
        if !matches!(req.command, Command::Inspect | Command::InspectScope)
            && req.expected_revision != Some(self.revision)
        {
            return self.failure(
                req,
                "revision_conflict",
                "refresh the project before retrying; nothing changed",
            );
        }
        let mut preview = None;
        let result: anyhow::Result<()> = (|| {
            match &req.command {
                Command::Batch { label, edits } | Command::Preview { label, edits } => {
                    let next = self.build_candidate(edits)?;
                    if matches!(req.command, Command::Preview { .. }) {
                        preview = Some(next);
                        return Ok(());
                    }
                    check(
                        &self.project,
                        Some((&next, self.project_directory.as_deref())),
                    )?;
                    // Each transaction is exactly one undo step; no time-based
                    // coalescing across independent human/agent operations.
                    self.history.push_back((
                        label.clone(),
                        Arc::clone(&self.current_snapshot),
                        self.project_directory.clone(),
                    ));
                    if self.history.len() > 128 {
                        self.history.pop_front();
                    }
                    self.future.clear();
                    let next_arc = Arc::new(next);
                    self.project = (*next_arc).clone();
                    self.current_snapshot = next_arc;
                    self.recent_edit = label.clone();
                    self.revision += 1;
                }
                Command::ScheduledStartRecording { edits, .. } => {
                    if !edits.is_empty() {
                        let next = self.build_candidate(edits)?;
                        check(
                            &self.project,
                            Some((&next, self.project_directory.as_deref())),
                        )?;
                        let label = "scheduled jam start".to_string();
                        self.history.push_back((
                            label.clone(),
                            Arc::clone(&self.current_snapshot),
                            self.project_directory.clone(),
                        ));
                        if self.history.len() > 128 {
                            self.history.pop_front();
                        }
                        self.future.clear();
                        let next_arc = Arc::new(next);
                        self.project = (*next_arc).clone();
                        self.current_snapshot = next_arc;
                        self.recent_edit = label;
                        self.revision += 1;
                    } else {
                        check(&self.project, None)?;
                    }
                }
                Command::ExtendHorizon { label, edits } => {
                    let next = self.build_candidate(edits)?;
                    check(
                        &self.project,
                        Some((&next, self.project_directory.as_deref())),
                    )?;
                    let next_arc = Arc::new(next);
                    self.project = (*next_arc).clone();
                    self.current_snapshot = next_arc;
                    self.recent_edit = label.clone();
                    self.revision += 1;
                }
                Command::Undo => {
                    let (_, next, directory) = self
                        .history
                        .back()
                        .ok_or_else(|| anyhow::anyhow!("nothing to undo"))?;
                    check(&self.project, Some((next.as_ref(), directory.as_deref())))?;
                    let (label, project_arc, directory) = self
                        .history
                        .pop_back()
                        .ok_or_else(|| anyhow::anyhow!("nothing to undo"))?;
                    self.future.push((
                        label.clone(),
                        Arc::clone(&self.current_snapshot),
                        self.project_directory.clone(),
                    ));
                    self.project_directory = directory;
                    self.project = (*project_arc).clone();
                    self.current_snapshot = project_arc;
                    self.recent_edit = format!("undo: {label}");
                    self.revision += 1;
                }
                Command::Redo => {
                    let (_, next, directory) = self
                        .future
                        .last()
                        .ok_or_else(|| anyhow::anyhow!("nothing to redo"))?;
                    check(&self.project, Some((next.as_ref(), directory.as_deref())))?;
                    let (label, project_arc, directory) = self
                        .future
                        .pop()
                        .ok_or_else(|| anyhow::anyhow!("nothing to redo"))?;
                    self.history.push_back((
                        label.clone(),
                        Arc::clone(&self.current_snapshot),
                        self.project_directory.clone(),
                    ));
                    self.project_directory = directory;
                    self.project = (*project_arc).clone();
                    self.current_snapshot = project_arc;
                    self.recent_edit = format!("redo: {label}");
                    self.revision += 1;
                }
                Command::Audition { track_id, notes } => {
                    anyhow::ensure!(
                        self.project.tracks.iter().any(|t| &t.id == track_id),
                        "missing track {track_id}"
                    );
                    crate::audition::validate_notes(notes).map_err(anyhow::Error::msg)?;
                }
                Command::Play => check(&self.project, None)?,
                _ => {}
            }
            Ok(())
        })();
        if let Err(e) = result {
            if let Some(error) = e.downcast_ref::<SessionError>() {
                return self.failure(req, &error.code, &error.message);
            }
            return self.failure(req, "invalid_edit", &e.to_string());
        }
        let mut response = self.snapshot(&req.operation_id);
        let preview_arc = preview.map(Arc::new);
        response.preview = preview_arc.as_deref().cloned();
        if !matches!(
            req.command,
            Command::Inspect
                | Command::InspectScope
                | Command::ListCues
                | Command::ClaimCue { .. }
                | Command::ReturnCueDraft { .. }
                | Command::CancelCue { .. }
        ) {
            self.completed.push_back(CachedReceipt {
                operation_id: req.operation_id.clone(),
                encoded_request: encoded,
                version: response.version,
                revision: response.revision,
                project_hash: response.project_hash.clone(),
                project: Arc::clone(&self.current_snapshot),
                recent_edit: response.recent_edit.clone(),
                preview: preview_arc,
                project_directory: response.project_directory.clone(),
                engine_status: response.engine_status.clone(),
                loading_audio_resources: response.loading_audio_resources,
                audio_diagnostics: response.audio_diagnostics.clone(),
                master_scope: response.master_scope.clone(),
                applied_revision: response.applied_revision,
                playback_tick: response.playback_tick,
                playing: response.playing,
                error: response.error.clone(),
            });
            if self.completed.len() > 128 {
                self.completed.pop_front();
            }
        }
        response
    }
    fn build_candidate(&self, edits: &[Edit]) -> anyhow::Result<Project> {
        anyhow::ensure!(
            !edits.is_empty() && edits.len() <= 256,
            "batch needs 1–256 edits"
        );
        // Allow compose edits alongside non-compose edits (Swing, Track, etc.)
        // and disjoint compose ranges on the same track, while rejecting
        // overlapping compose ranges on the same track within one batch.
        let mut composed_ranges: Vec<(&str, u32, u32)> = Vec::new();
        for edit in edits {
            let (bars, parts) = match edit {
                Edit::Compose { bars, parts } | Edit::ComposeHorizon { bars, parts } => {
                    (*bars, parts.as_slice())
                }
                _ => continue,
            };
            for part in parts {
                if composed_ranges.iter().any(|&(track, a, b)| {
                    track == part.track.as_str() && bars[0] <= b && bars[1] >= a
                }) {
                    anyhow::bail!(
                        "overlapping compose ranges for {} in one batch",
                        part.track
                    );
                }
                composed_ranges.push((part.track.as_str(), bars[0], bars[1]));
            }
        }
        let mut next = self.project.clone();
        for edit in edits {
            edit.apply(&mut next)?;
        }
        next.validate()?;
        Ok(next)
    }

    /// Validate and apply edits atomically, bump `revision`, and skip undo history.
    pub fn apply_silent(&mut self, edits: &[Edit]) -> anyhow::Result<()> {
        let next = self.build_candidate(edits)?;
        let next_arc = Arc::new(next);
        self.project = (*next_arc).clone();
        self.current_snapshot = next_arc;
        self.revision += 1;
        Ok(())
    }

    pub fn undo_len(&self) -> usize {
        self.history.len()
    }
    fn failure(&self, req: &Request, code: &str, message: &str) -> Response {
        let mut r = self.snapshot(&req.operation_id);
        r.error = Some(SessionError {
            code: code.into(),
            message: message.into(),
        });
        r
    }
}

// ── H1: Immutable-base variation drafts (never mutate song, file, or undo) ───

fn default_preserve_outside() -> bool {
    true
}

/// Exact arranged clip reference `(track_id, bar, offset_ticks)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipRef {
    pub track_id: String,
    pub bar: u32,
    #[serde(default)]
    pub offset_ticks: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariationConstraints {
    pub label: String,
    #[serde(default)]
    pub prompt: String,
    /// Tracks that must remain 100% event-identical to the base project.
    #[serde(default)]
    pub protected_track_ids: Vec<String>,
    /// Keep target tracks' scheduled events outside `[start_bar, end_bar)` identical.
    #[serde(default = "default_preserve_outside")]
    pub preserve_outside_range: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariationBinding {
    pub document_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_revision: Option<u64>,
    pub base_hash: String,
    pub track_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clip_refs: Vec<ClipRef>,
    pub start_bar: u32,
    pub end_bar: u32,
    pub constraints: VariationConstraints,
}

#[derive(Clone, Debug)]
pub struct VariationDraft {
    pub id: String,
    pub binding: VariationBinding,
    /// Shared immutable base project across all drafts from the same `base_hash`.
    pub base_project: Arc<Project>,
    /// Mutable draft copy; never applied to the live session or saved song until accepted.
    pub draft_project: Project,
    pub draft_hash: String,
    /// `(track_id, isolated_pattern_id)` created when isolating a repeat via `transform_phrase`.
    pub isolated_patterns: Vec<(String, String)>,
    /// Render job ID that last compared this draft (used by H3/H5).
    pub compared_render_id: Option<String>,
    /// Base render job ID paired in that comparison (used by H3/H5).
    pub compared_base_render_id: Option<String>,
    /// Optional parent draft IDs when combining two takes (H7).
    pub source_draft_ids: Vec<String>,
    /// Ordered phrase transforms `(track_id, start_bar, end_bar, transform)` applied to this draft (for H5 rebuild).
    pub applied_transforms: Vec<(String, u32, u32, crate::project::phrase::PhraseTransform)>,
}

impl VariationDraft {
    /// True when the open document, document generation, revision, or project hash
    /// no longer match what this draft was created against.
    pub fn is_stale(
        &self,
        document_id: &str,
        document_generation: Option<u64>,
        revision: Option<u64>,
        project_hash: &str,
    ) -> bool {
        self.binding.document_id != document_id
            || self.binding.document_generation != document_generation
            || self.binding.base_revision != revision
            || self.binding.base_hash != project_hash
    }
}

/// Last valid controlled comparison record retained when a subsequent
/// comparison is incomplete, cancelled, or fails.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparisonRecord {
    pub id: String,
    pub base_hash: String,
    pub base_render_id: String,
    pub start_bar: u32,
    pub end_bar: u32,
    pub draft_render_ids: Vec<(String, String, String)>, // (variation_id, draft_hash, render_id)
}

/// In-memory store of variation drafts sharing immutable `Arc<Project>` bases.
/// Creating, transforming, or discarding drafts never modifies the live session,
/// saved `.daw.json` bytes, or undo stack.
#[derive(Default)]
pub struct VariationStore {
    base_pool: std::collections::HashMap<String, Arc<Project>>,
    drafts: std::collections::BTreeMap<String, VariationDraft>,
    pub last_valid_comparison: Option<ComparisonRecord>,
}

impl VariationStore {
    #[allow(clippy::too_many_arguments)]
    pub fn create_variation(
        &mut self,
        id: String,
        document_id: String,
        document_generation: Option<u64>,
        base_revision: Option<u64>,
        base_project: Project,
        track_ids: Vec<String>,
        clip_refs: Vec<ClipRef>,
        start_bar: u32,
        end_bar: u32,
        constraints: VariationConstraints,
    ) -> anyhow::Result<&VariationDraft> {
        use anyhow::ensure;
        ensure!(!id.trim().is_empty(), "variation id must not be empty");
        ensure!(
            !self.drafts.contains_key(&id),
            "variation '{id}' already exists"
        );
        base_project.validate()?;
        let song_bars = base_project.song_bars();
        ensure!(
            start_bar < end_bar,
            "variation range requires start_bar < end_bar (got {start_bar}..{end_bar})"
        );
        ensure!(
            start_bar < song_bars,
            "variation start_bar {start_bar} is past song end ({song_bars} bars)"
        );
        ensure!(!track_ids.is_empty(), "provide at least one target track_id");
        let mut dedup_tracks = Vec::with_capacity(track_ids.len());
        for tid in track_ids {
            ensure!(
                base_project.tracks.iter().any(|t| t.id == tid),
                "unknown target track '{tid}'"
            );
            if !dedup_tracks.contains(&tid) {
                dedup_tracks.push(tid);
            }
        }
        for pid in &constraints.protected_track_ids {
            ensure!(
                base_project.tracks.iter().any(|t| t.id == *pid),
                "unknown protected track '{pid}'"
            );
            ensure!(
                !dedup_tracks.contains(pid),
                "track '{pid}' cannot be both a target and protected"
            );
        }
        for cref in &clip_refs {
            ensure!(
                base_project.tracks.iter().any(|t| t.id == cref.track_id),
                "clip reference targets unknown track '{}'",
                cref.track_id
            );
            ensure!(
                base_project
                    .find_exact_clip(&cref.track_id, cref.bar, cref.offset_ticks)
                    .is_ok(),
                "no clip at {}@bar{}+{}t",
                cref.track_id,
                cref.bar,
                cref.offset_ticks
            );
        }

        let base_hash = project_revision(&base_project)?;
        let shared_base = Arc::clone(
            self.base_pool
                .entry(base_hash.clone())
                .or_insert_with(|| Arc::new(base_project.clone())),
        );
        let binding = VariationBinding {
            document_id,
            document_generation,
            base_revision,
            base_hash: base_hash.clone(),
            track_ids: dedup_tracks,
            clip_refs,
            start_bar,
            end_bar,
            constraints,
        };
        let draft = VariationDraft {
            id: id.clone(),
            binding,
            base_project: shared_base,
            draft_project: base_project,
            draft_hash: base_hash,
            isolated_patterns: Vec::new(),
            compared_render_id: None,
            compared_base_render_id: None,
            source_draft_ids: Vec::new(),
            applied_transforms: Vec::new(),
        };
        self.drafts.insert(id.clone(), draft);
        Ok(self.drafts.get(&id).expect("inserted"))
    }

    pub fn get(&self, id: &str) -> Option<&VariationDraft> {
        self.drafts.get(id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut VariationDraft> {
        self.drafts.get_mut(id)
    }

    pub fn insert_draft(&mut self, draft: VariationDraft) -> anyhow::Result<&VariationDraft> {
        anyhow::ensure!(
            !self.drafts.contains_key(&draft.id),
            "variation '{}' already exists",
            draft.id
        );
        self.base_pool
            .entry(draft.binding.base_hash.clone())
            .or_insert_with(|| Arc::clone(&draft.base_project));
        let id = draft.id.clone();
        self.drafts.insert(id.clone(), draft);
        Ok(self.drafts.get(&id).expect("inserted"))
    }

    pub fn discard(&mut self, id: &str) -> bool {
        let removed = self.drafts.remove(id).is_some();
        if removed {
            self.base_pool
                .retain(|hash, _| self.drafts.values().any(|d| d.binding.base_hash == *hash));
        }
        removed
    }

    pub fn iter(&self) -> impl Iterator<Item = &VariationDraft> {
        self.drafts.values()
    }

    pub fn len(&self) -> usize {
        self.drafts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.drafts.is_empty()
    }
}

// ── SR3 / SR4 / SR5 · Studio Room cue queue types & typed-edit validation ────

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CueScope {
    #[default]
    ThisOccurrence,
    AllRepeats,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CueStatus {
    Preparing,
    Queued,
    Claimed,
    DraftReady,
    Auditioning,
    Kept,
    Applied,
    Superseded,
    Cancelled,
    Expired,
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CueRequest {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_generation: Option<u64>,
    pub base_revision: u64,
    pub base_hash: String,
    pub track_id: String,
    pub track_name: String,
    pub start_bar: u32,
    pub end_bar: u32,
    #[serde(default)]
    pub scope: CueScope,
    #[serde(default)]
    pub repeat_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guide_track_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_track_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub comments_context: Vec<String>,
    pub prompt: String,
    pub created_epoch_ms: u64,
    pub timeout_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CueDraftReply {
    pub reply_id: String,
    pub cue_id: String,
    pub client_id: String,
    pub actor: String,
    pub label: String,
    pub base_revision: u64,
    pub base_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_generation: Option<u64>,
    pub edits: Vec<Edit>,
    pub draft_project: Project,
    pub draft_hash: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diff_summary: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compared_render_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compared_base_render_id: Option<String>,
    pub status: CueStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_revision: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CueEntry {
    pub request: CueRequest,
    pub status: CueStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drafts: Vec<CueDraftReply>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// SR5 · Shared history record tying actor, affected bars, diff, and revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedHistoryEntry {
    pub revision: u64,
    pub actor: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affected_bars: Option<[u32; 2]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diff_summary: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cue_id: Option<String>,
}

/// SR4 · Validate typed edits returned for a Studio Room cue against the pinned
/// base project, target track ID, bar range, locked/protected tracks, and pattern
/// reuse boundaries. Rejects `Edit::Replace`, edits outside the target track or
/// range, protected-track mutations, and unintended edits to other repeats when
/// `scope == CueScope::ThisOccurrence`.
pub fn validate_cue_draft_edits(
    base: &Project,
    req: &CueRequest,
    edits: &[Edit],
) -> anyhow::Result<Project> {
    use anyhow::{bail, ensure};
    ensure!(!edits.is_empty(), "cue draft must contain at least one typed edit");
    ensure!(edits.len() <= 256, "cue draft exceeds 256 typed edits");
    ensure!(
        req.start_bar < req.end_bar,
        "cue range requires start_bar < end_bar"
    );
    ensure!(
        base.tracks.iter().any(|t| t.id == req.track_id),
        "cue target track '{}' no longer exists",
        req.track_id
    );
    ensure!(
        !req.protected_track_ids.iter().any(|p| p == &req.track_id),
        "cue target track '{}' is locked/protected",
        req.track_id
    );

    if let [Edit::CuePart { part }] = edits {
        ensure!(req.scope == CueScope::ThisOccurrence && part.track == req.track_id,
            "compact replies must target this player and this occurrence");
        if let Some(guide) = &part.follow {
            let id = if guide == "kick" {
                &base.tracks.iter().find(|t| t.track_type == TrackType::Drum)
                    .ok_or_else(|| anyhow::anyhow!("missing drum guide"))?.id
            } else {
                guide
            };
            ensure!(req.guide_track_ids.contains(id), "guide is not pinned to the cue");
        }
        let mut target = (**part).clone();
        // Only replace within the private candidate. The queue still requires
        // playback confirmation and a checked Keep to publish this change.
        target.replace = true;
        return crate::composition::compose(base.clone(), [req.start_bar + 1, req.end_bar], &[target]);
    }

    // Player cues cannot authorize track-wide controls. For a complete
    // repeat within a longer slot the host owns the split, never the client.
    let tpb = base.ticks_per_bar();
    let lo = req.start_bar.checked_mul(tpb).ok_or_else(|| anyhow::anyhow!("cue start overflow"))?;
    let hi = req.end_bar.checked_mul(tpb).ok_or_else(|| anyhow::anyhow!("cue end overflow"))?;
    let mut slots = base.arrangement.iter().filter(|slot| {
        if slot.track != req.track_id { return false; }
        let start = slot.bar.saturating_mul(tpb).saturating_add(slot.offset_ticks);
        let length = slot.len_bars.map(|b| b.saturating_mul(tpb)).or_else(||
            base.patterns.iter().find(|p| p.id() == slot.pattern)
                .map(crate::sequencer::engine::pattern_length_ticks)
        ).unwrap_or(0);
        start < hi && start.saturating_add(length) > lo
    });
    let source = slots.next();
    if req.scope == CueScope::AllRepeats {
        let slot = source.ok_or_else(|| anyhow::anyhow!("no cued source pattern"))?;
        ensure!(matches!(edits, [Edit::SetNotes { pattern_id, .. }] if pattern_id == &slot.pattern)
            && slots.all(|other| other.pattern == slot.pattern)
            && base.arrangement.iter().all(|other| other.pattern != slot.pattern || other.track == req.track_id),
            "All repeats only permits changing notes on the cued source pattern");
    } else if let Some(slot) = source {
        let start = slot.bar.saturating_mul(tpb);
        let slot_len = slot.len_bars.map(|b| b.saturating_mul(tpb)).unwrap_or_else(|| {
            base.patterns
                .iter()
                .find(|p| p.id() == slot.pattern)
                .map(crate::sequencer::engine::pattern_length_ticks)
                .unwrap_or(0)
        });
        let end = start.saturating_add(slot_len);
        if start <= lo && end >= hi && (start < lo || end > hi) && slot.offset_ticks == 0 {
            let replacement = match edits {
                [Edit::SetNotes { pattern_id, notes }] if pattern_id == &slot.pattern => Some(notes),
                [Edit::AddPianoRoll { track_id, pattern_id, bars, notes, .. },
                 Edit::PlaceClip { track_id: dest, pattern_id: placed, bar, offset_ticks: 0, len_bars, gain }]
                    if track_id == &req.track_id && dest == track_id && placed == pattern_id
                        && *bar == req.start_bar && u32::from(*bars) == req.end_bar - req.start_bar
                        && len_bars.is_none_or(|n| n == u32::from(*bars)) && *gain == slot.gain => Some(notes),
                _ => None,
            };
            if let Some(notes) = replacement {
                use crate::project::phrase::{isolate_and_transform_phrase, PhraseTransform};
                ensure!(notes.iter().all(|n|
                    n.duration > 0 && n.tick.checked_add(n.duration).is_some_and(|t| t <= hi-lo)),
                    "notes must fit inside the cued window");
                return Ok(isolate_and_transform_phrase(
                    base, &req.track_id, req.start_bar, req.end_bar,
                    &req.protected_track_ids, true,
                    &PhraseTransform::ReplaceNotes { notes: notes.clone() },
                )?.project);
            }
            bail!("cue lies inside a longer clip. Return one SetNotes edit for its source pattern");
        }
    }

    let mut candidate = base.clone();
    let mut created_patterns: std::collections::HashSet<String> = std::collections::HashSet::new();

    for edit in edits {
        match edit {
            Edit::Compose { .. } | Edit::ComposeHorizon { .. } | Edit::CuePart { .. } => {
                bail!("send one cue_part or scoped edits")
            }
            Edit::Replace { .. } => {
                bail!("cue drafts must use typed edits, not full project replacement");
            }
            Edit::Tempo { .. }
            | Edit::AddTempoChange { .. }
            | Edit::SetSections { .. }
            | Edit::SetChords { .. }
            | Edit::LoopRegion(_) => {
                bail!("single-player cue draft cannot change song tempo, sections, chords, or loop region");
            }
            Edit::RemoveTrack { .. } => {
                bail!("single-player cue draft cannot remove tracks");
            }
            Edit::Track { .. }
            | Edit::TrackEffects { .. }
            | Edit::Returns { .. }
            | Edit::ClapParam { .. }
            | Edit::Swing { .. } => {
                bail!("player cues cannot change whole-track mix, effects, returns, swing, or plugin controls");
            }
            Edit::AddPianoRoll {
                track_id,
                pattern_id,
                ..
            } => {
                ensure!(
                    track_id == &req.track_id,
                    "cue draft attempted to add pattern on track '{track_id}' outside target '{}'",
                    req.track_id
                );
                created_patterns.insert(pattern_id.clone());
            }
            Edit::SetNotes { pattern_id, .. } => {
                let target_track = candidate
                    .tracks
                    .iter()
                    .find(|t| t.id == req.track_id)
                    .ok_or_else(|| anyhow::anyhow!("missing target track"))?;
                ensure!(
                    created_patterns.contains(pattern_id)
                        || target_track.patterns.iter().any(|p| p == pattern_id),
                    "pattern '{pattern_id}' does not belong to target track '{}'",
                    req.track_id
                );
                // If pattern is reused outside `[start_bar, end_bar)` or on another track,
                // editing it directly violates `ThisOccurrence` isolation!
                if req.scope == CueScope::ThisOccurrence && !created_patterns.contains(pattern_id) {
                    let tpb = candidate.ticks_per_bar();
                    let sel_start = req.start_bar.saturating_mul(tpb);
                    let sel_end = req.end_bar.saturating_mul(tpb);
                    ensure!(base.arrangement.iter().any(|slot| {
                        slot.pattern == *pattern_id && slot.track == req.track_id
                            && (req.start_bar..req.end_bar).contains(&slot.bar)
                    }), "pattern '{pattern_id}' is not scheduled in the cue");
                    let used_elsewhere = candidate.arrangement.iter().any(|slot| {
                        if slot.pattern != *pattern_id {
                            return false;
                        }
                        if slot.track != req.track_id {
                            return true;
                        }
                        let s = slot.bar.saturating_mul(tpb).saturating_add(slot.offset_ticks);
                        let pat_len = candidate
                            .patterns
                            .iter()
                            .find(|p| p.id() == pattern_id)
                            .map(crate::sequencer::engine::pattern_length_ticks)
                            .unwrap_or(tpb);
                        let len = slot.len_bars.map(|b| b.saturating_mul(tpb)).unwrap_or(pat_len);
                        let e = s.saturating_add(len);
                        s < sel_start || e > sel_end
                    });
                    ensure!(
                        !used_elsewhere,
                        "pattern '{pattern_id}' is reused outside bars {}..{}; isolate a new pattern (AddPianoRoll + clip swap) to preserve other repeats",
                        req.start_bar,
                        req.end_bar
                    );
                }
            }
            Edit::PlaceClip {
                track_id,
                bar,
                len_bars,
                ..
            } => {
                ensure!(
                    track_id == &req.track_id,
                    "cue draft attempted to place clip on track '{track_id}' outside target '{}'",
                    req.track_id
                );
                if req.scope == CueScope::ThisOccurrence {
                    ensure!(
                        *bar >= req.start_bar && *bar < req.end_bar,
                        "placed clip at bar {bar} lies outside cued range {}..{}",
                        req.start_bar,
                        req.end_bar
                    );
                    if let Some(len) = len_bars {
                        ensure!(
                            bar.saturating_add(*len) <= req.end_bar,
                            "placed clip {bar}..{} extends past cued range {}..{}",
                            bar.saturating_add(*len),
                            req.start_bar,
                            req.end_bar
                        );
                    }
                }
            }
            Edit::RemoveClip { track_id, bar, .. }
            | Edit::ResizeClip { track_id, bar, .. }
            | Edit::SetClipGain { track_id, bar, .. } => {
                ensure!(
                    track_id == &req.track_id,
                    "cue draft attempted to modify clip on track '{track_id}' outside target '{}'",
                    req.track_id
                );
                if req.scope == CueScope::ThisOccurrence {
                    ensure!(
                        *bar >= req.start_bar && *bar < req.end_bar,
                        "clip edit at bar {bar} lies outside cued range {}..{}",
                        req.start_bar,
                        req.end_bar
                    );
                }
            }
            Edit::MoveClipOffset {
                track_id,
                source_bar,
                dest_bar,
                ..
            } => {
                ensure!(
                    track_id == &req.track_id,
                    "cue draft attempted to move clip on track '{track_id}' outside target '{}'",
                    req.track_id
                );
                if req.scope == CueScope::ThisOccurrence {
                    ensure!(
                        *source_bar >= req.start_bar
                            && *source_bar < req.end_bar
                            && *dest_bar >= req.start_bar
                            && *dest_bar < req.end_bar,
                        "clip move {source_bar}->{dest_bar} lies outside cued range {}..{}",
                        req.start_bar,
                        req.end_bar
                    );
                }
            }
        }
        edit.apply(&mut candidate)?;
    }

    candidate.validate()?;

    // Verify zero scheduled event drift on every other track AND (for ThisOccurrence)
    // outside `[start_bar, end_bar)` on the target track.
    let tpb = base.ticks_per_bar();
    let sel_start = req.start_bar.saturating_mul(tpb);
    let sel_end = req.end_bar.saturating_mul(tpb);
    let total_ticks = base
        .song_bars()
        .max(candidate.song_bars())
        .max(req.end_bar)
        .saturating_mul(tpb);
    for tr in &base.tracks {
        if tr.id != req.track_id {
            let before = crate::project::phrase::capture_track_scheduled_events(base, &tr.id, total_ticks);
            let after = crate::project::phrase::capture_track_scheduled_events(&candidate, &tr.id, total_ticks);
            ensure!(
                before == after,
                "cue draft rejected: scheduled events changed on non-target/protected track '{}'",
                tr.id
            );
        } else if req.scope == CueScope::ThisOccurrence {
            let filter_out = |evs: Vec<crate::project::phrase::ScheduledEventTuple>| {
                evs.into_iter()
                    .filter(|ev| {
                        let t = match ev {
                            crate::project::phrase::ScheduledEventTuple::NoteOn { tick, .. }
                            | crate::project::phrase::ScheduledEventTuple::Cc { tick, .. }
                            | crate::project::phrase::ScheduledEventTuple::PitchBend { tick, .. }
                            | crate::project::phrase::ScheduledEventTuple::VolumeAuto { tick, .. } => *tick,
                        };
                        t < sel_start || t >= sel_end
                    })
                    .collect::<Vec<_>>()
            };
            let before_out = filter_out(crate::project::phrase::capture_track_scheduled_events(
                base,
                &req.track_id,
                total_ticks,
            ));
            let after_out = filter_out(crate::project::phrase::capture_track_scheduled_events(
                &candidate,
                &req.track_id,
                total_ticks,
            ));
            ensure!(
                before_out == after_out,
                "cue draft rejected: scheduled events on '{}' changed outside bars {}..{}",
                req.track_id,
                req.start_bar,
                req.end_bar
            );
        }
    }

    Ok(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quickstart_cue_changes_only_the_second_bass_pass() {
        use crate::project::phrase::{capture_track_scheduled_events, ScheduledEventTuple};
        let p: Project = serde_json::from_str(include_str!("../../../examples/quickstart.daw.json")).unwrap();
        let fixture: serde_json::Value = serde_json::from_str(include_str!("../tests/fixtures/rehearsal.json")).unwrap();
        let notes: Vec<Note> = serde_json::from_value(fixture["return"]["body"]["parts"][0]["notes"].clone()).unwrap();
        let cue = CueRequest {
            id: "b".into(), document_generation: Some(1), base_revision: 0, base_hash: String::new(),
            track_id: "bass".into(), track_name: "Bass".into(), start_bar: 4, end_bar: 8,
            scope: CueScope::ThisOccurrence, repeat_count: 2, guide_track_ids: vec!["drums".into()],
            protected_track_ids: vec!["drums".into(), "keys".into()], comments_context: vec![],
            prompt: "Remove the last pickup".into(), created_epoch_ms: 0, timeout_ms: 60000,
        };
        let volume = Edit::Track { id: "bass".into(), volume: Some(0.), pan: None, muted: None };
        assert!(validate_cue_draft_edits(&p, &cue, &[volume]).is_err());
        let direct = Edit::SetNotes { pattern_id: "bass_phrase".into(), notes: notes.clone() };
        let add = Edit::AddPianoRoll { track_id: "bass".into(), pattern_id: "second".into(), name: "B".into(), bars: 4, notes };
        let place = Edit::PlaceClip { track_id: "bass".into(), pattern_id: "second".into(), bar: 4, offset_ticks: 0, len_bars: Some(4), gain: 1. };
        for edits in [vec![direct], vec![add, place]] {
            let next = validate_cue_draft_edits(&p, &cue, &edits).unwrap();
            for id in ["bass", "drums", "keys"] {
                let mut expected = capture_track_scheduled_events(&p, id, 3840);
                if id == "bass" {
                    let len = expected.len();
                    expected.retain(|ev| !matches!(ev, ScheduledEventTuple::NoteOn { tick: 3730, pitch: 50, .. }));
                    assert_eq!(expected.len()+1, len);
                }
                assert_eq!(capture_track_scheduled_events(&next, id, 3840), expected);
            }
        }
    }

    fn request(id: &str, revision: u64, command: Command) -> Request {
        Request {
            version: 1,
            operation_id: id.into(),
            expected_revision: Some(revision),
            expected_document_generation: None,
            command,
        }
    }

    #[test]
    fn eight_bar_clip_batch_previews_and_undoes_as_one_edit() {
        let original = Project::default_project();
        let original_hash = project_revision(&original).unwrap();
        let mut session = Session::new(original).unwrap();
        let edits: Vec<Edit> = serde_json::from_value(serde_json::json!([
            {"type": "add_piano_roll", "track_id": "t2", "pattern_id": "bridge", "name": "Bridge", "bars": 8, "notes": []},
            {"type": "set_notes", "pattern_id": "bridge", "notes": [
                {"pitch": 42, "tick": 0, "duration": 120, "vel": 89},
                {"pitch": 38, "tick": 3480, "duration": 210, "vel": 77}
            ]},
            {"type": "place_clip", "track_id": "t2", "pattern_id": "bridge", "bar": 2, "offset_ticks": 60}
        ])).unwrap();
        let label = "Agent: eight-bar bridge".to_owned();
        let preview = session.execute(&request(
            "preview-bridge",
            0,
            Command::Preview {
                label: label.clone(),
                edits: edits.clone(),
            },
        ));
        let proposed = preview.preview.unwrap();
        assert_eq!(preview.revision, 0);
        assert_eq!(preview.project_hash, original_hash);
        assert_eq!(proposed.arrangement.last().unwrap().start_tick(), 1020);
        assert_eq!(proposed.arrangement.len(), 3);

        let mut invalid = edits.clone();
        invalid.push(Edit::RemoveClip {
            track_id: "t2".into(),
            bar: 2,
            offset_ticks: 0,
        });
        let rejected = session.execute(&request(
            "bad-bridge",
            0,
            Command::Batch {
                label: label.clone(),
                edits: invalid,
            },
        ));
        assert!(rejected.error.is_some());
        assert_eq!(rejected.project_hash, original_hash);
        let applied = session.execute(&request("apply-bridge", 0, Command::Batch { label, edits }));
        assert_eq!(applied.revision, 1);
        assert_eq!(applied.project_hash, project_revision(&proposed).unwrap());
        let undone = session.execute(&request("undo-bridge", 1, Command::Undo));
        assert_eq!(undone.revision, 2);
        assert_eq!(undone.project_hash, original_hash);
    }

    #[test]
    fn audition_command_keeps_revision() {
        let mut session = Session::new(Project::default_project()).unwrap();
        let note = crate::audition::AuditionNote {
            pitch: 60,
            velocity: 100,
            start_ms: 0,
            dur_ms: 500,
        };
        let ok = session.execute(&request(
            "a1",
            0,
            Command::Audition {
                track_id: "t1".into(),
                notes: vec![note],
            },
        ));
        assert!(ok.error.is_none(), "{:?}", ok.error);
        assert_eq!(session.revision, 0, "auditioning edits nothing");
        let missing = session.execute(&request(
            "a2",
            0,
            Command::Audition {
                track_id: "zz".into(),
                notes: vec![note],
            },
        ));
        assert!(missing.error.is_some());
        let bad = session.execute(&request(
            "a3",
            0,
            Command::Audition {
                track_id: "t1".into(),
                notes: vec![],
            },
        ));
        assert!(bad.error.is_some(), "invalid notes are rejected");
    }
    #[test]
    fn preview_validates_without_mutation_or_history() {
        let mut s = Session::new(Project::default_project()).unwrap();
        let r = s.execute(&request(
            "preview",
            0,
            Command::Preview {
                label: "audition".into(),
                edits: vec![Edit::Tempo { bpm: 90. }],
            },
        ));
        assert_eq!(r.revision, 0);
        assert_eq!(r.project.project.bpm, 120.);
        assert_eq!(r.preview.unwrap().project.bpm, 90.);
        assert!(s
            .execute(&request("undo", 0, Command::Undo))
            .error
            .is_some());
    }
    #[test]
    fn batches_are_atomic_conflict_checked_and_undoable() {
        let mut s = Session::new(Project::default_project()).unwrap();
        let bad = request(
            "bad",
            0,
            Command::Batch {
                label: "bad".into(),
                edits: vec![
                    Edit::Tempo { bpm: 100. },
                    Edit::RemoveTrack {
                        id: "absent".into(),
                    },
                ],
            },
        );
        assert!(s.execute(&bad).error.is_some());
        assert_eq!(s.project.project.bpm, 120.);
        let edit = request(
            "edit",
            0,
            Command::Batch {
                label: "agent".into(),
                edits: vec![Edit::Tempo { bpm: 100. }],
            },
        );
        assert_eq!(s.execute(&edit).revision, 1);
        assert_eq!(s.execute(&edit).revision, 1);
        assert!(s
            .execute(&request("stale", 0, Command::Stop))
            .error
            .is_some());
        assert!(s
            .execute(&request("undo", 1, Command::Undo))
            .error
            .is_none());
        assert_eq!(s.project.project.bpm, 120.);
        s.execute(&request("redo", 2, Command::Redo));
        assert_eq!(s.project.project.bpm, 100.);
    }

    #[test]
    fn shared_snapshots_preserve_historical_receipts_previews_directories_and_eviction() {
        let mut s = Session::new(Project::default_project()).unwrap();
        s.project_directory = Some(std::path::PathBuf::from("/dir/one"));

        // Commit 1 at rev 0 -> rev 1 (bpm 110, dir /dir/one).
        let req1 = request(
            "op-1",
            0,
            Command::Batch {
                label: "set 110".into(),
                edits: vec![Edit::Tempo { bpm: 110.0 }],
            },
        );
        let r1 = s.execute(&req1);
        assert!(r1.error.is_none());
        assert_eq!(r1.revision, 1);

        // Preview at rev 1 (proposes bpm 145, dir /dir/one).
        let prev_req = request(
            "op-prev",
            1,
            Command::Preview {
                label: "try 145".into(),
                edits: vec![Edit::Tempo { bpm: 145.0 }],
            },
        );
        let r_prev = s.execute(&prev_req);
        assert!(r_prev.error.is_none());
        assert_eq!(r_prev.revision, 1);
        assert_eq!(r_prev.preview.as_ref().unwrap().project.bpm, 145.0);

        // Switch project directory and apply a second commit (bpm 130).
        s.project_directory = Some(std::path::PathBuf::from("/dir/two"));
        let req2 = request(
            "op-2",
            1,
            Command::Batch {
                label: "set 130".into(),
                edits: vec![Edit::Tempo { bpm: 130.0 }],
            },
        );
        let r2 = s.execute(&req2);
        assert!(r2.error.is_none());
        assert_eq!(r2.revision, 2);

        // Verify history[1] (pre-req2 snapshot) shares the exact Arc<Project> with completed[0] (post-req1 receipt)!
        assert!(
            Arc::ptr_eq(&s.history[1].1, &s.completed[0].project),
            "history and cached receipt must share the immutable Arc<Project>"
        );

        // Replaying op-1 after newer edits & dir change returns yesterday's exact receipt (bpm 110, /dir/one), NEVER today's!
        let replay1 = s.execute(&req1);
        assert!(replay1.error.is_none());
        assert_eq!(replay1.revision, 1);
        assert_eq!(replay1.project.project.bpm, 110.0);
        assert_eq!(replay1.project_hash, r1.project_hash);
        assert_eq!(
            replay1.project_directory.as_deref(),
            Some(Path::new("/dir/one"))
        );

        // Replaying op-prev after newer edits still returns the original preview and project directory.
        let replay_prev = s.execute(&prev_req);
        assert!(replay_prev.error.is_none());
        assert_eq!(replay_prev.revision, 1);
        assert_eq!(replay_prev.project.project.bpm, 110.0);
        assert_eq!(replay_prev.preview.as_ref().unwrap().project.bpm, 145.0);
        assert_eq!(
            replay_prev.project_directory.as_deref(),
            Some(Path::new("/dir/one"))
        );

        // Reusing op-1 with a different payload after newer edits must fail with operation_id_reused.
        let diff_req1 = request(
            "op-1",
            0,
            Command::Batch {
                label: "different".into(),
                edits: vec![Edit::Tempo { bpm: 111.0 }],
            },
        );
        assert_eq!(
            s.execute(&diff_req1).error.unwrap().code,
            "operation_id_reused"
        );

        // Push 125 more commits -> total 128 cached receipts (op-1, op-prev, op-2, op-3..op-127).
        for idx in 3..=127u64 {
            let rev = s.revision;
            let req = request(
                &format!("op-{idx}"),
                rev,
                Command::Batch {
                    label: format!("step {idx}"),
                    edits: vec![Edit::Tempo {
                        bpm: 90.0 + (idx % 40) as f64,
                    }],
                },
            );
            assert!(s.execute(&req).error.is_none());
        }
        assert_eq!(s.completed.len(), 128);
        // op-1 is still retained at capacity 128.
        assert_eq!(s.execute(&req1).revision, 1);

        // 129th completed operation evicts op-1.
        let rev = s.revision;
        let req128 = request(
            "op-128",
            rev,
            Command::Batch {
                label: "evict first".into(),
                edits: vec![Edit::Tempo { bpm: 135.0 }],
            },
        );
        assert!(s.execute(&req128).error.is_none());
        assert_eq!(s.completed.len(), 128);
        assert!(!s.has_operation("op-1"));
        // After eviction, replaying op-1 (expected_revision 0) is rejected as stale revision_conflict.
        assert_eq!(s.execute(&req1).error.unwrap().code, "revision_conflict");
        // Meanwhile op-prev (2nd oldest, now at index 0) is still retained!
        assert_eq!(s.execute(&prev_req).preview.as_ref().unwrap().project.bpm, 145.0);
    }

    #[test]
    fn variation_store_shares_immutable_base_isolates_drafts_detects_staleness_and_discards_cleanly() {
        let proj = Project::default_project();
        let before_json = serde_json::to_vec(&proj).unwrap();
        let session = Session::new(proj.clone()).unwrap();
        let before_rev = session.revision;
        let before_undo = session.undo_len();
        let base_hash = project_revision(&proj).unwrap();

        let mut store = VariationStore::default();
        let d1 = store
            .create_variation(
                "var_melodic".into(),
                "song-a.daw.json".into(),
                Some(1),
                Some(0),
                proj.clone(),
                vec!["t2".into()],
                vec![],
                0,
                1,
                VariationConstraints {
                    label: "More melodic".into(),
                    prompt: "Add passing tones".into(),
                    protected_track_ids: vec!["t1".into()],
                    preserve_outside_range: true,
                },
            )
            .unwrap()
            .clone();
        let d2 = store
            .create_variation(
                "var_space".into(),
                "song-a.daw.json".into(),
                Some(1),
                Some(0),
                proj.clone(),
                vec!["t2".into()],
                vec![],
                0,
                1,
                VariationConstraints {
                    label: "More space".into(),
                    prompt: "Leave rests on beat 3".into(),
                    protected_track_ids: vec!["t1".into()],
                    preserve_outside_range: true,
                },
            )
            .unwrap()
            .clone();

        // Both independent drafts share the exact same immutable Arc<Project> base.
        assert!(Arc::ptr_eq(&d1.base_project, &d2.base_project));
        assert!(!d1.is_stale("song-a.daw.json", Some(1), Some(0), &base_hash));

        // Mutating draft 1 leaves draft 2 and the live session untouched.
        store.get_mut("var_melodic").unwrap().draft_project.project.bpm = 132.0;
        assert_eq!(store.get("var_space").unwrap().draft_project.project.bpm, proj.project.bpm);
        assert_eq!(session.revision, before_rev);
        assert_eq!(session.undo_len(), before_undo);
        assert_eq!(serde_json::to_vec(&session.project).unwrap(), before_json);

        // Invalid range, unknown track, conflicting protected track, and bad clip ref rejected.
        assert!(store
            .create_variation(
                "bad_range".into(),
                "song-a.daw.json".into(),
                Some(1),
                Some(0),
                proj.clone(),
                vec!["t2".into()],
                vec![],
                2,
                2,
                d1.binding.constraints.clone(),
            )
            .is_err());
        assert!(store
            .create_variation(
                "bad_conflict".into(),
                "song-a.daw.json".into(),
                Some(1),
                Some(0),
                proj.clone(),
                vec!["t2".into()],
                vec![],
                0,
                1,
                VariationConstraints {
                    label: "Conflict".into(),
                    prompt: String::new(),
                    protected_track_ids: vec!["t2".into()],
                    preserve_outside_range: true,
                },
            )
            .is_err());

        // Reopening a different song marks drafts stale.
        assert!(d1.is_stale("song-b.daw.json", Some(1), Some(0), &base_hash));
        assert!(d1.is_stale("song-a.daw.json", Some(2), Some(0), &base_hash));
        assert!(d1.is_stale("song-a.daw.json", Some(1), Some(1), &base_hash));

        // Discard removes drafts and cleans up base_pool while leaving song/undo untouched.
        assert!(store.discard("var_melodic"));
        assert!(!store.discard("var_melodic"));
        assert!(store.discard("var_space"));
        assert!(store.is_empty());
        assert!(store.base_pool.is_empty());
        assert_eq!(session.revision, before_rev);
        assert_eq!(session.undo_len(), before_undo);
        assert_eq!(serde_json::to_vec(&session.project).unwrap(), before_json);
    }

    #[test]
    fn edit_swing_isolates_linear_range_and_updates_piano_roll_swing() {
        let mut s = Session::new(Project::default_project()).unwrap();
        let setup = s.execute(&request(
            "setup-drums",
            0,
            Command::Batch {
                label: "8-bar drum clip".into(),
                edits: vec![
                    Edit::AddPianoRoll {
                        track_id: "t1".into(),
                        pattern_id: "drums_8bar".into(),
                        name: "Drums 8".into(),
                        bars: 8,
                        notes: (0..8u32)
                            .map(|bar| Note {
                                pitch: 36,
                                tick: bar * 480,
                                duration: 60,
                                vel: 100,
                            })
                            .collect(),
                    },
                    Edit::PlaceClip {
                        track_id: "t1".into(),
                        pattern_id: "drums_8bar".into(),
                        bar: 0,
                        offset_ticks: 0,
                        len_bars: Some(8),
                        gain: 1.0,
                    },
                ],
            },
        ));
        assert!(setup.error.is_none(), "{:?}", setup.error);
        let original_meta_swing = s.project.project.swing;

        let resp = s.execute(&request(
            "swing-half",
            1,
            Command::Batch {
                label: "swing bars 4..8".into(),
                edits: vec![Edit::Swing {
                    track_id: Some("t1".into()),
                    start_bar: 4,
                    end_bar: 8,
                    swing: 0.24,
                }],
            },
        ));
        assert!(resp.error.is_none(), "{:?}", resp.error);
        assert_eq!(s.project.project.swing, original_meta_swing);

        let slot_left = s
            .project
            .arrangement
            .iter()
            .find(|sl| sl.track == "t1" && sl.bar == 0)
            .expect("left slot for bars 0..4");
        let slot_right = s
            .project
            .arrangement
            .iter()
            .find(|sl| sl.track == "t1" && sl.bar == 4)
            .expect("right slot for bars 4..8");
        assert_eq!(slot_left.len_bars, Some(4));
        assert_eq!(slot_right.len_bars, Some(4));
        assert_ne!(slot_left.pattern, slot_right.pattern);

        let left_pr = match s.project.patterns.iter().find(|p| p.id() == slot_left.pattern).unwrap() {
            Pattern::PianoRoll(pr) => pr,
            other => panic!("expected piano roll, got {other:?}"),
        };
        let right_pr = match s.project.patterns.iter().find(|p| p.id() == slot_right.pattern).unwrap() {
            Pattern::PianoRoll(pr) => pr,
            other => panic!("expected piano roll, got {other:?}"),
        };
        assert_eq!(left_pr.swing, None);
        assert_eq!(right_pr.swing, Some(0.24));
    }

    #[test]
    fn edit_add_tempo_change_inserts_sorted_point_and_rejects_out_of_range() {
        let mut s = Session::new(Project::default_project()).unwrap();
        let resp = s.execute(&request(
            "tempo-1",
            0,
            Command::Batch {
                label: "add tempo change".into(),
                edits: vec![Edit::AddTempoChange {
                    tick: 1920,
                    bpm: 132.0,
                    ramp: false,
                }],
            },
        ));
        assert!(resp.error.is_none(), "{:?}", resp.error);
        let pts: Vec<(u32, f64)> = s
            .project
            .tempo_changes
            .iter()
            .map(|p| (p.tick, p.bpm))
            .collect();
        assert_eq!(pts, vec![(1920, 132.0)]);

        // Inserting earlier tick keeps sorted order; reusing tick replaces existing point.
        let resp2 = s.execute(&request(
            "tempo-2",
            1,
            Command::Batch {
                label: "insert and replace".into(),
                edits: vec![
                    Edit::AddTempoChange {
                        tick: 960,
                        bpm: 126.0,
                        ramp: true,
                    },
                    Edit::AddTempoChange {
                        tick: 1920,
                        bpm: 140.0,
                        ramp: false,
                    },
                ],
            },
        ));
        assert!(resp2.error.is_none(), "{:?}", resp2.error);
        let pts2: Vec<(u32, f64, bool)> = s
            .project
            .tempo_changes
            .iter()
            .map(|p| (p.tick, p.bpm, p.ramp))
            .collect();
        assert_eq!(pts2, vec![(960, 126.0, true), (1920, 140.0, false)]);

        for (id, bpm) in [("tempo-low", 15.0), ("tempo-high", 500.0)] {
            let err = s.execute(&request(
                id,
                s.revision,
                Command::Batch {
                    label: "bad tempo".into(),
                    edits: vec![Edit::AddTempoChange {
                        tick: 2400,
                        bpm,
                        ramp: false,
                    }],
                },
            ));
            assert!(err.error.is_some(), "expected error for bpm={bpm}");
        }
    }

    #[test]
    fn edit_track_effects_and_returns_patch_only_specified_fields() {
        let mut s = Session::new(Project::default_project()).unwrap();
        let default_fx = s.project.tracks[0].effects.clone();
        let default_returns = s.project.returns.clone();

        let resp = s.execute(&request(
            "fx-patch",
            0,
            Command::Batch {
                label: "patch fx and returns".into(),
                edits: vec![
                    Edit::TrackEffects {
                        id: "t1".into(),
                        patch: EffectPatch {
                            cutoff: Some(0.6),
                            ..Default::default()
                        },
                    },
                    Edit::Returns {
                        patch: ReturnsPatch {
                            reverb: Some(ReverbReturnPatch {
                                damping: Some(0.8),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    },
                    Edit::LoopRegion(crate::project::LoopRegion {
                        start_bar: 2,
                        end_bar: 6,
                        enabled: true,
                        punch_in: true,
                        punch_out: false,
                    }),
                ],
            },
        ));
        assert!(resp.error.is_none(), "{:?}", resp.error);

        let mut expected_fx = default_fx;
        expected_fx.cutoff = 0.6;
        assert_eq!(s.project.tracks[0].effects, expected_fx);
        assert_eq!(s.project.returns.reverb.damping, 0.8);
        assert_eq!(s.project.returns.reverb.gain, default_returns.reverb.gain);
        assert_eq!(s.project.returns.reverb.room_size, default_returns.reverb.room_size);
        assert_eq!(s.project.returns.delay.time_ms, default_returns.delay.time_ms);
        assert_eq!(s.project.loop_region.start_bar, 2);
        assert_eq!(s.project.loop_region.end_bar, 6);
        assert!(s.project.loop_region.enabled);
        assert!(s.project.loop_region.punch_in);
    }

    #[test]
    fn extend_horizon_applies_edits_without_pushing_undo_entry() {
        let mut s = Session::new(Project::default_project()).unwrap();
        let batch = s.execute(&request(
            "b1",
            0,
            Command::Batch {
                label: "set tempo".into(),
                edits: vec![Edit::Tempo { bpm: 128.0 }],
            },
        ));
        assert!(batch.error.is_none(), "{:?}", batch.error);
        assert_eq!(s.undo_len(), 1);
        assert_eq!(s.revision, 1);

        // apply_silent mutates project and bumps revision without pushing undo.
        s.apply_silent(&[Edit::Tempo { bpm: 130.0 }]).unwrap();
        assert_eq!(s.project.project.bpm, 130.0);
        assert_eq!(s.revision, 2);
        assert_eq!(s.undo_len(), 1);

        // Command::ExtendHorizon also updates project and skips undo history.
        let ext = s.execute(&request(
            "ext-1",
            2,
            Command::ExtendHorizon {
                label: "horizon +4 bars".into(),
                edits: vec![Edit::Tempo { bpm: 134.0 }],
            },
        ));
        assert!(ext.error.is_none(), "{:?}", ext.error);
        assert_eq!(s.project.project.bpm, 134.0);
        assert_eq!(s.revision, 3);
        assert_eq!(s.undo_len(), 1);
    }
}
