//! Deterministic Tier-0 voice-intent parser and drum mini-notation transforms.

use crate::composition::Part;
use crate::generative::euclidean;
use crate::jam::clock::{ClockEstimate, GrooveDensity, GrooveFeel};
use crate::jam::horizon::{target_bars, JamMode};
use crate::jam::template::JamRoleMap;
use crate::mini_notation;
use crate::musical_time::{MAX_BPM, MIN_BPM};
use crate::project::LoopRegion;
use crate::session::Edit;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const SWING_STEP: f32 = 0.12;
const GAIN_UP_3DB: f32 = 1.412_537_6;
const GAIN_DOWN_3DB: f32 = 0.707_945_8;
const MAX_TRACK_VOLUME: f32 = 2.0;
const TEMPO_STEP_BPM: f64 = 5.0;
const DEFAULT_FILL_MINI: &str = "bd ~ bd ~, ~ sd [sd sd] [sd sd], ~ ~ ~ oh";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GrooveSnapshot {
    pub drum_track_id: String,
    pub drum_mini: String,
    pub drum_swing: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JamShadowState {
    pub roles: JamRoleMap,
    pub mode: JamMode,
    /// Zero-based playhead bar (display bar is `current_bar + 1`).
    pub current_bar: u32,
    pub loop_region: LoopRegion,
    pub rolling: bool,
    pub bpm: f64,
    pub ticks_per_bar: u32,
    pub drum_mini: String,
    pub drum_swing: f32,
    pub drum_volume: f32,
    pub bass_volume: f32,
    pub keys_volume: f32,
    pub guitar_volume: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Tier0Action {
    Stop,
    Pause,
    Play,
    Undo,
    Redo,
    Save,
    SaveSnapshot,
    HoldBand,
    ResumeBand,
    Blocked { reason: String },
    Edits { label: String, edits: Vec<Edit> },
}

pub fn starter_drum_mini(density: GrooveDensity, feel: GrooveFeel) -> String {
    match (density, feel) {
        (GrooveDensity::Sparse, GrooveFeel::Straight) => "bd ~ ~ ~, ~ sd ~ sd, hh*4",
        (GrooveDensity::Sparse, GrooveFeel::Swung) => "bd ~ bd ~, ~ sd ~ sd, [hh ~ hh]*2",
        (GrooveDensity::Eighths, GrooveFeel::Straight) => "bd*4, ~ sd ~ sd, hh*8",
        (GrooveDensity::Eighths, GrooveFeel::Swung) => "bd ~ bd ~, ~ sd ~ sd, [hh ~ hh]*4",
        (GrooveDensity::Busy, GrooveFeel::Straight) => {
            "bd ~ bd [~ bd], ~ sd ~ sd, [hh*4] [hh*4] [hh*4] [hh hh oh hh]"
        }
        (GrooveDensity::Busy, GrooveFeel::Swung) => {
            "bd ~ bd [~ bd], ~ sd ~ sd, [hh ~ hh] [hh ~ hh] [hh ~ hh] [hh oh hh]"
        }
    }
    .to_owned()
}

pub fn parse_tier0(
    transcript: &str,
    state: &JamShadowState,
    clock: &ClockEstimate,
) -> Option<Tier0Action> {
    let norm = normalize(transcript);
    if norm.is_empty() {
        return None;
    }

    match norm.as_str() {
        "stop" => return Some(Tier0Action::Stop),
        "pause" => return Some(Tier0Action::Pause),
        "play" | "resume" => return Some(Tier0Action::Play),
        "undo" | "go back" => return Some(Tier0Action::Undo),
        "redo" => return Some(Tier0Action::Redo),
        "save" => return Some(Tier0Action::Save),
        "save snapshot" => return Some(Tier0Action::SaveSnapshot),
        "hold band" => return Some(Tier0Action::HoldBand),
        "resume band" => return Some(Tier0Action::ResumeBand),
        _ => {}
    }

    let bars = target_bars(state.mode, state.current_bar, &state.loop_region);
    let base_drum = if state.drum_mini.trim().is_empty() {
        starter_drum_mini(clock.density, clock.feel)
    } else {
        state.drum_mini.clone()
    };

    if matches!(
        norm.as_str(),
        "drums" | "bring in drums" | "drums in" | "band in"
    ) {
        let mini = starter_drum_mini(clock.density, clock.feel);
        return Some(Tier0Action::Edits {
            label: "Starter drums".into(),
            edits: vec![compose_drums(&state.roles.drums, bars, mini)],
        });
    }

    if let Some(action) = parse_drum_transform(&norm, &base_drum, bars, state) {
        return Some(action);
    }

    if let Some(action) = parse_tempo_command(&norm, bars, state) {
        return Some(action);
    }

    if let Some(action) = parse_mix_command(&norm, state) {
        return Some(action);
    }

    None
}

fn normalize(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '.' | ',' | '!' | '?' | ';' | ':' | '"' | '\'' => ' ',
            other => other.to_ascii_lowercase(),
        })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn compose_drums(track_id: &str, bars: [u32; 2], mini: String) -> Edit {
    Edit::ComposeHorizon {
        bars,
        parts: vec![Part {
            track: track_id.to_owned(),
            rhythm: None,
            mini: Some(mini),
            root: None,
            scale: None,
            vel: Some(96),
            humanize: None,
            follow: None,
            replace: true,
        }],
    }
}

fn parse_drum_transform(
    norm: &str,
    base_drum: &str,
    bars: [u32; 2],
    state: &JamShadowState,
) -> Option<Tier0Action> {
    let drum_id = &state.roles.drums;
    match norm {
        "half time" | "half-time" | "halftime" => {
            let mini = halftime_drum_mini(base_drum);
            Some(Tier0Action::Edits {
                label: "Half-time drums".into(),
                edits: vec![compose_drums(drum_id, bars, mini)],
            })
        }
        "double time" | "double-time" | "doubletime" => {
            let mini = doubletime_drum_mini(base_drum);
            Some(Tier0Action::Edits {
                label: "Double-time drums".into(),
                edits: vec![compose_drums(drum_id, bars, mini)],
            })
        }
        "busier" | "more busy" | "denser" => {
            let mini = step_density_drum_mini(base_drum, 1);
            Some(Tier0Action::Edits {
                label: "Busier drums".into(),
                edits: vec![compose_drums(drum_id, bars, mini)],
            })
        }
        "simpler" | "less busy" | "sparser" => {
            let mini = step_density_drum_mini(base_drum, -1);
            Some(Tier0Action::Edits {
                label: "Simpler drums".into(),
                edits: vec![compose_drums(drum_id, bars, mini)],
            })
        }
        "more swing" | "add swing" | "swing" => Some(Tier0Action::Edits {
            label: "More swing".into(),
            edits: vec![Edit::Swing {
                track_id: Some(drum_id.clone()),
                start_bar: bars[0] - 1,
                end_bar: bars[1],
                swing: (state.drum_swing + SWING_STEP).clamp(0.0, 1.0),
            }],
        }),
        "less swing" => Some(Tier0Action::Edits {
            label: "Less swing".into(),
            edits: vec![Edit::Swing {
                track_id: Some(drum_id.clone()),
                start_bar: bars[0] - 1,
                end_bar: bars[1],
                swing: (state.drum_swing - SWING_STEP).clamp(0.0, 1.0),
            }],
        }),
        "straight" | "no swing" => Some(Tier0Action::Edits {
            label: "Straight feel".into(),
            edits: vec![Edit::Swing {
                track_id: Some(drum_id.clone()),
                start_bar: bars[0] - 1,
                end_bar: bars[1],
                swing: 0.0,
            }],
        }),
        "drop the kick" | "drop kick" | "mute kick" | "mute the kick" | "no kick" => {
            Some(filter_layer_action(drum_id, base_drum, bars, "Drop kick", |f| {
                f != DrumFamily::Kick
            }))
        }
        "drop the hats" | "drop hats" | "mute hats" | "mute the hats" | "no hats"
        | "drop hi hat" | "drop hi hats" | "mute hi hat" | "mute hi hats" | "drop hi-hat"
        | "mute hi-hat" | "drop hihats" | "mute hihats" => {
            Some(filter_layer_action(drum_id, base_drum, bars, "Mute hats", |f| {
                f != DrumFamily::Hat
            }))
        }
        "drop the snare" | "drop snare" | "mute snare" | "mute the snare" | "no snare" => {
            Some(filter_layer_action(drum_id, base_drum, bars, "Drop snare", |f| {
                f != DrumFamily::Snare
            }))
        }
        "only kick and snare" => {
            Some(filter_layer_action(
                drum_id,
                base_drum,
                bars,
                "Only kick and snare",
                |f| matches!(f, DrumFamily::Kick | DrumFamily::Snare),
            ))
        }
        "fill" | "drum fill" => {
            let mut edits = vec![compose_drums(
                drum_id,
                [bars[0], bars[0]],
                DEFAULT_FILL_MINI.to_owned(),
            )];
            if bars[1] > bars[0] {
                edits.push(compose_drums(
                    drum_id,
                    [bars[0] + 1, bars[1]],
                    base_drum.to_owned(),
                ));
            }
            Some(Tier0Action::Edits {
                label: "Drum fill".into(),
                edits,
            })
        }
        _ => None,
    }
}

fn filter_layer_action(
    drum_id: &str,
    base_drum: &str,
    bars: [u32; 2],
    label: &str,
    keep: impl Fn(DrumFamily) -> bool,
) -> Tier0Action {
    match filter_drum_mini(base_drum, keep) {
        Some(mini) => Tier0Action::Edits {
            label: label.into(),
            edits: vec![compose_drums(drum_id, bars, mini)],
        },
        None => Tier0Action::Edits {
            label: label.into(),
            edits: vec![Edit::Track {
                id: drum_id.to_owned(),
                volume: None,
                pan: None,
                muted: Some(true),
            }],
        },
    }
}

fn parse_tempo_command(norm: &str, bars: [u32; 2], state: &JamShadowState) -> Option<Tier0Action> {
    let (label, target_bpm) = match norm {
        "faster" | "speed up" => ("Faster tempo".into(), state.bpm + TEMPO_STEP_BPM),
        "slower" | "slow down" => ("Slower tempo".into(), state.bpm - TEMPO_STEP_BPM),
        other => {
            let val_str = other
                .strip_prefix("set tempo ")
                .or_else(|| other.strip_prefix("tempo "))
                .or_else(|| other.strip_suffix(" bpm"))?;
            let bpm: f64 = val_str.trim().parse().ok()?;
            if !bpm.is_finite() {
                return None;
            }
            (format!("Tempo {:.1} BPM", bpm.clamp(MIN_BPM, MAX_BPM)), bpm)
        }
    };
    let clamped = target_bpm.clamp(MIN_BPM, MAX_BPM);
    if state.rolling {
        match state.mode {
            JamMode::Linear => Some(Tier0Action::Edits {
                label,
                edits: vec![Edit::AddTempoChange {
                    tick: (bars[0] - 1).saturating_mul(state.ticks_per_bar),
                    bpm: clamped,
                    ramp: false,
                }],
            }),
            JamMode::Loop => Some(Tier0Action::Blocked {
                reason: "tempo changes are blocked during Loop Jam".into(),
            }),
        }
    } else {
        Some(Tier0Action::Edits {
            label,
            edits: vec![Edit::Tempo { bpm: clamped }],
        })
    }
}

fn parse_mix_command(norm: &str, state: &JamShadowState) -> Option<Tier0Action> {
    if let Some(target) = norm.strip_prefix("mute ") {
        let (id, _) = resolve_role(target, state)?;
        return Some(Tier0Action::Edits {
            label: format!("Mute {target}"),
            edits: vec![Edit::Track {
                id,
                volume: None,
                pan: None,
                muted: Some(true),
            }],
        });
    }
    if let Some(target) = norm.strip_prefix("unmute ") {
        let (id, _) = resolve_role(target, state)?;
        return Some(Tier0Action::Edits {
            label: format!("Unmute {target}"),
            edits: vec![Edit::Track {
                id,
                volume: None,
                pan: None,
                muted: Some(false),
            }],
        });
    }
    let (up, target) = if let Some(t) = norm
        .strip_prefix("louder ")
        .or_else(|| norm.strip_prefix("turn up "))
    {
        (true, t)
    } else if let Some(t) = norm
        .strip_prefix("quieter ")
        .or_else(|| norm.strip_prefix("softer ")
        .or_else(|| norm.strip_prefix("turn down ")))
    {
        (false, t)
    } else {
        return None;
    };
    let (id, cur_vol) = resolve_role(target, state)?;
    let next_vol = if up {
        let base = if cur_vol <= 0.001 { 0.15 } else { cur_vol * GAIN_UP_3DB };
        base.clamp(0.0, MAX_TRACK_VOLUME)
    } else {
        (cur_vol * GAIN_DOWN_3DB).clamp(0.0, MAX_TRACK_VOLUME)
    };
    Some(Tier0Action::Edits {
        label: format!("{} {target}", if up { "Louder" } else { "Quieter" }),
        edits: vec![Edit::Track {
            id,
            volume: Some(next_vol),
            pan: None,
            muted: None,
        }],
    })
}

fn resolve_role(name: &str, state: &JamShadowState) -> Option<(String, f32)> {
    match name {
        "drums" | "drum" => Some((state.roles.drums.clone(), state.drum_volume)),
        "bass" => Some((state.roles.bass.clone(), state.bass_volume)),
        "keys" | "piano" | "ep" => Some((state.roles.keys.clone(), state.keys_volume)),
        "guitar" => Some((state.roles.guitar.clone(), state.guitar_volume)),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrumFamily {
    Kick,
    Snare,
    Rim,
    Hat,
    Other,
}

fn canonical_drum_token(raw: &str) -> (String, DrumFamily) {
    match mini_notation::resolve_token(raw) {
        Some(35 | 36) => ("bd".into(), DrumFamily::Kick),
        Some(37) => ("rs".into(), DrumFamily::Rim),
        Some(38) => ("sd".into(), DrumFamily::Snare),
        Some(39) => ("cp".into(), DrumFamily::Snare),
        Some(46) => ("oh".into(), DrumFamily::Hat),
        Some(42 | 44) => ("hh".into(), DrumFamily::Hat),
        Some(_) => (raw.to_owned(), DrumFamily::Other),
        None => (raw.to_owned(), DrumFamily::Other),
    }
}

fn parse_layers(mini: &str) -> BTreeMap<String, Vec<f64>> {
    let mut layers: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let Ok(events) = mini_notation::parse(mini) else {
        return layers;
    };
    for ev in events {
        if mini_notation::resolve_token(&ev.value).is_none() {
            continue;
        }
        let (tok, _) = canonical_drum_token(&ev.value);
        layers.entry(tok).or_default().push(ev.begin);
    }
    layers
}

fn fits_grid(positions: &[f64], grid: usize) -> bool {
    positions.iter().all(|&p| {
        let scaled = p * grid as f64;
        (scaled - scaled.round()).abs() < 1e-2
    })
}

fn best_grid_for(positions: &[f64]) -> usize {
    for grid in [4, 8, 12, 16, 24, 48] {
        if fits_grid(positions, grid) {
            return grid;
        }
    }
    48
}

fn is_triplet_layer(positions: &[f64]) -> bool {
    !positions.is_empty()
        && !fits_grid(positions, 16)
        && (fits_grid(positions, 12) || fits_grid(positions, 24))
}

fn render_layers(layers: &BTreeMap<String, Vec<f64>>) -> Option<String> {
    let mut parts = Vec::new();
    for (tok, positions) in layers {
        if positions.is_empty() {
            continue;
        }
        let grid_size = best_grid_for(positions);
        let mut grid = vec![false; grid_size];
        for &pos in positions {
            let step = (pos * grid_size as f64).round() as usize;
            if step < grid_size {
                grid[step] = true;
            }
        }
        if grid.iter().all(|&b| !b) {
            continue;
        }
        parts.push(render_grid(tok, &grid));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(", "))
    }
}

fn render_grid(tok: &str, grid: &[bool]) -> String {
    if grid.iter().all(|&b| b) {
        return format!("{tok}*{}", grid.len());
    }
    grid.iter()
        .map(|&b| if b { tok } else { "~" })
        .collect::<Vec<_>>()
        .join(" ")
}

fn filter_drum_mini(mini: &str, keep: impl Fn(DrumFamily) -> bool) -> Option<String> {
    let mut layers = parse_layers(mini);
    layers.retain(|tok, _| {
        let (_, fam) = canonical_drum_token(tok);
        keep(fam)
    });
    render_layers(&layers)
}

fn halftime_drum_mini(mini: &str) -> String {
    let layers = parse_layers(mini);
    let mut out = BTreeMap::new();
    for (tok, positions) in layers {
        let (_, fam) = canonical_drum_token(&tok);
        let stretched: Vec<f64> = positions
            .iter()
            .copied()
            .filter(|&p| p < 0.5 - 1e-6)
            .map(|p| p * 2.0)
            .collect();
        let mapped = match fam {
            DrumFamily::Snare => vec![0.5],
            DrumFamily::Kick if stretched.is_empty() => vec![0.0],
            DrumFamily::Other | DrumFamily::Rim if stretched.is_empty() => positions,
            _ => stretched,
        };
        if !mapped.is_empty() {
            out.insert(tok, mapped);
        }
    }
    render_layers(&out).unwrap_or_else(|| "bd ~ ~ ~, ~ ~ sd ~, hh*4".into())
}

fn doubletime_drum_mini(mini: &str) -> String {
    let layers = parse_layers(mini);
    let mut out = BTreeMap::new();
    for (tok, positions) in layers {
        let mut doubled = Vec::with_capacity(positions.len() * 2);
        for p in positions {
            doubled.push(p * 0.5);
            doubled.push(0.5 + p * 0.5);
        }
        if !doubled.is_empty() {
            out.insert(tok, doubled);
        }
    }
    render_layers(&out).unwrap_or_else(|| "bd*4, ~ sd ~ sd, hh*16".into())
}

fn step_density_drum_mini(mini: &str, delta: i32) -> String {
    let mut layers = parse_layers(mini);
    let groove_is_triplet = layers.values().any(|pos| is_triplet_layer(pos));
    let kick_count = layers.get("bd").map(|v| v.len()).unwrap_or(0);
    let hat_key = if layers.contains_key("hh") {
        Some("hh".to_owned())
    } else if layers.contains_key("oh") {
        Some("oh".to_owned())
    } else {
        None
    };
    let hat_count = hat_key
        .as_deref()
        .and_then(|k| layers.get(k).map(|v| v.len()))
        .unwrap_or(0);

    if kick_count > 0 {
        let pos = if groove_is_triplet {
            let steps: &[usize] = match (delta > 0, kick_count) {
                (true, 0..=1) => &[0, 6],
                (true, 2) => &[0, 5, 6],
                (true, 3) => &[0, 3, 6, 9],
                (true, _) => &[0, 2, 3, 6, 8, 9],
                (false, 0..=2) => &[0],
                (false, 3) => &[0, 6],
                (false, 4) => &[0, 5, 6],
                (false, _) => &[0, 3, 6, 9],
            };
            steps.iter().map(|&i| i as f64 / 12.0).collect()
        } else {
            let target_kicks = if delta > 0 {
                (kick_count + 1).min(8)
            } else {
                kick_count.saturating_sub(1).max(1)
            };
            euclidean(target_kicks, 8, 0)
                .into_iter()
                .enumerate()
                .filter_map(|(i, hit)| (hit == 1).then_some(i as f64 / 8.0))
                .collect()
        };
        layers.insert("bd".into(), pos);
    }

    if let Some(key) = hat_key {
        let pos: Vec<f64> = if groove_is_triplet {
            if delta > 0 {
                match hat_count {
                    0..=4 => [0, 2, 3, 5, 6, 8, 9, 11]
                        .into_iter()
                        .map(|i| i as f64 / 12.0)
                        .collect(),
                    5..=8 => (0..12).map(|i| i as f64 / 12.0).collect(),
                    _ => (0..24).map(|i| i as f64 / 24.0).collect(),
                }
            } else {
                match hat_count {
                    0..=4 => (0..4).map(|i| i as f64 / 4.0).collect(),
                    5..=8 => [0, 4, 6, 10]
                        .into_iter()
                        .map(|i| i as f64 / 12.0)
                        .collect(),
                    _ => [0, 2, 3, 5, 6, 8, 9, 11]
                        .into_iter()
                        .map(|i| i as f64 / 12.0)
                        .collect(),
                }
            }
        } else {
            let next_hats = if delta > 0 {
                match hat_count {
                    0..=3 => 4,
                    4..=7 => 8,
                    _ => 16,
                }
            } else {
                match hat_count {
                    0..=4 => 2,
                    5..=8 => 4,
                    _ => 8,
                }
            };
            (0..next_hats).map(|i| i as f64 / next_hats as f64).collect()
        };
        layers.insert(key, pos);
    }

    render_layers(&layers).unwrap_or_else(|| "bd ~ bd ~, ~ sd ~ sd, hh*4".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jam::template::ensure_jam_band_tracks;
    use crate::project::{Project, ProjectMeta};

    fn test_project_and_state() -> (Project, JamShadowState) {
        let mut project = Project {
            version: "0.1".into(),
            project: ProjectMeta {
                name: "Tier0 Test".into(),
                bpm: 120.0,
                time_signature: [4, 4],
                key: "A".into(),
                scale: "minor".into(),
                swing: 0.0,
                metronome: false,
                humanize: 0.0,
                timing: 0.0,
            },
            tracks: Vec::new(),
            patterns: Vec::new(),
            arrangement: Vec::new(),
            audio_clips: Vec::new(),
            nam_capture: None,
            returns: Default::default(),
            loop_region: LoopRegion::default(),
            tempo_changes: Vec::new(),
            sections: Vec::new(),
            chords: Vec::new(),
            recorded_passes: Vec::new(),
        };
        let roles = ensure_jam_band_tracks(&mut project, None);
        let state = JamShadowState {
            roles,
            mode: JamMode::Linear,
            current_bar: 4,
            loop_region: LoopRegion::default(),
            rolling: true,
            bpm: 120.0,
            ticks_per_bar: project.ticks_per_bar(),
            drum_mini: "bd*4, ~ sd ~ sd, hh*8".into(),
            drum_swing: 0.0,
            drum_volume: 0.8,
            bass_volume: 0.75,
            keys_volume: 0.75,
            guitar_volume: 0.8,
        };
        (project, state)
    }

    fn apply_edits(project: &mut Project, edits: &[Edit]) {
        for edit in edits {
            edit.apply(project)
                .unwrap_or_else(|e| panic!("edit {edit:?} failed: {e:#}"));
        }
    }

    #[test]
    fn starter_drum_mini_passes_apply_staged_for_every_density_and_feel() {
        let clock = ClockEstimate {
            bpm: Some(120.0),
            confidence: 0.9,
            density: GrooveDensity::Eighths,
            feel: GrooveFeel::Straight,
            beat_count: 8,
        };
        for density in [
            GrooveDensity::Sparse,
            GrooveDensity::Eighths,
            GrooveDensity::Busy,
        ] {
            for feel in [GrooveFeel::Straight, GrooveFeel::Swung] {
                let (mut project, state) = test_project_and_state();
                let mini = starter_drum_mini(density, feel);
                let action = parse_tier0(
                    "drums",
                    &state,
                    &ClockEstimate {
                        density,
                        feel,
                        ..clock.clone()
                    },
                )
                .expect("drums should parse");
                let Tier0Action::Edits { edits, .. } = action else {
                    panic!("expected Edits for drums, got {action:?}");
                };
                assert!(!mini.is_empty());
                apply_edits(&mut project, &edits);
            }
        }
    }

    #[test]
    fn tier0_parses_all_spec_mechanical_commands_and_defers_stylistic_prompts() {
        let clock = ClockEstimate {
            bpm: Some(120.0),
            confidence: 0.9,
            density: GrooveDensity::Eighths,
            feel: GrooveFeel::Straight,
            beat_count: 8,
        };

        let (base_project, state) = test_project_and_state();
        let seed_drums = |p: &mut Project| {
            let edit = Edit::Compose {
                bars: [1, 21],
                parts: vec![Part {
                    track: state.roles.drums.clone(),
                    rhythm: None,
                    mini: Some(state.drum_mini.clone()),
                    root: None,
                    scale: None,
                    vel: Some(96),
                    humanize: None,
                    follow: None,
                    replace: true,
                }],
            };
            edit.apply(p).unwrap();
        };

        assert!(matches!(
            parse_tier0("stop", &state, &clock),
            Some(Tier0Action::Stop)
        ));
        assert!(matches!(
            parse_tier0("undo", &state, &clock),
            Some(Tier0Action::Undo)
        ));
        assert!(matches!(
            parse_tier0("go back", &state, &clock),
            Some(Tier0Action::Undo)
        ));

        for cmd in [
            "mute hats",
            "louder drums",
            "half-time",
            "double-time",
            "busier",
            "simpler",
            "more swing",
            "straight",
            "drop the kick",
            "fill",
            "faster",
            "set tempo 128",
        ] {
            let mut project = base_project.clone();
            seed_drums(&mut project);
            let action = parse_tier0(cmd, &state, &clock)
                .unwrap_or_else(|| panic!("expected Tier0 match for '{cmd}'"));
            let Tier0Action::Edits { edits, .. } = action else {
                panic!("expected Edits for '{cmd}', got {action:?}");
            };
            assert!(!edits.is_empty(), "empty edits for '{cmd}'");
            apply_edits(&mut project, &edits);

            match cmd {
                "mute hats" | "half-time" | "double-time" | "busier" | "simpler"
                | "drop the kick" => {
                    assert!(
                        matches!(&edits[0], Edit::ComposeHorizon { bars: [6, 21], .. }),
                        "'{cmd}' should target [6, 21], got {edits:?}"
                    );
                }
                "louder drums" => {
                    assert!(
                        matches!(&edits[0], Edit::Track { id, volume: Some(_), .. } if id == "t_drums"),
                        "{edits:?}"
                    );
                }
                "more swing" | "straight" => {
                    assert!(
                        matches!(
                            &edits[0],
                            Edit::Swing {
                                track_id: Some(id),
                                start_bar: 5,
                                end_bar: 21,
                                ..
                            } if id == "t_drums"
                        ),
                        "{edits:?}"
                    );
                }
                "fill" => {
                    assert_eq!(edits.len(), 2, "fill should emit fill + restore: {edits:?}");
                    assert!(matches!(
                        &edits[0],
                        Edit::ComposeHorizon { bars: [6, 6], .. }
                    ));
                    assert!(matches!(
                        &edits[1],
                        Edit::ComposeHorizon { bars: [7, 21], .. }
                    ));
                }
                "faster" => {
                    assert!(matches!(
                        &edits[0],
                        Edit::AddTempoChange { tick, bpm, ramp: false }
                            if *tick == 5 * state.ticks_per_bar && (*bpm - 125.0).abs() < 1e-6
                    ));
                }
                "set tempo 128" => {
                    assert!(matches!(
                        &edits[0],
                        Edit::AddTempoChange { tick, bpm, ramp: false }
                            if *tick == 5 * state.ticks_per_bar && (*bpm - 128.0).abs() < 1e-6
                    ));
                }
                _ => unreachable!(),
            }
        }

        assert!(
            parse_tier0("make the chords disco-y", &state, &clock).is_none(),
            "stylistic prompt should route to Tier 1"
        );
        assert!(
            parse_tier0("add a walking bassline", &state, &clock).is_none(),
            "compositional prompt should route to Tier 1"
        );
    }

    #[test]
    fn session_batch_runs_fill_halftime_and_forward_undo_without_mutating_played_bars() {
        use crate::jam::horizon::forward_undo_edits;
        use crate::project::phrase::capture_track_scheduled_events;
        use crate::session::{Command, Request, Session, PROTOCOL_VERSION};

        let (project, mut state) = test_project_and_state();
        let mut session = Session::new(project).unwrap();
        let tpb = state.ticks_per_bar;
        let clock = ClockEstimate {
            bpm: Some(120.0),
            confidence: 0.9,
            density: GrooveDensity::Eighths,
            feel: GrooveFeel::Straight,
            beat_count: 8,
        };

        let mut op = 0u32;
        let mut run_batch = |session: &mut Session, label: &str, edits: Vec<Edit>| {
            op += 1;
            let resp = session.execute(&Request {
                version: PROTOCOL_VERSION,
                operation_id: format!("op-{op}"),
                expected_revision: Some(session.revision),
                expected_document_generation: None,
                command: Command::Batch {
                    label: label.into(),
                    edits,
                },
            });
            assert!(
                resp.error.is_none(),
                "batch '{label}' failed: {:?}",
                resp.error
            );
        };

        // 1. Seed initial [1, 16] drum clip.
        let initial_mini = "bd*4, ~ sd ~ sd, hh*8".to_owned();
        state.drum_mini = initial_mini.clone();
        run_batch(
            &mut session,
            "initial",
            vec![Edit::Compose {
                bars: [1, 16],
                parts: vec![Part {
                    track: state.roles.drums.clone(),
                    rhythm: None,
                    mini: Some(initial_mini.clone()),
                    root: None,
                    scale: None,
                    vel: Some(96),
                    humanize: None,
                    follow: None,
                    replace: true,
                }],
            }],
        );
        let played_through_bar_5 =
            capture_track_scheduled_events(&session.project, &state.roles.drums, 5 * tpb);

        // 2. Playhead at 0-based bar 4 (display bar 5): trigger "fill" ([6,6] + [7,21]).
        state.current_bar = 4;
        let Tier0Action::Edits { label, edits } = parse_tier0("fill", &state, &clock).unwrap()
        else {
            panic!("expected Edits for fill");
        };
        run_batch(&mut session, &label, edits);
        assert_eq!(
            played_through_bar_5,
            capture_track_scheduled_events(&session.project, &state.roles.drums, 5 * tpb),
            "fill mutated already-played bars 1..=5"
        );
        let played_through_bar_7 =
            capture_track_scheduled_events(&session.project, &state.roles.drums, 7 * tpb);

        // 3. Playhead moved to 0-based bar 6 (display bar 7): trigger "half-time" ([8,23])
        // spanning across the fill/base boundary and ending past bar 21.
        state.current_bar = 6;
        let Tier0Action::Edits { label, edits } =
            parse_tier0("half-time", &state, &clock).unwrap()
        else {
            panic!("expected Edits for half-time");
        };
        run_batch(&mut session, &label, edits);
        assert_eq!(
            played_through_bar_7,
            capture_track_scheduled_events(&session.project, &state.roles.drums, 7 * tpb),
            "half-time mutated already-played bars 1..=7"
        );

        // 4. Forward-only undo at 1-based bar 7 ([8, 23] ComposeHorizon + [7, 23) Swing).
        let prev = GrooveSnapshot {
            drum_track_id: state.roles.drums.clone(),
            drum_mini: initial_mini,
            drum_swing: 0.12,
        };
        let undo_edits = forward_undo_edits(&prev, 7, 23);
        run_batch(&mut session, "forward undo", undo_edits);
        assert_eq!(
            played_through_bar_7,
            capture_track_scheduled_events(&session.project, &state.roles.drums, 7 * tpb),
            "forward_undo_edits mutated already-played bars 1..=7"
        );

        // 5. Overlapping compose ranges on the same track in one batch must still be rejected.
        op += 1;
        let bad = session.execute(&Request {
            version: PROTOCOL_VERSION,
            operation_id: format!("op-{op}"),
            expected_revision: Some(session.revision),
            expected_document_generation: None,
            command: Command::Batch {
                label: "bad-overlap".into(),
                edits: vec![
                    compose_drums(&state.roles.drums, [8, 12], "bd*4".into()),
                    compose_drums(&state.roles.drums, [10, 14], "hh*8".into()),
                ],
            },
        });
        assert!(bad.error.is_some(), "overlapping compose ranges must fail");

        // 6. Cue draft validation must reject Edit::ComposeHorizon.
        let cue = crate::session::CueRequest {
            id: "c1".into(),
            document_generation: None,
            base_revision: session.revision,
            base_hash: "h".into(),
            track_id: state.roles.drums.clone(),
            track_name: "Drums".into(),
            start_bar: 0,
            end_bar: 4,
            scope: crate::session::CueScope::ThisOccurrence,
            repeat_count: 1,
            guide_track_ids: Vec::new(),
            protected_track_ids: Vec::new(),
            comments_context: Vec::new(),
            prompt: "test".into(),
            created_epoch_ms: 0,
            timeout_ms: 30_000,
        };
        assert!(crate::session::validate_cue_draft_edits(
            &session.project,
            &cue,
            &[compose_drums(&state.roles.drums, [1, 4], "bd*4".into())],
        )
        .is_err());
    }

    #[test]
    fn triplet_grooves_and_non_core_voices_survive_tier0_transforms() {
        let swung = starter_drum_mini(GrooveDensity::Eighths, GrooveFeel::Swung);
        let check_triplet_ticks = |mini: &str, allowed_mod: u32, label: &str| {
            let events = mini_notation::parse(mini)
                .unwrap_or_else(|e| panic!("{label}: invalid mini '{mini}': {e}"));
            let hh_ticks: Vec<u32> = events
                .iter()
                .filter(|e| e.value == "hh")
                .map(|e| (e.begin * 480.0).round() as u32)
                .collect();
            assert!(!hh_ticks.is_empty(), "{label}: missing hh in '{mini}'");
            assert!(
                hh_ticks.iter().all(|&t| t % allowed_mod == 0),
                "{label}: hh ticks {hh_ticks:?} snapped off triplet grid (mod {allowed_mod}) in '{mini}'"
            );
            assert!(
                hh_ticks.iter().any(|&t| t % 120 != 0 && t % 60 != 0),
                "{label}: lost swung triplet offbeats in {hh_ticks:?} ('{mini}')"
            );
        };

        check_triplet_ticks(&halftime_drum_mini(&swung), 40, "half-time");
        check_triplet_ticks(&doubletime_drum_mini(&swung), 20, "double-time");
        check_triplet_ticks(&step_density_drum_mini(&swung, 1), 40, "busier");
        check_triplet_ticks(&step_density_drum_mini(&swung, -1), 40, "simpler");

        let kit = "bd*4, ~ sd ~ sd, ~ ~ ~ rs, hh*8, cr ~ ~ ~, rd*4, ~ ~ ~ lt";
        for (name, transformed) in [
            ("half-time", halftime_drum_mini(kit)),
            ("double-time", doubletime_drum_mini(kit)),
            ("busier", step_density_drum_mini(kit, 1)),
            ("simpler", step_density_drum_mini(kit, -1)),
            (
                "drop-kick",
                filter_drum_mini(kit, |f| f != DrumFamily::Kick).unwrap(),
            ),
            (
                "mute-hats",
                filter_drum_mini(kit, |f| f != DrumFamily::Hat).unwrap(),
            ),
        ] {
            let events = mini_notation::parse(&transformed)
                .unwrap_or_else(|e| panic!("{name}: invalid mini '{transformed}': {e}"));
            for tok in ["rs", "rd", "cr", "lt"] {
                assert!(
                    events.iter().any(|e| e.value == tok),
                    "{name}: lost '{tok}' in '{transformed}'"
                );
            }
            assert!(
                events
                    .iter()
                    .filter(|e| e.value == "rs")
                    .all(|e| mini_notation::resolve_token(&e.value) == Some(37)),
                "{name}: rs pitch changed in '{transformed}'"
            );
        }
    }
}
