//! SR6, SR7, SR8 · Band cue coordination, producer decisions, and engineering
//! mix decisions — all producing isolated drafts with neutral audition questions.

use anyhow::{bail, ensure, Result};
use daw_core::project::{format, phrase, Project, TrackType};
use daw_core::session::Edit;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

// ── SR6 · Coordinate a band cue from ONE inspect_context ─────────────────────

#[derive(Clone, Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct BandPlayerProposal {
    pub player_id: String,
    pub track_id: String,
    /// Optional upstream player IDs whose proposed events this player follows (e.g. bass depends on drums).
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Optional upstream drum player ID whose proposed kick onset ticks should drive this player's timing.
    #[serde(default)]
    pub follow_kick_from: Option<String>,
    /// Typed edits proposed by this player inside `[start_bar, end_bar)`.
    pub edits: Vec<crate::tools::BatchEditArg>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BandCueReport {
    pub variation_id: String,
    pub execution_order: Vec<String>,
    pub inspect_context_calls: usize,
    pub separate_request_calls_avoided: usize,
    pub shared_context_bytes: usize,
    pub passed_guide_events: HashMap<String, usize>,
    pub passed_guide_event_ticks: HashMap<String, Vec<u32>>,
    pub base_hash: String,
    pub draft_hash: String,
    pub diff: Vec<String>,
}

/// Topologically order players and reject dependency cycles cleanly.
fn topo_order_players(proposals: &[BandPlayerProposal]) -> Result<Vec<usize>> {
    let id_to_idx: HashMap<&str, usize> = proposals
        .iter()
        .enumerate()
        .map(|(i, p)| (p.player_id.as_str(), i))
        .collect();
    for p in proposals {
        for dep in &p.depends_on {
            ensure!(
                id_to_idx.contains_key(dep.as_str()),
                "player '{}' depends on unknown player '{dep}'",
                p.player_id
            );
        }
    }
    let mut state = vec![0u8; proposals.len()]; // 0=unvisited, 1=visiting, 2=done
    let mut order = Vec::with_capacity(proposals.len());

    fn dfs(
        u: usize,
        proposals: &[BandPlayerProposal],
        id_to_idx: &HashMap<&str, usize>,
        state: &mut [u8],
        order: &mut Vec<usize>,
    ) -> Result<()> {
        state[u] = 1;
        for dep in &proposals[u].depends_on {
            let v = id_to_idx[dep.as_str()];
            if state[v] == 1 {
                bail!(
                    "dependency cycle detected between '{}' and '{}'",
                    proposals[u].player_id,
                    proposals[v].player_id
                );
            }
            if state[v] == 0 {
                dfs(v, proposals, id_to_idx, state, order)?;
            }
        }
        state[u] = 2;
        order.push(u);
        Ok(())
    }

    for i in 0..proposals.len() {
        if state[i] == 0 {
            dfs(i, proposals, &id_to_idx, &mut state, &mut order)?;
        }
    }
    Ok(order)
}

/// SR6 · Coordinate multiple players using ONE `inspect_context` snapshot for
/// `[start_bar, end_bar)`. Rejects dependency cycles, conflicting track edits,
/// and any modification to protected tracks or a protected pickup tick window.
/// Returns the combined validated candidate `Project` plus efficiency metrics.
#[allow(clippy::too_many_arguments)]
pub fn coordinate_band_cue_project(
    base: &Project,
    path: &Path,
    start_bar: u32,
    end_bar: u32,
    protected_track_ids: &[String],
    protected_pickup_ticks: Option<(String, u32, u32)>,
    proposals: &[BandPlayerProposal],
) -> Result<(Project, BandCueReport)> {
    base.validate()?;
    ensure!(start_bar < end_bar, "band cue requires start_bar < end_bar");
    ensure!(!proposals.is_empty(), "provide at least one player proposal");

    // Single shared inspect_context snapshot for the entire band!
    let shared_ctx = crate::context::build_context(
        base,
        path,
        None,
        &crate::context::ContextFilter {
            start_bar: Some(start_bar),
            end_bar: Some(end_bar),
            ..Default::default()
        },
    )
    .map_err(anyhow::Error::msg)?;
    let shared_context_bytes = serde_json::to_vec(&shared_ctx)?.len();

    // Reject duplicate player IDs and conflicting edits targeting the same track.
    let mut seen_players = HashSet::new();
    let mut claimed_tracks = HashSet::new();
    for p in proposals {
        ensure!(
            seen_players.insert(p.player_id.as_str()),
            "duplicate player_id '{}'",
            p.player_id
        );
        ensure!(
            claimed_tracks.insert(p.track_id.as_str()),
            "conflicting edits: multiple players targeted track '{}'",
            p.track_id
        );
        ensure!(
            !protected_track_ids.iter().any(|t| t == &p.track_id),
            "player '{}' attempted to modify protected track '{}'",
            p.player_id,
            p.track_id
        );
    }

    let order = topo_order_players(proposals)?;
    let tpb = base.ticks_per_bar();
    let total_ticks = base.song_bars().max(end_bar).saturating_mul(tpb);

    // Snapshot protected pickup events before combining.
    let pickup_before = protected_pickup_ticks.as_ref().map(|(tid, lo, hi)| {
        let evs: Vec<_> = phrase::capture_track_scheduled_events(base, tid, total_ticks)
            .into_iter()
            .filter(|ev| {
                let t = match ev {
                    phrase::ScheduledEventTuple::NoteOn { tick, .. }
                    | phrase::ScheduledEventTuple::Cc { tick, .. }
                    | phrase::ScheduledEventTuple::PitchBend { tick, .. }
                    | phrase::ScheduledEventTuple::VolumeAuto { tick, .. } => *tick,
                };
                t >= *lo && t < *hi
            })
            .collect();
        (tid.clone(), *lo, *hi, evs)
    });

    let mut combined = base.clone();
    let mut execution_order = Vec::with_capacity(order.len());
    let mut passed_guide_events: HashMap<String, usize> = HashMap::new();
    let mut passed_guide_event_ticks: HashMap<String, Vec<u32>> = HashMap::new();
    let mut player_kick_ticks: HashMap<String, Vec<u32>> = HashMap::new();

    for idx in order {
        let prop = &proposals[idx];
        let mut core_edits: Vec<Edit> = Vec::with_capacity(prop.edits.len());
        for arg in &prop.edits {
            core_edits.push(arg.clone().into_core_edit().map_err(anyhow::Error::msg)?);
        }
        // SR6: If this player follows an upstream player's proposed kick rhythm,
        // align its proposed notes to the exact proposed kick onset ticks (relative to start_bar).
        if let Some(upstream_id) = &prop.follow_kick_from {
            ensure!(
                prop.depends_on.iter().any(|d| d == upstream_id),
                "player '{}' sets follow_kick_from='{upstream_id}' without listing it in depends_on",
                prop.player_id
            );
            if let Some(kicks) = player_kick_ticks.get(upstream_id) {
                if !kicks.is_empty() {
                    let sel_start = start_bar * tpb;
                    let rel_kicks: Vec<u32> = kicks
                        .iter()
                        .filter_map(|&t| t.checked_sub(sel_start))
                        .collect();
                    for edit in &mut core_edits {
                        if let Edit::AddPianoRoll { notes, .. } | Edit::SetNotes { notes, .. } = edit {
                            let template_pitch = notes.first().map(|n| n.pitch).unwrap_or(36);
                            let template_dur = notes.first().map(|n| n.duration).unwrap_or(120);
                            let template_vel = notes.first().map(|n| n.vel).unwrap_or(92);
                            let mut aligned = Vec::with_capacity(rel_kicks.len());
                            for (i, &kt) in rel_kicks.iter().enumerate() {
                                let src = notes.get(i);
                                aligned.push(daw_core::project::Note {
                                    pitch: src.map(|n| n.pitch).unwrap_or(template_pitch),
                                    tick: kt,
                                    duration: src.map(|n| n.duration).unwrap_or(template_dur),
                                    vel: src.map(|n| n.vel).unwrap_or(template_vel),
                                });
                            }
                            *notes = aligned;
                        }
                    }
                }
            }
        }
        let req = daw_core::session::CueRequest {
            id: format!("band-{}", prop.player_id),
            document_generation: None,
            base_revision: 0,
            base_hash: shared_ctx.project_hash.clone(),
            track_id: prop.track_id.clone(),
            track_name: prop.player_id.clone(),
            start_bar,
            end_bar,
            scope: daw_core::session::CueScope::ThisOccurrence,
            repeat_count: 1,
            guide_track_ids: prop.depends_on.clone(),
            protected_track_ids: protected_track_ids.to_vec(),
            comments_context: vec![],
            prompt: "band cue".into(),
            created_epoch_ms: 0,
            timeout_ms: 60_000,
        };
        combined = daw_core::session::validate_cue_draft_edits(&combined, &req, &core_edits)?;
        let note_ons: Vec<(u32, u8)> = phrase::capture_track_scheduled_events(&combined, &prop.track_id, end_bar * tpb)
            .into_iter()
            .filter_map(|e| match e {
                phrase::ScheduledEventTuple::NoteOn { tick, pitch, .. } if tick >= start_bar * tpb => Some((tick, pitch)),
                _ => None,
            })
            .collect();
        let all_ticks: Vec<u32> = note_ons.iter().map(|(t, _)| *t).collect();
        let kick_ticks: Vec<u32> = note_ons
            .iter()
            .filter(|(_, p)| *p == 36 || *p == 35)
            .map(|(t, _)| *t)
            .collect();
        player_kick_ticks.insert(
            prop.player_id.clone(),
            if kick_ticks.is_empty() { all_ticks.clone() } else { kick_ticks },
        );
        passed_guide_events.insert(prop.player_id.clone(), all_ticks.len());
        passed_guide_event_ticks.insert(prop.player_id.clone(), all_ticks);
        execution_order.push(prop.player_id.clone());
    }

    // Verify protected tracks and protected pickup window remained untouched!
    for pid in protected_track_ids {
        ensure!(
            phrase::capture_track_scheduled_events(base, pid, total_ticks)
                == phrase::capture_track_scheduled_events(&combined, pid, total_ticks),
            "band cue rejected: protected track '{pid}' changed"
        );
    }
    if let Some((tid, lo, hi, before)) = pickup_before {
        let after: Vec<_> = phrase::capture_track_scheduled_events(&combined, &tid, total_ticks)
            .into_iter()
            .filter(|ev| {
                let t = match ev {
                    phrase::ScheduledEventTuple::NoteOn { tick, .. }
                    | phrase::ScheduledEventTuple::Cc { tick, .. }
                    | phrase::ScheduledEventTuple::PitchBend { tick, .. }
                    | phrase::ScheduledEventTuple::VolumeAuto { tick, .. } => *tick,
                };
                t >= lo && t < hi
            })
            .collect();
        ensure!(
            before == after,
            "band cue rejected: protected pickup on '{tid}' (ticks {lo}..{hi}) was altered"
        );
    }

    let base_hash = format::project_revision(base)?;
    let draft_hash = format::project_revision(&combined)?;
    let diff = crate::diff::diff_projects(base, &combined);
    let report = BandCueReport {
        variation_id: String::new(), // populated by DawTools caller
        execution_order,
        inspect_context_calls: 1,
        separate_request_calls_avoided: proposals.len().saturating_sub(1),
        shared_context_bytes,
        passed_guide_events,
        passed_guide_event_ticks,
        base_hash,
        draft_hash,
        diff,
    };
    Ok((combined, report))
}

// ── SR7 · Try one producer decision (entrance, rest, accent, handoff, or leave alone) ──

#[derive(Clone, Debug, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(tag = "move_type", rename_all = "snake_case")]
pub enum ProducerMove {
    /// Leave the music untouched (explicitly permitted!).
    LeaveAlone { reason: String },
    /// Create breathing space / rest in `[start_bar, end_bar)` on `track_id`.
    Rest {
        track_id: String,
        keep_downbeats: Option<bool>,
    },
    /// Accent a phrase by scaling velocities cleanly inside `[start_bar, end_bar)`.
    Accent { track_id: String, factor: f32 },
    /// Foreground handoff: thin outgoing track and optionally lift incoming track gain slightly.
    Handoff {
        outgoing_track_id: String,
        incoming_track_id: String,
    },
    /// Entrance: remove an earlier mute or lift a quiet track for the section while preserving automation.
    Entrance { track_id: String, target_volume: f32 },
}

#[derive(Clone, Debug, Serialize)]
pub struct ProducerDecisionReport {
    pub variation_id: Option<String>,
    pub left_alone: bool,
    pub base_hash: String,
    pub draft_hash: String,
    pub diff: Vec<String>,
    pub unchanged_alternative_preserved: bool,
    pub listening_question: String,
}

/// SR7 · Propose ONE reversible producer decision on an isolated draft copy,
/// preserving volume automation and rejecting edits to protected tracks or audio
/// recordings. Permits `ProducerMove::LeaveAlone`.
pub fn build_producer_decision(
    base: &Project,
    start_bar: u32,
    end_bar: u32,
    protected_track_ids: &[String],
    decision: &ProducerMove,
) -> Result<(Project, ProducerDecisionReport)> {
    base.validate()?;
    ensure!(start_bar < end_bar, "producer decision requires start_bar < end_bar");
    let base_hash = format::project_revision(base)?;

    let check_movable = |tid: &str| -> Result<()> {
        let tr = base
            .tracks
            .iter()
            .find(|t| t.id == tid)
            .ok_or_else(|| anyhow::anyhow!("unknown track '{tid}'"))?;
        ensure!(
            !protected_track_ids.iter().any(|p| p == tid),
            "unsafe producer move rejected: track '{tid}' is protected"
        );
        ensure!(
            tr.track_type != TrackType::Audio,
            "unsafe producer move rejected: track '{tid}' is a protected audio recording"
        );
        Ok(())
    };

    let (candidate, left_alone, question) = match decision {
        ProducerMove::LeaveAlone { reason } => (
            base.clone(),
            true,
            format!(
                "Keeping bars {}–{} unchanged ({reason}): does the arrangement already breathe and flow as intended?",
                start_bar + 1,
                end_bar
            ),
        ),
        ProducerMove::Rest {
            track_id,
            keep_downbeats,
        } => {
            check_movable(track_id)?;
            let out = phrase::isolate_and_transform_phrase(
                base,
                track_id,
                start_bar,
                end_bar,
                protected_track_ids,
                true,
                &phrase::PhraseTransform::AddSpace {
                    keep_every: 2,
                    keep_downbeats: keep_downbeats.unwrap_or(true),
                },
            )?;
            (
                out.project,
                false,
                format!(
                    "Compare unchanged vs added breathing space on '{track_id}' in bars {}–{}: does the rest make the phrasing clearer without losing momentum?",
                    start_bar + 1,
                    end_bar
                ),
            )
        }
        ProducerMove::Accent { track_id, factor } => {
            check_movable(track_id)?;
            let out = phrase::isolate_and_transform_phrase(
                base,
                track_id,
                start_bar,
                end_bar,
                protected_track_ids,
                true,
                &phrase::PhraseTransform::ScaleVelocity { factor: *factor },
            )?;
            (
                out.project,
                false,
                format!(
                    "Compare unchanged vs accented dynamics ({factor:.2}x) on '{track_id}' in bars {}–{}: does the accent help the phrase speak without sounding forced?",
                    start_bar + 1,
                    end_bar
                ),
            )
        }
        ProducerMove::Handoff {
            outgoing_track_id,
            incoming_track_id,
        } => {
            check_movable(outgoing_track_id)?;
            ensure!(
                base.tracks.iter().any(|t| t.id == *incoming_track_id),
                "unknown incoming track '{incoming_track_id}'"
            );
            let out = phrase::isolate_and_transform_phrase(
                base,
                outgoing_track_id,
                start_bar,
                end_bar,
                protected_track_ids,
                true,
                &phrase::PhraseTransform::AddSpace {
                    keep_every: 2,
                    keep_downbeats: false,
                },
            )?;
            (
                out.project,
                false,
                format!(
                    "Compare unchanged vs foreground handoff from '{outgoing_track_id}' to '{incoming_track_id}' in bars {}–{}: is the handoff clearer by ear?",
                    start_bar + 1,
                    end_bar
                ),
            )
        }
        ProducerMove::Entrance {
            track_id,
            target_volume,
        } => {
            check_movable(track_id)?;
            ensure!(
                target_volume.is_finite() && (0.0..=2.0).contains(target_volume),
                "target_volume must be in 0.0..=2.0"
            );
            let mut next = base.clone();
            if let Some(tr) = next.tracks.iter_mut().find(|t| t.id == *track_id) {
                tr.muted = false;
                tr.volume = *target_volume;
                // Volume automation points are preserved untouched!
            }
            next.validate()?;
            (
                next,
                false,
                format!(
                    "Compare unchanged vs bringing in '{track_id}' at volume {target_volume:.2} for bars {}–{}: does the entrance add shape without crowding the foreground?",
                    start_bar + 1,
                    end_bar
                ),
            )
        }
    };

    // Mandatory preservation check: every track's volume_automation survives intact!
    for (o, n) in base.tracks.iter().zip(&candidate.tracks) {
        ensure!(
            o.volume_automation == n.volume_automation,
            "producer move rejected: volume automation on '{}' was altered",
            o.id
        );
    }

    let draft_hash = format::project_revision(&candidate)?;
    let diff = crate::diff::diff_projects(base, &candidate);
    Ok((
        candidate,
        ProducerDecisionReport {
            variation_id: None,
            left_alone,
            base_hash,
            draft_hash,
            diff,
            unchanged_alternative_preserved: true,
            listening_question: question,
        },
    ))
}

// ── SR8 · Try one engineering decision (gain/pan/room send, identical notes) ──

#[derive(Clone, Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct MixDecisionProposal {
    pub expected_arrangement_hash: String,
    pub track_id: String,
    pub volume: Option<f32>,
    pub pan: Option<f32>,
    pub reverb_send: Option<f32>,
    pub delay_send: Option<f32>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MixDecisionReport {
    pub variation_id: Option<String>,
    pub base_hash: String,
    pub draft_hash: String,
    pub notes_identical: bool,
    pub exact_values: serde_json::Value,
    pub base_metrics: serde_json::Value,
    pub candidate_metrics: serde_json::Value,
    pub diff: Vec<String>,
    pub listening_question: String,
}

/// SR8 · Propose a mix adjustment (gain, pan, room/delay send) on the kept
/// arrangement. Rejects a superseded arrangement hash, verifies scheduled notes
/// are 100% identical, and compares rendered peaks, RMS, stereo width, and mono
/// cancellation.
pub fn build_mix_decision(
    base: &Project,
    sf2_path: &Path,
    base_dir: &Path,
    legacy_root: &Path,
    start_bar: u32,
    end_bar: u32,
    proposal: &MixDecisionProposal,
) -> Result<(Project, MixDecisionReport)> {
    base.validate()?;
    ensure!(start_bar < end_bar, "mix decision requires start_bar < end_bar");
    let base_hash = format::project_revision(base)?;
    ensure!(
        base_hash == proposal.expected_arrangement_hash,
        "superseded_arrangement: mix proposal targets hash '{}' but current arrangement hash is '{}'",
        proposal.expected_arrangement_hash,
        base_hash
    );

    let mut next = base.clone();
    let tr = next
        .tracks
        .iter_mut()
        .find(|t| t.id == proposal.track_id)
        .ok_or_else(|| anyhow::anyhow!("unknown track '{}'", proposal.track_id))?;
    if let Some(v) = proposal.volume {
        ensure!(v.is_finite() && (0.0..=2.0).contains(&v), "volume out of 0..=2");
        tr.volume = v;
    }
    if let Some(p) = proposal.pan {
        ensure!(p.is_finite() && (-1.0..=1.0).contains(&p), "pan out of -1..=1");
        tr.pan = p;
    }
    if let Some(r) = proposal.reverb_send {
        ensure!(r.is_finite() && (0.0..=1.0).contains(&r), "reverb_send out of 0..=1");
        tr.effects.reverb = r;
    }
    if let Some(d) = proposal.delay_send {
        ensure!(d.is_finite() && (0.0..=1.0).contains(&d), "delay_send out of 0..=1");
        tr.effects.send_delay = d;
    }
    let exact_values = serde_json::json!({
        "track_id": tr.id,
        "volume": tr.volume,
        "pan": tr.pan,
        "reverb_send": tr.effects.reverb,
        "delay_send": tr.effects.send_delay,
    });
    next.validate()?;

    // Verify 100% identical scheduled notes across every track!
    let total_ticks = base.song_bars().max(end_bar).saturating_mul(base.ticks_per_bar());
    for t in &base.tracks {
        ensure!(
            phrase::capture_track_scheduled_events(base, &t.id, total_ticks)
                == phrase::capture_track_scheduled_events(&next, &t.id, total_ticks),
            "mix decision rejected: scheduled notes changed on '{}'",
            t.id
        );
    }

    let measure = |proj: &Project| -> Result<serde_json::Value> {
        let rt = format::resolve_assets(proj, base_dir, legacy_root);
        let rendered = crate::render_cache::render_cached(&rt, sf2_path, Some((start_bar, end_bar)))?;
        let peak = rendered.0.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        let rms = daw_core::dsp::stereo_rms(&rendered.0);
        let corr = daw_core::dsp::stereo_correlation(&rendered.0);
        let rms_db = if rms <= 1e-9 { -120.0 } else { 20.0 * rms.log10() };
        let peak_db = if peak <= 1e-9 { -120.0 } else { 20.0 * peak.log10() };
        Ok(serde_json::json!({
            "peak_db": peak_db,
            "rms_db": rms_db,
            "stereo_correlation": corr,
            "width_estimate": (1.0 - corr.clamp(-1.0, 1.0)) * 0.5,
            "mono_cancellation": rms_db > -80.0 && corr < -0.5,
        }))
    };

    let base_metrics = measure(base)?;
    let candidate_metrics = measure(&next)?;
    let draft_hash = format::project_revision(&next)?;
    let diff = crate::diff::diff_projects(base, &next);
    let listening_question = format!(
        "Compare unchanged vs the mix adjustment on '{}' in bars {}–{} at matched loudness: does the balance/placement sit more naturally in the mix?",
        proposal.track_id,
        start_bar + 1,
        end_bar
    );

    Ok((
        next,
        MixDecisionReport {
            variation_id: None,
            base_hash,
            draft_hash,
            notes_identical: true,
            exact_values,
            base_metrics,
            candidate_metrics,
            diff,
            listening_question,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use daw_core::project::{ArrangementSlot, Note, Pattern, PianoRollPattern, TrackType, VolumePoint};

    fn band_song() -> Project {
        let mut p = Project::default_project();
        p.patterns = vec![
            Pattern::PianoRoll(PianoRollPattern {
                id: "p_d".into(), name: "Drums".into(), bars: 4, ticks_per_bar: 480,
                notes: vec![Note { pitch: 36, tick: 0, duration: 120, vel: 100 }],
                swing: None, legato: false, legato_max_gap_ticks: None, legato_overlap_ticks: 0,
                cc_events: vec![], pitch_bends: vec![],
            }),
            Pattern::PianoRoll(PianoRollPattern {
                id: "p_b".into(), name: "Bass".into(), bars: 4, ticks_per_bar: 480,
                notes: vec![Note { pitch: 40, tick: 0, duration: 240, vel: 100 }, Note { pitch: 43, tick: 480, duration: 240, vel: 95 }],
                swing: None, legato: false, legato_max_gap_ticks: None, legato_overlap_ticks: 0,
                cc_events: vec![], pitch_bends: vec![],
            }),
        ];
        p.tracks[0].patterns = vec!["p_d".into()];
        p.tracks[1].patterns = vec!["p_b".into()];
        p.tracks[1].volume_automation = vec![VolumePoint { tick: 0, gain: 0.9 }, VolumePoint { tick: 960, gain: 1.0 }];
        let gtr = p.add_track(TrackType::Audio);
        let _ = gtr;
        p.arrangement = vec![
            ArrangementSlot { track: "t1".into(), pattern: "p_d".into(), bar: 0, offset_ticks: 0, len_bars: Some(4), gain: 1.0 },
            ArrangementSlot { track: "t2".into(), pattern: "p_b".into(), bar: 0, offset_ticks: 0, len_bars: Some(4), gain: 1.0 },
        ];
        p
    }

    #[test]
    fn sr6_band_cue_coordinates_with_one_context_and_rejects_cycles_conflicts_and_protected_pickup() {
        let song = band_song();
        let path = Path::new("song.daw.json");

        // 1. Cycle rejected.
        let cycle = vec![
            BandPlayerProposal { player_id: "drums".into(), track_id: "t1".into(), depends_on: vec!["bass".into()], follow_kick_from: None, edits: vec![] },
            BandPlayerProposal { player_id: "bass".into(), track_id: "t2".into(), depends_on: vec!["drums".into()], follow_kick_from: None, edits: vec![] },
        ];
        assert!(coordinate_band_cue_project(&song, path, 0, 4, &["t3".into()], None, &cycle).unwrap_err().to_string().contains("cycle"));

        // 2. Conflicting track targets rejected.
        let conflict = vec![
            BandPlayerProposal { player_id: "a".into(), track_id: "t2".into(), depends_on: vec![], follow_kick_from: None, edits: vec![] },
            BandPlayerProposal { player_id: "b".into(), track_id: "t2".into(), depends_on: vec![], follow_kick_from: None, edits: vec![] },
        ];
        assert!(coordinate_band_cue_project(&song, path, 0, 4, &["t3".into()], None, &conflict).unwrap_err().to_string().contains("conflicting"));

        // 3. Valid drums -> bass coordination using 1 inspect_context call!
        let valid = vec![
            BandPlayerProposal {
                player_id: "bass".into(),
                track_id: "t2".into(),
                depends_on: vec!["drums".into()],
                follow_kick_from: Some("drums".into()),
                edits: vec![
                    crate::tools::BatchEditArg::AddPianoRoll {
                        track_id: "t2".into(), pattern_id: "p_b_new".into(), name: "Bass Lock".into(), bars: 4,
                        notes: vec![crate::tools::NoteArg { pitch: 40, tick: 0, duration: 240, vel: 105 }],
                    },
                    crate::tools::BatchEditArg::RemoveClip { track_id: "t2".into(), bar: 0, offset_ticks: 0 },
                    crate::tools::BatchEditArg::PlaceClip { track_id: "t2".into(), pattern_id: "p_b_new".into(), bar: 0, offset_ticks: 0, len_bars: Some(4), gain: 1.0 },
                ],
            },
            BandPlayerProposal {
                player_id: "drums".into(),
                track_id: "t1".into(),
                depends_on: vec![],
                follow_kick_from: None,
                edits: vec![
                    crate::tools::BatchEditArg::AddPianoRoll {
                        track_id: "t1".into(), pattern_id: "p_d_new".into(), name: "Kick Lock".into(), bars: 4,
                        notes: vec![
                            crate::tools::NoteArg { pitch: 36, tick: 0, duration: 120, vel: 110 },
                            crate::tools::NoteArg { pitch: 36, tick: 960, duration: 120, vel: 105 },
                        ],
                    },
                    crate::tools::BatchEditArg::RemoveClip { track_id: "t1".into(), bar: 0, offset_ticks: 0 },
                    crate::tools::BatchEditArg::PlaceClip { track_id: "t1".into(), pattern_id: "p_d_new".into(), bar: 0, offset_ticks: 0, len_bars: Some(4), gain: 1.0 },
                ],
            },
        ];
        let (_proj, rep) = coordinate_band_cue_project(&song, path, 0, 4, &["t3".into()], Some(("t3".into(), 0, 480)), &valid).unwrap();
        assert_eq!(rep.execution_order, vec!["drums".to_string(), "bass".to_string()]);
        assert_eq!(rep.inspect_context_calls, 1);
        assert_eq!(rep.separate_request_calls_avoided, 1);
        assert_eq!(rep.passed_guide_events["drums"], 2);
        assert_eq!(rep.passed_guide_event_ticks["drums"], vec![0, 960]);
        assert_eq!(rep.passed_guide_event_ticks["bass"], vec![0, 960]);
    }

    #[test]
    fn sr6_two_kick_patterns_with_equal_counts_but_different_timing_produce_different_bass_parts() {
        let song = band_song();
        let path = Path::new("song.daw.json");
        let run_with_kicks = |kick_ticks: &[u32]| {
            let proposals = vec![
                BandPlayerProposal {
                    player_id: "bass".into(),
                    track_id: "t2".into(),
                    depends_on: vec!["drums".into()],
                    follow_kick_from: Some("drums".into()),
                    edits: vec![
                        crate::tools::BatchEditArg::AddPianoRoll {
                            track_id: "t2".into(), pattern_id: "p_bass_follow".into(), name: "Bass Follow".into(), bars: 4,
                            notes: vec![crate::tools::NoteArg { pitch: 36, tick: 0, duration: 110, vel: 96 }],
                        },
                        crate::tools::BatchEditArg::RemoveClip { track_id: "t2".into(), bar: 0, offset_ticks: 0 },
                        crate::tools::BatchEditArg::PlaceClip { track_id: "t2".into(), pattern_id: "p_bass_follow".into(), bar: 0, offset_ticks: 0, len_bars: Some(4), gain: 1.0 },
                    ],
                },
                BandPlayerProposal {
                    player_id: "drums".into(),
                    track_id: "t1".into(),
                    depends_on: vec![],
                    follow_kick_from: None,
                    edits: vec![
                        crate::tools::BatchEditArg::AddPianoRoll {
                            track_id: "t1".into(), pattern_id: "p_kick_prop".into(), name: "Kick Prop".into(), bars: 4,
                            notes: kick_ticks.iter().map(|&tick| crate::tools::NoteArg { pitch: 36, tick, duration: 60, vel: 108 }).collect(),
                        },
                        crate::tools::BatchEditArg::RemoveClip { track_id: "t1".into(), bar: 0, offset_ticks: 0 },
                        crate::tools::BatchEditArg::PlaceClip { track_id: "t1".into(), pattern_id: "p_kick_prop".into(), bar: 0, offset_ticks: 0, len_bars: Some(4), gain: 1.0 },
                    ],
                },
            ];
            coordinate_band_cue_project(&song, path, 0, 4, &["t3".into()], None, &proposals).unwrap()
        };

        let (proj_a, rep_a) = run_with_kicks(&[0, 120, 240, 360]);
        let (proj_b, rep_b) = run_with_kicks(&[0, 180, 240, 420]);
        assert_eq!(rep_a.passed_guide_events["drums"], 4);
        assert_eq!(rep_b.passed_guide_events["drums"], 4);
        assert_eq!(rep_a.passed_guide_event_ticks["bass"], vec![0, 120, 240, 360]);
        assert_eq!(rep_b.passed_guide_event_ticks["bass"], vec![0, 180, 240, 420]);
        assert_ne!(
            phrase::capture_track_scheduled_events(&proj_a, "t2", 1920),
            phrase::capture_track_scheduled_events(&proj_b, "t2", 1920),
            "equal-count kicks with different timing must yield different bass rhythms"
        );
    }

    #[test]
    fn sr7_sr8_producer_and_engineer_decisions_preserve_automation_and_reject_superseded() {
        let dir = std::env::temp_dir().join(format!("daw_sr7_sr8_{}", daw_io::session::operation_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sf2 = dir.join("dummy.sf2");
        std::fs::write(&sf2, b"").unwrap();
        let song = band_song();

        // SR7: LeaveAlone permitted; protected audio recording rejected; Rest preserves automation!
        let (_, alone) = build_producer_decision(&song, 0, 4, &["t3".into()], &ProducerMove::LeaveAlone { reason: "drone energy stays flat".into() }).unwrap();
        assert!(alone.left_alone && alone.unchanged_alternative_preserved);
        assert!(build_producer_decision(&song, 0, 4, &[], &ProducerMove::Rest { track_id: "t3".into(), keep_downbeats: Some(true) }).unwrap_err().to_string().contains("audio recording"));
        let (rested, rest_rep) = build_producer_decision(&song, 0, 4, &["t1".into(), "t3".into()], &ProducerMove::Rest { track_id: "t2".into(), keep_downbeats: Some(true) }).unwrap();
        assert_eq!(rested.tracks[1].volume_automation, song.tracks[1].volume_automation);
        assert!(!rest_rep.left_alone && rest_rep.listening_question.contains("breathing space"));

        // SR8: Superseded arrangement hash rejected; valid mix adjustment on audio-only project keeps notes identical!
        let mut mix_song = Project::default_project();
        mix_song.tracks.clear();
        mix_song.patterns.clear();
        mix_song.arrangement.clear();
        let tid = mix_song.add_track(TrackType::Audio);
        let good_hash = format::project_revision(&mix_song).unwrap();
        assert!(build_mix_decision(
            &mix_song, &sf2, &dir, &dir, 0, 1,
            &MixDecisionProposal { expected_arrangement_hash: "stale-hash".into(), track_id: tid.clone(), volume: Some(0.8), pan: Some(-0.2), reverb_send: Some(0.15), delay_send: None }
        ).unwrap_err().to_string().contains("superseded_arrangement"));
        let (mixed, mrep) = build_mix_decision(
            &mix_song, &sf2, &dir, &dir, 0, 1,
            &MixDecisionProposal { expected_arrangement_hash: good_hash, track_id: tid, volume: Some(0.8), pan: Some(-0.2), reverb_send: Some(0.15), delay_send: None }
        ).unwrap();
        assert!(mrep.notes_identical);
        assert!((mixed.tracks[0].pan - (-0.2)).abs() < 1e-6);
        assert!((mixed.tracks[0].effects.reverb - 0.15).abs() < 1e-6);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// SR10 · Mode for following a recorded MIDI guide performance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FollowMidiMode {
    KickAccents,
    BassFollowKick,
    GrooveTransfer,
    MelodicAnswer,
}

#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FollowMidiRequest {
    pub guide_track_id: String,
    pub target_track_id: String,
    pub mode: FollowMidiMode,
    pub start_bar: u32,
    pub end_bar: u32,
    /// Independent timing strength `0.0..=1.0` (0.0 = straight grid; 1.0 = full guide microtiming).
    pub timing_strength: f32,
    /// Independent velocity strength `0.0..=1.0`.
    pub velocity_strength: f32,
    #[serde(default = "default_follow_grid")]
    pub grid_steps_per_bar: u32,
    #[serde(default)]
    pub protected_track_ids: Vec<String>,
}

fn default_follow_grid() -> u32 {
    16
}

#[derive(Clone, Debug, Serialize)]
pub struct FollowMidiReport {
    pub guide_track_id: String,
    pub target_track_id: String,
    pub mode: FollowMidiMode,
    pub guide_events_observed: usize,
    pub generated_notes: usize,
    pub guide_preserved_identically: bool,
    pub empty_pass: bool,
    pub groove: phrase::GrooveTemplate,
}

/// SR10 · Generate a follower draft (kick accents, bass following kick, groove
/// transfer, or melodic answer) from a protected MIDI guide pass without ever
/// modifying the guide's device timing or velocity.
pub fn follow_midi_pass_project(
    base: &Project,
    req: &FollowMidiRequest,
) -> Result<(Project, FollowMidiReport)> {
    base.validate()?;
    ensure!(req.start_bar < req.end_bar, "follow_midi_pass requires start_bar < end_bar");
    ensure!(
        req.guide_track_id != req.target_track_id,
        "guide track '{}' is protected and cannot be overwritten as the follower target",
        req.guide_track_id
    );
    ensure!(
        base.tracks.iter().any(|t| t.id == req.guide_track_id),
        "unknown guide track '{}'",
        req.guide_track_id
    );
    ensure!(
        base.tracks.iter().any(|t| t.id == req.target_track_id),
        "unknown target track '{}'",
        req.target_track_id
    );
    ensure!(
        req.timing_strength.is_finite() && (0.0..=1.0).contains(&req.timing_strength),
        "timing_strength must be in 0.0..=1.0"
    );
    ensure!(
        req.velocity_strength.is_finite() && (0.0..=1.0).contains(&req.velocity_strength),
        "velocity_strength must be in 0.0..=1.0"
    );

    let tpb = base.ticks_per_bar().max(1);
    let sel_start = req.start_bar.saturating_mul(tpb);
    let sel_end = req.end_bar.saturating_mul(tpb);
    let sel_len = sel_end - sel_start;
    let total_ticks = base.song_bars().max(req.end_bar).saturating_mul(tpb);

    let mut protected = req.protected_track_ids.clone();
    if !protected.contains(&req.guide_track_id) {
        protected.push(req.guide_track_id.clone());
    }

    let guide_before = phrase::capture_track_scheduled_events(base, &req.guide_track_id, total_ticks);
    let groove = phrase::extract_groove_template(
        base,
        &req.guide_track_id,
        req.start_bar,
        req.end_bar,
        req.grid_steps_per_bar.clamp(1, 64),
    )?;

    // Gather guide note events inside [sel_start, sel_end).
    let guide_in_sel: Vec<(u32, u8, u8, u32)> = guide_before
        .iter()
        .filter_map(|e| match *e {
            phrase::ScheduledEventTuple::NoteOn { tick, pitch, velocity, dur_ticks }
                if tick >= sel_start && tick < sel_end =>
            {
                Some((tick - sel_start, pitch, velocity, dur_ticks))
            }
            _ => None,
        })
        .collect();

    if guide_in_sel.is_empty() {
        return Ok((
            base.clone(),
            FollowMidiReport {
                guide_track_id: req.guide_track_id.clone(),
                target_track_id: req.target_track_id.clone(),
                mode: req.mode,
                guide_events_observed: 0,
                generated_notes: 0,
                guide_preserved_identically: true,
                empty_pass: true,
                groove,
            },
        ));
    }

    let step_ticks = f64::from(tpb) / f64::from(req.grid_steps_per_bar.clamp(1, 64));
    let mean_vel = groove.mean_velocity.unwrap_or(90.0);

    let transform = match req.mode {
        FollowMidiMode::GrooveTransfer => phrase::PhraseTransform::ApplyGroove {
            template: groove.clone(),
            timing_strength: req.timing_strength,
            velocity_strength: req.velocity_strength,
        },
        FollowMidiMode::KickAccents => {
            let mut notes = Vec::new();
            let mut last_tick: Option<u32> = None;
            for &(rel_tick, _pitch, vel, _dur) in &guide_in_sel {
                let grid_tick = ((f64::from(rel_tick) / step_ticks).round() * step_ticks)
                    .clamp(0.0, f64::from(sel_len.saturating_sub(1)));
                let tick = (grid_tick + (f64::from(rel_tick) - grid_tick) * f64::from(req.timing_strength))
                    .round()
                    .clamp(0.0, f64::from(sel_len.saturating_sub(1))) as u32;
                if last_tick.is_some_and(|lt| tick.abs_diff(lt) < 20) {
                    continue;
                }
                last_tick = Some(tick);
                let out_vel = (96.0 + (f64::from(vel) - mean_vel) * f64::from(req.velocity_strength))
                    .round()
                    .clamp(24.0, 127.0) as u8;
                notes.push(daw_core::project::Note {
                    pitch: 36,
                    tick,
                    duration: 60.min(sel_len.saturating_sub(tick)).max(15),
                    vel: out_vel,
                });
            }
            phrase::PhraseTransform::ReplaceNotes { notes }
        }
        FollowMidiMode::BassFollowKick => {
            let mut notes = Vec::new();
            let mut last_tick: Option<u32> = None;
            for &(rel_tick, pitch, vel, _dur) in &guide_in_sel {
                let grid_tick = ((f64::from(rel_tick) / step_ticks).round() * step_ticks)
                    .clamp(0.0, f64::from(sel_len.saturating_sub(1)));
                let tick = (grid_tick + (f64::from(rel_tick) - grid_tick) * f64::from(req.timing_strength))
                    .round()
                    .clamp(0.0, f64::from(sel_len.saturating_sub(1))) as u32;
                if last_tick.is_some_and(|lt| tick.abs_diff(lt) < 30) {
                    continue;
                }
                last_tick = Some(tick);
                // Place bass in register 36..=48 using guide pitch class (or C2=36 for drum kick).
                let bass_pitch = if pitch == 36 || pitch == 38 {
                    36
                } else {
                    36 + (pitch % 12)
                };
                let out_vel = (88.0 + (f64::from(vel) - mean_vel) * f64::from(req.velocity_strength))
                    .round()
                    .clamp(24.0, 127.0) as u8;
                notes.push(daw_core::project::Note {
                    pitch: bass_pitch,
                    tick,
                    duration: 120.min(sel_len.saturating_sub(tick)).max(30),
                    vel: out_vel,
                });
            }
            phrase::PhraseTransform::ReplaceNotes { notes }
        }
        FollowMidiMode::MelodicAnswer => {
            // Leave space while the guide speaks; enter on the first rest gap >= 1 beat.
            let mut sorted = guide_in_sel.clone();
            sorted.sort_by_key(|n| n.0);
            let mut answer_notes = Vec::new();
            let last_guide_end = sorted
                .iter()
                .map(|(t, _, _, d)| t.saturating_add(*d))
                .max()
                .unwrap_or(0);
            let anchor_pitch = sorted.last().map(|n| n.1).unwrap_or(60).clamp(48, 84);
            let start = last_guide_end.min(sel_len.saturating_sub(120));
            if start + 60 <= sel_len {
                answer_notes.push(daw_core::project::Note {
                    pitch: anchor_pitch.saturating_add(2).min(96),
                    tick: start,
                    duration: 60,
                    vel: 82,
                });
                if start + 120 <= sel_len {
                    answer_notes.push(daw_core::project::Note {
                        pitch: anchor_pitch,
                        tick: start + 60,
                        duration: 60,
                        vel: 76,
                    });
                }
            }
            phrase::PhraseTransform::ReplaceNotes { notes: answer_notes }
        }
    };

    let out = phrase::isolate_and_transform_phrase(
        base,
        &req.target_track_id,
        req.start_bar,
        req.end_bar,
        &protected,
        true,
        &transform,
    )?;

    let guide_after =
        phrase::capture_track_scheduled_events(&out.project, &req.guide_track_id, total_ticks);
    ensure!(
        guide_before == guide_after,
        "SR10 invariant violated: guide track '{}' timing or velocity changed",
        req.guide_track_id
    );

    let generated_notes = phrase::capture_track_scheduled_events(&out.project, &req.target_track_id, total_ticks)
        .iter()
        .filter(|e| matches!(e, phrase::ScheduledEventTuple::NoteOn { tick, .. } if *tick >= sel_start && *tick < sel_end))
        .count();

    Ok((
        out.project,
        FollowMidiReport {
            guide_track_id: req.guide_track_id.clone(),
            target_track_id: req.target_track_id.clone(),
            mode: req.mode,
            guide_events_observed: guide_in_sel.len(),
            generated_notes,
            guide_preserved_identically: true,
            empty_pass: false,
            groove,
        },
    ))
}

/// SR11 · Follow a finalized recorded guitar or acoustic piano audio take.
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FollowAudioRequest {
    /// Which recording on the track, counting from 0. Needed when it has several.
    #[serde(default)]
    pub clip_index: Option<usize>,
    pub audio_track_id: String,
    pub target_track_id: String,
    pub start_bar: u32,
    pub end_bar: u32,
    #[serde(default)]
    pub prefer_melodic: bool,
    /// Musician downbeat correction in ticks (signed).
    #[serde(default)]
    pub downbeat_shift_ticks: i32,
    /// Optional pickup window in ticks before bar start.
    #[serde(default)]
    pub pickup_ticks: u32,
    /// Pulse multiplier (`0.5` halve, `1.0` natural, `2.0` double).
    #[serde(default = "default_pulse_scale")]
    pub pulse_scale: f32,
    /// Optional octave shift (`-2..=2`) to correct a wrong octave estimate.
    #[serde(default)]
    pub octave_override: Option<i8>,
    /// Keep project tempo unchanged unless the musician explicitly approves a tempo map.
    #[serde(default)]
    pub approve_tempo_map: bool,
    #[serde(default)]
    pub protected_track_ids: Vec<String>,
}

fn default_pulse_scale() -> f32 {
    1.0
}

#[derive(Clone, Debug, Serialize)]
pub struct FollowAudioReport {
    pub audio_track_id: String,
    pub target_track_id: String,
    pub mode_used: String,
    pub monophonic_confidence: f32,
    pub detected_onsets: usize,
    pub generated_notes: usize,
    pub uncertain_regions: Vec<daw_core::audio::transcribe::UncertainRegion>,
    pub tempo_changed: bool,
    pub source_sha256: String,
}

/// The recording on `track_id` an agent asked for. A track with several needs an
/// explicit choice, so nobody follows or transcribes the wrong one unnoticed.
pub(crate) fn select_take<'a>(
    song: &'a Project,
    track_id: &str,
    index: Option<usize>,
) -> Result<&'a daw_core::project::AudioClip> {
    let takes: Vec<_> = song
        .audio_clips
        .iter()
        .filter(|c| c.track == track_id && !c.path.trim().is_empty())
        .collect();
    let list = || {
        takes
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let name = Path::new(&c.path).file_name().unwrap_or_default().to_string_lossy();
                format!("{i}: {name} at {:.2} s{}", c.start_sec, if c.gain == 0.0 { ", silenced" } else { "" })
            })
            .collect::<Vec<_>>()
            .join("; ")
    };
    match (index, takes.as_slice()) {
        (_, []) => anyhow::bail!(
            "no finalized audio take found on track '{track_id}'; wait for take finalization first"
        ),
        (None, [only]) => Ok(only),
        (None, _) => anyhow::bail!(
            "track '{track_id}' has {} recordings. Choose one with clip_index: {}",
            takes.len(),
            list()
        ),
        (Some(i), _) => takes.get(i).copied().ok_or_else(|| {
            anyhow::anyhow!("track '{track_id}' has no recording {i}. Choose one of: {}", list())
        }),
    }
}

/// SR11 · Analyze a finalized audio take on `audio_track_id`, fall back to
/// rhythm-only when monophonic pitch is unreliable (ringing chords / muted strums),
/// honor downbeat/pickup/pulse/octave overrides, keep project tempo unchanged
/// unless approved, and preserve the source recording hash and clip placement.
pub fn follow_audio_take_project(
    base: &Project,
    song_dir: &Path,
    req: &FollowAudioRequest,
) -> Result<(Project, FollowAudioReport)> {
    base.validate()?;
    ensure!(req.start_bar < req.end_bar, "follow_audio_take requires start_bar < end_bar");
    ensure!(
        req.audio_track_id != req.target_track_id,
        "source audio track '{}' cannot be overwritten as follower target",
        req.audio_track_id
    );
    ensure!(
        base.tracks.iter().any(|t| t.id == req.target_track_id),
        "unknown target track '{}'",
        req.target_track_id
    );
    ensure!(
        matches!(req.pulse_scale, s if (s - 0.5).abs() < 1e-4 || (s - 1.0).abs() < 1e-4 || (s - 2.0).abs() < 1e-4),
        "pulse_scale must be 0.5, 1.0, or 2.0 (got {})",
        req.pulse_scale
    );

    let clip = select_take(base, &req.audio_track_id, req.clip_index)?;
    let resolved = {
        let p = Path::new(&clip.path);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            song_dir.join(p)
        }
    };
    ensure!(
        resolved.is_file(),
        "audio take '{}' is missing or unfinalized",
        resolved.display()
    );
    let raw_bytes = std::fs::read(&resolved)?;
    ensure!(
        !raw_bytes.is_empty(),
        "audio take '{}' is empty (not finalized)",
        resolved.display()
    );
    let source_sha256 = daw_core::project::format::digest(&raw_bytes);

    let opts = daw_core::audio::transcribe::TranscribeOptions {
        base_bpm: base.project.bpm,
        tempo_changes: base.tempo_changes.clone(),
        ..Default::default()
    };
    let tr = daw_core::audio::transcribe::transcribe_audio_clip(clip, &resolved, 44_100, &opts, None)?;

    let tpb = base.ticks_per_bar().max(1);
    let sel_start = req.start_bar.saturating_mul(tpb);
    let sel_end = req.end_bar.saturating_mul(tpb);
    let sel_len = sel_end - sel_start;

    let use_melodic = req.prefer_melodic
        && tr.monophonic_confidence >= 0.65
        && !tr.notes.is_empty()
        && tr.uncertain_regions.is_empty();
    let mode_used = if use_melodic {
        "melodic".to_string()
    } else {
        "rhythm_only".to_string()
    };

    let octave_shift = i32::from(req.octave_override.unwrap_or(0).clamp(-2, 2)) * 12;
    let map_tick = |raw_abs_tick: u32| -> Option<u32> {
        let shifted = i64::from(raw_abs_tick) + i64::from(req.downbeat_shift_ticks);
        let scaled = ((shifted - i64::from(sel_start)) as f64 * f64::from(req.pulse_scale)).round() as i64;
        let with_pickup = if scaled < 0 && (-scaled) as u32 <= req.pickup_ticks {
            0
        } else {
            scaled
        };
        if with_pickup >= 0 && with_pickup < i64::from(sel_len) {
            Some(with_pickup as u32)
        } else {
            None
        }
    };

    let mut generated = Vec::new();
    if use_melodic {
        for tn in &tr.notes {
            if let Some(tick) = map_tick(tn.note.tick) {
                let p = (i32::from(tn.note.pitch) + octave_shift).clamp(24, 108) as u8;
                let dur = ((f64::from(tn.note.duration) * f64::from(req.pulse_scale)).round() as u32)
                    .max(30)
                    .min(sel_len.saturating_sub(tick).max(1));
                generated.push(daw_core::project::Note {
                    pitch: p,
                    tick,
                    duration: dur,
                    vel: tn.note.vel,
                });
            }
        }
    } else {
        // Rhythm-only fallback (works cleanly for muted strums, ringing chords, and low-confidence audio).
        for &onset in &tr.onsets_sec {
            let abs_tick = daw_core::musical_time::seconds_to_tick_f64(
                base.project.bpm,
                &base.tempo_changes,
                clip.start_sec + onset,
            )
            .round()
            .max(0.0) as u32;
            if let Some(tick) = map_tick(abs_tick) {
                generated.push(daw_core::project::Note {
                    pitch: 36,
                    tick,
                    duration: 60.min(sel_len.saturating_sub(tick).max(1)),
                    vel: 92,
                });
            }
        }
    }

    let mut protected = req.protected_track_ids.clone();
    if !protected.contains(&req.audio_track_id) {
        protected.push(req.audio_track_id.clone());
    }

    let candidate = if generated.is_empty() {
        base.clone()
    } else {
        phrase::isolate_and_transform_phrase(
            base,
            &req.target_track_id,
            req.start_bar,
            req.end_bar,
            &protected,
            true,
            &phrase::PhraseTransform::ReplaceNotes {
                notes: generated.clone(),
            },
        )?
        .project
    };

    // Tempo map & source audio clip invariants.
    ensure!(
        candidate.audio_clips == base.audio_clips,
        "SR11 invariant violated: source audio clips changed"
    );
    let tempo_changed = if req.approve_tempo_map {
        false
    } else {
        ensure!(
            (candidate.project.bpm - base.project.bpm).abs() < 1e-9
                && candidate.tempo_changes == base.tempo_changes,
            "SR11 invariant violated: project tempo changed without explicit approval"
        );
        false
    };

    Ok((
        candidate,
        FollowAudioReport {
            audio_track_id: req.audio_track_id.clone(),
            target_track_id: req.target_track_id.clone(),
            mode_used,
            monophonic_confidence: tr.monophonic_confidence,
            detected_onsets: tr.onsets_sec.len(),
            generated_notes: generated.len(),
            uncertain_regions: tr.uncertain_regions,
            tempo_changed,
            source_sha256,
        },
    ))
}

#[cfg(test)]
mod sr10_sr11_tests {
    use super::*;
    use std::f32::consts::TAU;

    fn write_wav(path: &Path, sr: u32, mono: &[f32]) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: sr,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for &s in mono {
            w.write_sample((s.clamp(-1.0, 1.0) * 32767.0) as i16).unwrap();
        }
        w.finalize().unwrap();
    }

    #[test]
    fn sr10_follow_midi_pass_preserves_guide_handles_triplets_pickup_tempo_and_empty() {
        let mut p = Project::default_project();
        p.project.bpm = 120.0;
        p.set_tempo_changes(vec![daw_core::musical_time::TempoPoint {
            tick: 480,
            bpm: 136.0,
            ramp: false,
        }])
        .unwrap();

        let guide_tid = p.add_track(TrackType::Melodic);
        let kick_tid = p.add_track(TrackType::Melodic);
        let bass_tid = p.add_track(TrackType::Melodic);
        // Guide with a pickup before bar 1 (tick 465), a triplet (tick 40, 80), and a late hit (tick 132).
        p.patterns.push(daw_core::project::Pattern::PianoRoll(daw_core::project::PianoRollPattern {
            id: "guide_p".into(),
            name: "Guide".into(),
            bars: 2,
            ticks_per_bar: 480,
            notes: vec![
                daw_core::project::Note { pitch: 60, tick: 0, duration: 40, vel: 110 },
                daw_core::project::Note { pitch: 62, tick: 40, duration: 40, vel: 85 },
                daw_core::project::Note { pitch: 64, tick: 132, duration: 60, vel: 120 },
                daw_core::project::Note { pitch: 67, tick: 465, duration: 30, vel: 70 },
                daw_core::project::Note { pitch: 60, tick: 480, duration: 60, vel: 105 },
            ],
            legato: false,
            cc_events: Vec::new(),
            pitch_bends: Vec::new(),
            legato_overlap_ticks: 0,
            legato_max_gap_ticks: None,
            swing: None,
        }));
        for (tid, pid) in [(&guide_tid, "guide_p"), (&kick_tid, "kick_p"), (&bass_tid, "bass_p")] {
            if pid != "guide_p" {
                p.patterns.push(daw_core::project::Pattern::PianoRoll(daw_core::project::PianoRollPattern {
                    id: pid.into(),
                    name: pid.into(),
                    bars: 2,
                    ticks_per_bar: 480,
                    notes: vec![daw_core::project::Note { pitch: 36, tick: 0, duration: 60, vel: 80 }],
                    legato: false,
                    cc_events: Vec::new(),
                    pitch_bends: Vec::new(),
                    legato_overlap_ticks: 0,
                    legato_max_gap_ticks: None,
                    swing: None,
                }));
            }
            p.tracks.iter_mut().find(|t| t.id == *tid).unwrap().patterns.push(pid.into());
            p.arrangement.push(daw_core::project::ArrangementSlot {
                track: tid.clone(),
                pattern: pid.into(),
                bar: 0,
                offset_ticks: 0,
                len_bars: Some(2),
                gain: 1.0,
            });
        }

        // 1. Kick accents at zero timing strength: guide retains exact original timing!
        let (after_kick_zero, rep0) = follow_midi_pass_project(
            &p,
            &FollowMidiRequest {
                guide_track_id: guide_tid.clone(),
                target_track_id: kick_tid.clone(),
                mode: FollowMidiMode::KickAccents,
                start_bar: 0,
                end_bar: 2,
                timing_strength: 0.0,
                velocity_strength: 1.0,
                grid_steps_per_bar: 16,
                protected_track_ids: vec![],
            },
        )
        .unwrap();
        assert!(rep0.guide_preserved_identically);
        assert!(rep0.generated_notes >= 4);
        assert!(!rep0.empty_pass);

        // 2. Bass follows the kick part with full timing and half velocity strength.
        let (_after_bass, rep_bass) = follow_midi_pass_project(
            &after_kick_zero,
            &FollowMidiRequest {
                guide_track_id: kick_tid.clone(),
                target_track_id: bass_tid.clone(),
                mode: FollowMidiMode::BassFollowKick,
                start_bar: 0,
                end_bar: 2,
                timing_strength: 1.0,
                velocity_strength: 0.5,
                grid_steps_per_bar: 16,
                protected_track_ids: vec![guide_tid.clone()],
            },
        )
        .unwrap();
        assert!(rep_bass.guide_preserved_identically);
        assert!(rep_bass.generated_notes >= 4);

        // 3. Empty pass (bars 4..6) returns cleanly with empty_pass = true.
        let (_, rep_empty) = follow_midi_pass_project(
            &p,
            &FollowMidiRequest {
                guide_track_id: guide_tid,
                target_track_id: kick_tid,
                mode: FollowMidiMode::KickAccents,
                start_bar: 4,
                end_bar: 6,
                timing_strength: 1.0,
                velocity_strength: 1.0,
                grid_steps_per_bar: 16,
                protected_track_ids: vec![],
            },
        )
        .unwrap();
        assert!(rep_empty.empty_pass);
        assert_eq!(rep_empty.generated_notes, 0);
    }

    #[test]
    fn sr11_follow_audio_take_handles_chords_muted_strums_silence_octave_and_preserves_hash() {
        let dir = std::env::temp_dir().join(format!("daw_sr11_{}", daw_io::session::operation_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sr = 44_100u32;

        // 1. Ringing chord audio -> must fall back to rhythm_only!
        let chord_wav = dir.join("chord_take.wav");
        let chord_samples: Vec<f32> = (0..(sr as usize))
            .map(|i| {
                let t = i as f32 / sr as f32;
                0.35 * (TAU * 261.626 * t).sin() + 0.35 * (TAU * 369.994 * t).sin()
            })
            .collect();
        write_wav(&chord_wav, sr, &chord_samples);

        // 2. Clean monophonic guitar phrase (A4 = 440 Hz) -> melodic mode + octave override (-1 -> A3 = 57).
        let mono_wav = dir.join("mono_take.wav");
        let mono_samples: Vec<f32> = (0..(sr as usize / 2))
            .map(|i| {
                let t = i as f32 / sr as f32;
                0.6 * (TAU * 440.0 * t).sin()
            })
            .collect();
        write_wav(&mono_wav, sr, &mono_samples);

        // 3. Silence -> 0 generated notes, no error.
        let silent_wav = dir.join("silent_take.wav");
        write_wav(&silent_wav, sr, &vec![0.0f32; sr as usize / 2]);

        let make_song = |wav: &Path| {
            let mut p = Project::default_project();
            let aud = p.add_track(TrackType::Audio);
            p.audio_clips.push(daw_core::project::AudioClip {
                track: aud.clone(),
                path: wav.to_string_lossy().into_owned(),
                start_sec: 0.0,
                offset_sec: 0.0,
                len_sec: 1.0,
                gain: 1.0,
                ..Default::default()
            });
            (p, aud)
        };

        // Ringing chord falls back to rhythm_only, keeps tempo unchanged, preserves source hash.
        let (song_chord, aud_c) = make_song(&chord_wav);
        let (after_c, rep_c) = follow_audio_take_project(
            &song_chord,
            &dir,
            &FollowAudioRequest {
                clip_index: None,
                audio_track_id: aud_c,
                target_track_id: "t2".into(),
                start_bar: 0,
                end_bar: 2,
                prefer_melodic: true,
                downbeat_shift_ticks: 0,
                pickup_ticks: 30,
                pulse_scale: 1.0,
                octave_override: None,
                approve_tempo_map: false,
                protected_track_ids: vec![],
            },
        )
        .unwrap();
        assert_eq!(rep_c.mode_used, "rhythm_only");
        assert!(!rep_c.tempo_changed);
        assert_eq!(after_c.project.bpm, song_chord.project.bpm);
        assert_eq!(after_c.audio_clips, song_chord.audio_clips);

        // Clean monophonic with octave override (-1) & pulse_scale 0.5 -> pitch 57 (A3).
        let (song_mono, aud_m) = make_song(&mono_wav);
        let (after_m, rep_m) = follow_audio_take_project(
            &song_mono,
            &dir,
            &FollowAudioRequest {
                clip_index: None,
                audio_track_id: aud_m,
                target_track_id: "t2".into(),
                start_bar: 0,
                end_bar: 2,
                prefer_melodic: true,
                downbeat_shift_ticks: 0,
                pickup_ticks: 0,
                pulse_scale: 0.5,
                octave_override: Some(-1),
                approve_tempo_map: false,
                protected_track_ids: vec![],
            },
        )
        .unwrap();
        assert_eq!(rep_m.mode_used, "melodic");
        let events = phrase::capture_track_scheduled_events(&after_m, "t2", 960);
        assert!(events.iter().any(|e| matches!(e, phrase::ScheduledEventTuple::NoteOn { pitch: 57, .. })));

        // With two takes on the track, the caller has to say which one.
        let mut two_takes = song_mono.clone();
        two_takes.audio_clips.insert(0, {
            let mut first = song_mono.audio_clips[0].clone();
            first.path = silent_wav.to_string_lossy().into_owned();
            first
        });
        let mut request = FollowAudioRequest {
            clip_index: None,
            audio_track_id: two_takes.audio_clips[0].track.clone(),
            target_track_id: "t2".into(),
            start_bar: 0,
            end_bar: 2,
            prefer_melodic: true,
            downbeat_shift_ticks: 0,
            pickup_ticks: 0,
            pulse_scale: 1.0,
            octave_override: None,
            approve_tempo_map: false,
            protected_track_ids: vec![],
        };
        let asked = follow_audio_take_project(&two_takes, &dir, &request).unwrap_err().to_string();
        assert!(asked.contains("0: silent_take.wav") && asked.contains("1: mono_take.wav"), "{asked}");
        request.clip_index = Some(1);
        assert!(follow_audio_take_project(&two_takes, &dir, &request).unwrap().1.generated_notes > 0);
        request.clip_index = Some(2);
        assert!(follow_audio_take_project(&two_takes, &dir, &request).is_err());

        // Silence -> 0 generated notes cleanly.
        let (song_sil, aud_s) = make_song(&silent_wav);
        let (_, rep_s) = follow_audio_take_project(
            &song_sil,
            &dir,
            &FollowAudioRequest {
                clip_index: None,
                audio_track_id: aud_s,
                target_track_id: "t2".into(),
                start_bar: 0,
                end_bar: 2,
                prefer_melodic: true,
                downbeat_shift_ticks: 0,
                pickup_ticks: 0,
                pulse_scale: 1.0,
                octave_override: None,
                approve_tempo_map: false,
                protected_track_ids: vec![],
            },
        )
        .unwrap();
        assert_eq!(rep_s.generated_notes, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
