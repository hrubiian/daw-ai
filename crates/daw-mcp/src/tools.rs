//! Sync tool core: every method = load → pure daw-core op → validate →
//! atomic save, returning a text reply ending in the fresh project summary.
//! The rmcp wrappers in `main.rs` are one-liners over this, so everything
//! here is testable without MCP plumbing.

use crate::store::{summary, ProjectStore};
use daw_core::project::{format::resolve_asset_path, Note, Pattern, Project, TrackType};
use std::path::Path;
use std::sync::OnceLock;

pub struct DawTools {
    pub store: ProjectStore,
    pub sf2_path: std::path::PathBuf,
    /// Versions of each designed sound this server session (sound_design).
    pub history: crate::sound_design::SoundHistory,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct NoteArg {
    /// MIDI pitch (60 = C4).
    pub pitch: u8,
    /// Start tick within the pattern (480 ticks per 4/4 bar, 120 per beat).
    pub tick: u32,
    /// Length in ticks.
    pub duration: u32,
    /// Velocity 1-127.
    pub vel: u8,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct StepRowArg {
    /// MIDI pitch this row triggers (GM drums: 36 kick, 38 snare, 42 hat…).
    pub pitch: u8,
    /// One char per step: 'x'/'X' = hit, '.' = rest, '1'-'9' = velocity*14.
    pub steps: String,
}

/// Readable GM drum-row names for set_steps (falls back to "p<pitch>").
fn gm_drum_name(pitch: u8) -> String {
    match pitch {
        35 | 36 => "Kick".into(),
        37 => "Rim".into(),
        38 | 40 => "Snare".into(),
        39 => "Clap".into(),
        42 => "CHat".into(),
        44 => "PHat".into(),
        46 => "OHat".into(),
        49 | 57 => "Crash".into(),
        51 | 59 => "Ride".into(),
        other => format!("p{other}"),
    }
}

/// Most steps `set_steps` accepts per row (keeps `steps` far inside `u16`).
const MAX_STEPS: usize = 1024;

fn track_ids(p: &Project) -> String {
    p.tracks.iter().map(|t| t.id.clone()).collect::<Vec<_>>().join(", ")
}

fn clap_catalog() -> &'static std::sync::Mutex<std::sync::Arc<Vec<daw_core::audio::clap::ClapPluginDesc>>> {
    static CACHE: OnceLock<std::sync::Mutex<std::sync::Arc<Vec<daw_core::audio::clap::ClapPluginDesc>>>> = OnceLock::new();
    CACHE.get_or_init(||std::sync::Mutex::new(std::sync::Arc::new(daw_core::audio::clap::discover())))
}
fn clap_cache() -> std::sync::Arc<Vec<daw_core::audio::clap::ClapPluginDesc>> {
    clap_catalog().lock().unwrap_or_else(|e|e.into_inner()).clone()
}

/// Default soundfont when `$DAW_SF2` is unset: `assets/GeneralUser.sf2` in
/// the working directory, else in the nearest folder above the project file
/// that has one (projects live inside the repo, e.g. `projects/<name>/`), so
/// the server works no matter where it was started. Falls back to the
/// working-directory path, which the "soundfont missing" error then names.
pub fn default_sf2(project: &std::path::Path, cwd: &std::path::Path) -> std::path::PathBuf {
    const REL: &str = "assets/GeneralUser.sf2";
    let in_cwd = cwd.join(REL);
    if in_cwd.exists() {
        return in_cwd;
    }
    let project = if project.is_absolute() { project.to_path_buf() } else { cwd.join(project) };
    project.ancestors().skip(1).map(|dir| dir.join(REL)).find(|p| p.exists()).unwrap_or(in_cwd)
}

impl DawTools {
    pub fn new(path: std::path::PathBuf) -> Self {
        Self::with_store(ProjectStore::new(path))
    }

    pub fn with_store(store: ProjectStore) -> Self {
        let sf2_path = std::env::var("DAW_SF2").map(std::path::PathBuf::from).unwrap_or_else(|_| {
            let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
            default_sf2(&store.path, &cwd)
        });
        Self { store, sf2_path, history: Default::default() }
    }

    /// `p` with sample, soundfont and plugin paths resolved the way the
    /// renderer needs them: relative to the project file, falling back to
    /// the working directory for older repo-relative assets. Every tool that
    /// renders must go through this, not the raw stored project.
    pub(crate) fn runtime_project(&self, p: &Project) -> Result<Project, String> {
        let base = self.store.path.parent().unwrap_or(std::path::Path::new("."));
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        Ok(daw_core::project::format::resolve_assets(p, base, &cwd))
    }

    pub(crate) fn with_summary(&self, head: String) -> Result<String, String> {
        let p = self.store.load()?;
        let live = if self.store.live_socket.is_some() {
            let state = self.store.inspect_live()?;
            format!("\nSession revision {} · engine {}", state.revision, state.engine_status)
        } else { String::new() };
        Ok(format!("{head}{live}\n\n{}", summary(&p)))
    }

    // ── Orientation ──────────────────────────────────────────────────────────

    pub fn project_summary(&self) -> Result<String, String> {
        Ok(summary(&self.store.load()?))
    }

    pub fn get_project(&self) -> Result<String, String> {
        serde_json::to_string_pretty(&self.store.load()?).map_err(|e| e.to_string())
    }

    pub fn set_project(&self, json: String) -> Result<String, String> {
        let p: Project = serde_json::from_str(&json)
            .map_err(|e| format!("invalid project JSON (nothing saved): {e}"))?;
        self.store.mutate(|current| { *current = p; Ok("project replaced".into()) })?;
        self.with_summary("project replaced".into())
    }

    // ── Tracks + tempo ───────────────────────────────────────────────────────

    pub fn add_track(&self, track_type: String) -> Result<String, String> {
        let ty = match track_type.as_str() {
            "drum" => TrackType::Drum,
            "melodic" => TrackType::Melodic,
            "audio" => TrackType::Audio,
            other => return Err(format!("unknown track_type '{other}' (drum|melodic|audio)")),
        };
        let id = self.store.mutate(|p| Ok(p.add_track(ty)))?;
        self.with_summary(format!("added track {id}"))
    }

    pub fn remove_track(&self, track_id: String) -> Result<String, String> {
        self.store.mutate(|p| {
            if p.remove_track(&track_id) {
                Ok(format!("removed {track_id}"))
            } else {
                Err(format!("no track '{track_id}' — tracks: {}", track_ids(p)))
            }
        })?;
        self.with_summary(format!("removed {track_id}"))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_track(
        &self,
        track_id: String,
        volume: Option<f32>,
        pan: Option<f32>,
        muted: Option<bool>,
        name: Option<String>,
        preset: Option<u8>,
        soundfont: Option<String>,
        tuning_cents: Option<f32>,
    ) -> Result<String, String> {
        self.store.mutate(|p| {
            {
                let Some(t) = p.tracks.iter_mut().find(|t| t.id == track_id) else {
                    return Err(format!("no track '{track_id}' — tracks: {}", track_ids(p)));
                };
                if let Some(v) = volume {
                    t.volume = v.clamp(0.0, 2.0); // 1.0 = unity, up to +6 dB boost
                }
                if let Some(v) = pan {
                    t.pan = v.clamp(-1.0, 1.0);
                }
                if let Some(v) = muted {
                    t.muted = v;
                }
                if let Some(v) = name {
                    t.name = v;
                }
                if let Some(v) = tuning_cents {
                    if !(-200.0..=200.0).contains(&v) {
                        return Err(format!("tuning_cents {v} is outside -200..=200"));
                    }
                    t.tuning_cents = v;
                }
                if let Some(v) = soundfont {
                    if let daw_core::project::Instrument::Soundfont { soundfont: sf, .. } =
                        &mut t.instrument
                    {
                        *sf = if v.is_empty() { None } else { Some(v) };
                    }
                }
            }
            if let Some(pr) = preset {
                p.set_track_preset(&track_id, pr);
            }
            Ok(format!("updated {track_id}"))
        })?;
        self.with_summary(format!("updated {track_id}"))
    }

    pub fn set_tempo(&self, bpm: f64) -> Result<String, String> {
        self.store.mutate(|p| {
            p.project.bpm = bpm.clamp(daw_core::musical_time::MIN_BPM, daw_core::musical_time::MAX_BPM);
            Ok(format!("bpm {}", p.project.bpm))
        })?;
        self.with_summary(format!("tempo set to {bpm}"))
    }

    pub fn set_time_signature(&self, numerator: u8, denominator: u8) -> Result<String, String> {
        self.store.mutate(|p| {
            p.set_time_signature(numerator, denominator)?;
            Ok(format!("time signature {numerator}/{denominator}"))
        })?;
        self.with_summary(format!("time signature set to {numerator}/{denominator}"))
    }

    pub fn set_tempo_changes(&self, points: serde_json::Value) -> Result<String, String> {
        let parsed: Vec<daw_core::project::TempoPoint> = serde_json::from_value(points)
            .map_err(|e| format!("invalid tempo points: {e}"))?;
        let count = parsed.len();
        self.store.mutate(|p| {
            p.set_tempo_changes(parsed)?;
            Ok(format!("{count} tempo changes set"))
        })?;
        self.with_summary(format!("set {count} tempo changes"))
    }

    pub fn set_swing(&self, amount: f32) -> Result<String, String> {
        self.store.mutate(|p| {
            p.set_swing(amount);
            Ok(format!("swing {:.2}", p.project.swing))
        })?;
        self.with_summary(format!("swing set to {amount}"))
    }

    pub fn set_pattern_swing(&self, pattern_id: String, swing: Option<f32>) -> Result<String, String> {
        self.store.mutate(|p| {
            p.set_pattern_swing(&pattern_id, swing)?;
            Ok(match swing {
                Some(s) => format!("pattern {pattern_id} swing {s:.2}"),
                None => format!("pattern {pattern_id} swing cleared"),
            })
        })?;
        self.with_summary(format!("pattern {pattern_id} swing updated"))
    }

    pub fn set_track_pitch_bend_range(&self, track_id: String, semitones: u8) -> Result<String, String> {
        self.store.mutate(|p| {
            p.set_track_pitch_bend_range(&track_id, semitones)?;
            Ok(format!("track {track_id} bend range +/-{semitones} st"))
        })?;
        self.with_summary(format!("track {track_id} pitch bend range set to {semitones} semitones"))
    }

    pub fn set_track_sfz(&self, track_id: String, path: String) -> Result<String, String> {
        self.store.mutate(|p| {
            p.set_track_sfz(&track_id, path.clone())?;
            Ok(format!("track {track_id} sfz {path}"))
        })?;
        self.with_summary(format!("assigned SFZ {path} to {track_id}"))
    }

    pub fn set_timing(&self, amount: f32) -> Result<String, String> {
        self.store.mutate(|p| { p.set_timing(amount); Ok(format!("timing {:.2}", p.project.timing)) })?;
        self.with_summary(format!("timing set to {amount}"))
    }

    pub fn set_legato(
        &self,
        pattern_id: String,
        on: bool,
        overlap_ticks: Option<u16>,
        max_gap_ticks: Option<u32>,
    ) -> Result<String, String> {
        self.store.mutate(|p| {
            p.set_legato_options(&pattern_id, on, overlap_ticks, max_gap_ticks.map(Some))?;
            Ok(format!("legato {on}"))
        })?;
        self.with_summary(format!("legato {on} on {pattern_id}"))
    }

    pub fn set_pattern_cc(&self, pattern_id: String, events: serde_json::Value) -> Result<String, String> {
        let parsed: Vec<daw_core::project::CcPoint> = serde_json::from_value(events)
            .map_err(|e| format!("invalid cc events: {e}"))?;
        let count = parsed.len();
        self.store.mutate(|p| {
            p.set_pattern_cc(&pattern_id, parsed)?;
            Ok(format!("{count} CC events set"))
        })?;
        self.with_summary(format!("set {count} CC events on {pattern_id}"))
    }

    pub fn set_pattern_pitch_bends(&self, pattern_id: String, events: serde_json::Value) -> Result<String, String> {
        let parsed: Vec<daw_core::project::PitchBendPoint> = serde_json::from_value(events)
            .map_err(|e| format!("invalid pitch bend events: {e}"))?;
        let count = parsed.len();
        self.store.mutate(|p| {
            p.set_pattern_pitch_bends(&pattern_id, parsed)?;
            Ok(format!("{count} pitch bends set"))
        })?;
        self.with_summary(format!("set {count} pitch bends on {pattern_id}"))
    }

    pub fn set_volume_automation(
        &self,
        track_id: String,
        points: serde_json::Value,
    ) -> Result<String, String> {
        let parsed: Vec<daw_core::project::VolumePoint> = serde_json::from_value(points)
            .map_err(|e| format!("invalid volume automation points: {e}"))?;
        let count = parsed.len();
        self.store.mutate(|p| {
            p.set_volume_automation(&track_id, parsed)?;
            Ok(format!("{count} automation points set"))
        })?;
        self.with_summary(format!("set {count} volume automation points on {track_id}"))
    }

    // ── Patterns + notes ─────────────────────────────────────────────────────

    pub fn add_pattern(&self, track_id: String) -> Result<String, String> {
        let pid = self.store.mutate(|p| {
            p.add_pattern(&track_id)
                .ok_or_else(|| format!("no track '{track_id}' — tracks: {}", track_ids(p)))
        })?;
        self.with_summary(format!("added pattern {pid} on {track_id}"))
    }

    pub fn set_steps(&self, pattern_id: String, rows: Vec<StepRowArg>) -> Result<String, String> {
        let nrows = rows.len();
        let max = MAX_STEPS;
        if let Some(r) = rows.iter().find(|r| r.steps.chars().count() > max) {
            return Err(format!("row for pitch {} has more than {max} steps", r.pitch));
        }
        self.store.mutate(|p| {
            let Some(Pattern::Step(sp)) = p.patterns.iter_mut().find(|x| x.id() == pattern_id)
            else {
                return Err(format!("no step pattern '{pattern_id}'"));
            };
            sp.rows = rows
                .iter()
                .map(|r| daw_core::project::StepRow {
                    name: gm_drum_name(r.pitch),
                    pitch: r.pitch,
                    vel: 100,
                    steps: r
                        .steps
                        .chars()
                        .map(|c| match c {
                            'x' | 'X' => 1u8,
                            '1'..='9' => (c as u8 - b'0') * 14,
                            _ => 0,
                        })
                        .collect(),
                })
                .collect();
            let len = rows.iter().map(|r| r.steps.chars().count()).max().unwrap_or(16).max(1);
            // Every row spans the pattern (validation rejects ragged rows).
            for r in &mut sp.rows {
                r.steps.resize(len, 0);
            }
            sp.steps = len as u16;
            Ok(format!("{nrows} rows set on {pattern_id}"))
        })?;
        self.with_summary(format!("steps set on {pattern_id}"))
    }

    pub fn set_notes(&self, pattern_id: String, notes: Vec<NoteArg>) -> Result<String, String> {
        let count = notes.len();
        self.store.mutate(|p| {
            let Some(Pattern::PianoRoll(pr)) = p.patterns.iter_mut().find(|x| x.id() == pattern_id)
            else {
                return Err(format!("no piano-roll pattern '{pattern_id}'"));
            };
            let length = pr.length_ticks();
            if notes.iter().any(|note| note.tick >= length) {
                return Err(format!("note starts outside pattern {pattern_id}"));
            }
            pr.notes = notes
                .iter()
                .map(|n| Note { pitch: n.pitch, tick: n.tick, duration: n.duration, vel: n.vel })
                .collect();
            Ok(format!("{count} notes set on {pattern_id}"))
        })?;
        self.with_summary(format!("notes set on {pattern_id}"))
    }

    pub fn apply_mini_notation(&self, track_id: String, source: String) -> Result<String, String> {
        let n = self.store.mutate(|p| {
            p.apply_mini_notation(&track_id, &source).map(|n| n.to_string())
        })?;
        self.with_summary(format!("mini-notation applied to {track_id}: {n} notes"))
    }

    // ── Arrangement ──────────────────────────────────────────────────────────

    pub fn place_clip(
        &self,
        track_id: String,
        pattern_id: String,
        bar: u32,
        len_bars: Option<u32>,
        offset_ticks: Option<u32>,
        gain: Option<f32>,
    ) -> Result<String, String> {
        if let Some(g) = gain {
            if !g.is_finite() || !(0.0..=2.0).contains(&g) {
                return Err(format!("clip gain {g} outside 0.0..=2.0"));
            }
        }
        self.store.mutate(|p| {
            if !p.place_pattern_id(&track_id, bar, &pattern_id) {
                return Err(format!(
                    "cannot place '{pattern_id}' on '{track_id}' at bar {bar} — tracks: {}",
                    track_ids(p)
                ));
            }
            if let Some(len) = len_bars {
                p.resize_clip(&track_id, bar, len);
            }
            let off = offset_ticks.unwrap_or(0);
            if let Some(off) = offset_ticks {
                p.set_clip_offset(&track_id, bar, off);
            }
            if let Some(g) = gain {
                p.set_clip_gain(&track_id, bar, off, g);
            }
            Ok(format!("placed {pattern_id} on {track_id} @ bar {bar}"))
        })?;
        self.with_summary(format!("placed {pattern_id} at bar {bar}"))
    }

    pub fn set_clip_gain(
        &self,
        track_id: String,
        bar: u32,
        gain: f32,
        offset_ticks: Option<u32>,
    ) -> Result<String, String> {
        if !gain.is_finite() || !(0.0..=2.0).contains(&gain) {
            return Err(format!("clip gain {gain} outside 0.0..=2.0"));
        }
        self.store.mutate(|p| {
            if p.set_clip_gain(&track_id, bar, offset_ticks.unwrap_or(0), gain) {
                Ok("clip gain set".into())
            } else {
                Err(format!("no clip on '{track_id}' at bar {bar}"))
            }
        })?;
        self.with_summary(format!("clip at bar {bar} on {track_id} gain {gain:.2}"))
    }

    /// Nudge an existing clip off the bar line by `offset_ticks` (480/bar; e.g.
    /// 240 = half a bar, 120 = one beat). Whole bars fold into the slot's bar.
    pub fn set_clip_offset(&self, track_id: String, bar: u32, offset_ticks: u32) -> Result<String, String> {
        self.store.mutate(|p| {
            if p.set_clip_offset(&track_id, bar, offset_ticks) {
                Ok("offset set".into())
            } else {
                Err(format!("no clip on '{track_id}' at bar {bar}"))
            }
        })?;
        self.with_summary(format!("clip at bar {bar} on {track_id} offset {offset_ticks}t"))
    }

    pub fn remove_clip(&self, track_id: String, bar: u32) -> Result<String, String> {
        self.store.mutate(|p| {
            if p.remove_clip(&track_id, bar) {
                Ok("removed".into())
            } else {
                Err(format!("no clip on '{track_id}' at bar {bar}"))
            }
        })?;
        self.with_summary(format!("removed clip at bar {bar} on {track_id}"))
    }

    pub fn resize_clip(&self, track_id: String, bar: u32, len_bars: u32) -> Result<String, String> {
        self.store.mutate(|p| {
            if p.resize_clip(&track_id, bar, len_bars) {
                Ok("resized".into())
            } else {
                Err(format!("no clip on '{track_id}' at bar {bar}"))
            }
        })?;
        self.with_summary(format!("clip at bar {bar} resized to {len_bars} bars"))
    }

    // ── Effects / sends / returns / region ───────────────────────────────────

    pub fn set_sampler_variants(&self, track_id: String, pitch: u8, variants: serde_json::Value) -> Result<String, String> {
        let variants: Vec<daw_core::project::SampleVariant> = serde_json::from_value(variants).map_err(|e| e.to_string())?;
        self.store.mutate(|p| {
            p.set_sampler_variants(&track_id, pitch, variants)?;
            Ok("sampler takes updated".into())
        })?;
        self.with_summary(format!("velocity layers / alternate takes updated on {track_id} p{pitch}"))
    }

    /// Create or replace a sampler pad. A track that has no sampler yet
    /// becomes one (its SoundFont instrument is replaced).
    pub fn set_sampler_pad(&self, track_id: String, pitch: u8, path: String, gain: Option<f32>, gate: Option<bool>) -> Result<String, String> {
        if pitch > 127 { return Err(format!("pitch {pitch} is outside 0..=127")); }
        if path.trim().is_empty() { return Err("path is empty — give a .wav path (relative to the project file or absolute)".into()); }
        if let Some(g) = gain {
            if !(0.0..=2.0).contains(&g) { return Err(format!("gain {g} is outside 0..=2 (use the track volume for more)")); }
        }
        self.store.mutate(|p| {
            use daw_core::project::{Instrument, TrackType};
            let ids = track_ids(p);
            let Some(t) = p.tracks.iter_mut().find(|t| t.id == track_id) else {
                return Err(format!("no track '{track_id}' — tracks: {ids}"));
            };
            if t.track_type == TrackType::Audio {
                return Err(format!("'{track_id}' is an audio track — add a drum or melodic track for a sampler"));
            }
            if !matches!(t.instrument, Instrument::Sampler { .. }) {
                t.instrument = Instrument::Sampler { pads: Vec::new() };
            }
            let Instrument::Sampler { pads } = &mut t.instrument else { unreachable!() };
            match pads.iter_mut().find(|pad| pad.pitch == pitch) {
                // Replacing the sample keeps the pad's takes only if asked via set_sampler_variants.
                Some(pad) => {
                    if pad.path != path { pad.path = path.clone(); pad.variants.clear(); }
                    if let Some(g) = gain { pad.gain = g; }
                    if let Some(g) = gate { pad.gate = g; }
                }
                None => pads.push(daw_core::project::SamplePad {
                    pitch, path: path.clone(), gain: gain.unwrap_or(1.0), variants: Vec::new(), gate: gate.unwrap_or(false),
                }),
            }
            Ok("pad set".into())
        })?;
        self.with_summary(format!("pad p{pitch} on {track_id} ← {path}"))
    }

    /// Replace a track's LFO modulators.
    pub fn set_modulators(&self, track_id: String, modulators: serde_json::Value) -> Result<String, String> {
        let modulators: Vec<daw_core::project::Modulator> = serde_json::from_value(modulators).map_err(|e| format!(
            "{e} — expected [{{\"dest\":\"cutoff|resonance|volume|pan\",\"shape\":\"sine|triangle|saw|square\",\"rate_hz\":0.25,\"depth\":0.3,\"phase\":0}}]"))?;
        if modulators.len() > 8 { return Err("at most 8 modulators per track".into()); }
        let n = modulators.len();
        let mut notes = Vec::new();
        self.store.mutate(|p| {
            let ids = track_ids(p);
            let Some(t) = p.tracks.iter_mut().find(|t| t.id == track_id) else {
                return Err(format!("no track '{track_id}' — tracks: {ids}"));
            };
            let synth = matches!(t.instrument, daw_core::project::Instrument::Soundfont { .. })
                && t.track_type != daw_core::project::TrackType::Audio;
            for m in &modulators {
                use daw_core::project::ModDest::*;
                match (m.dest, synth) {
                    (Resonance, _) => notes.push("resonance has no audible target on this engine (the insert filter is one-pole)"),
                    (Cutoff, _) if t.effects.cutoff + m.depth <= 0.0 => notes.push("cutoff LFO sits at 0: the track will be silent; raise effects.cutoff"),
                    (Volume, false) if t.volume > 1.0 => notes.push("volume LFO replaces the fader and tops out at 1.0 on this track"),
                    _ => {}
                }
            }
            t.modulators = modulators.clone();
            Ok("modulators set".into())
        })?;
        notes.dedup();
        let note = if notes.is_empty() { String::new() } else { format!(" — note: {}", notes.join("; ")) };
        self.with_summary(format!("{n} modulator(s) on {track_id}{note}"))
    }

    pub fn set_effects(&self, track_id: String, params: serde_json::Value) -> Result<String, String> {
        self.store.mutate(|p| {
            let Some(t) = p.tracks.iter_mut().find(|t| t.id == track_id) else {
                return Err(format!("no track '{track_id}' — tracks: {}", track_ids(p)));
            };
            let mut fx_json = serde_json::to_value(&t.effects).map_err(|e| e.to_string())?;
            let obj = params.as_object().ok_or("params must be an object")?;
            let valid = fx_json.as_object().cloned().unwrap_or_default();
            for (k, v) in obj {
                if !valid.contains_key(k) {
                    return Err(format!(
                        "unknown effect field '{k}' — valid: {}",
                        valid.keys().cloned().collect::<Vec<_>>().join(", ")
                    ));
                }
                fx_json[k.as_str()] = v.clone();
            }
            t.effects = serde_json::from_value(fx_json).map_err(|e| e.to_string())?;
            Ok(format!("effects updated on {track_id}"))
        })?;
        self.with_summary(format!("effects updated on {track_id}"))
    }

    pub fn set_returns(&self, params: serde_json::Value) -> Result<String, String> {
        self.store.mutate(|p| {
            let mut json = serde_json::to_value(&p.returns).map_err(|e| e.to_string())?;
            let obj = params.as_object().ok_or("params must be an object: {\"reverb\": {..}, \"delay\": {..}}")?;
            for (k, v) in obj {
                let Some(slot) = json.get_mut(k.as_str()) else {
                    return Err(format!("unknown return '{k}' — valid: reverb, delay"));
                };
                let fields = v.as_object().ok_or("return params must be objects")?;
                let valid = slot.as_object().cloned().unwrap_or_default();
                for (fk, fv) in fields {
                    if !valid.contains_key(fk) {
                        return Err(format!(
                            "unknown field '{fk}' on {k} — valid: {}",
                            valid.keys().cloned().collect::<Vec<_>>().join(", ")
                        ));
                    }
                    slot[fk.as_str()] = fv.clone();
                }
            }
            p.returns = serde_json::from_value(json).map_err(|e| e.to_string())?;
            Ok("returns updated".into())
        })?;
        self.with_summary("returns updated".into())
    }

    pub fn apply_spatial_preset(&self, name: String) -> Result<String, String> {
        let preset: daw_core::project::SpatialPreset = serde_json::from_value(serde_json::Value::String(name))
            .map_err(|e| format!("unknown spatial preset: {e}"))?;
        self.store.mutate(|p| { p.apply_spatial_preset(preset); Ok("space preset applied".into()) })?;
        self.with_summary(format!("{} applied; shared bus gain/mute preserved",preset.label()))
    }

    pub fn set_loop_region(
        &self,
        start_bar: u32,
        end_bar: u32,
        enabled: Option<bool>,
        punch_in: Option<bool>,
        punch_out: Option<bool>,
    ) -> Result<String, String> {
        self.store.mutate(|p| {
            p.set_loop_region(start_bar, end_bar);
            if let Some(v) = enabled {
                p.loop_region.enabled = v;
            }
            if let Some(v) = punch_in {
                p.loop_region.punch_in = v;
            }
            if let Some(v) = punch_out {
                p.loop_region.punch_out = v;
            }
            Ok("region set".into())
        })?;
        self.with_summary(format!("loop region bars {start_bar}..{end_bar}"))
    }

    // ── Audio clips ──────────────────────────────────────────────────────────

    pub fn reamp_nam(
        &self,
        input: String,
        output: String,
        capture: Option<String>,
        cabinet_ir: Option<String>,
    ) -> Result<String, String> {

        let (project, base) = if self.store.live_socket.is_some() {
            let session = self.store.inspect_live()?;
            (session.project, session.project_directory.unwrap_or_default())
        } else {
            let base = self.store.path.parent().unwrap_or_else(|| Path::new("."));
            (self.store.load()?, base.to_path_buf())
        };
        let capture = capture.or(project.nam_capture)
            .ok_or("load a NAM capture in the project or supply capture_path")?;
        let resolve = |path: &str| resolve_asset_path(path, &base, Path::new("."));
        let ir = cabinet_ir.map(|path| {
            if path.starts_with("builtin:") { path }
            else { resolve(&path).to_string_lossy().into_owned() }
        });
        let output = base.join(output);
        let frames = daw_io::nam::reamp_wav(&resolve(&input), &output, &resolve(&capture), ir.as_deref())
            .map_err(|e| format!("{e:#}"))?;
        Ok(format!("Reamped {frames} frames to {}", output.display()))
    }

    pub fn add_audio_clip(&self, track_id: String, path: String, start_sec: f64) -> Result<String, String> {
        let base = self.store.path.parent().unwrap_or_else(|| Path::new("."));
        let resolved = resolve_asset_path(&path, base, Path::new("."));
        let src_len = daw_core::audio::sample_duration_sec(&resolved)
            .map_err(|e| format!("cannot read {path}: {e}"))?;
        let idx = self.store.mutate(|p| {
            if !p.tracks.iter().any(|t| t.id == track_id) {
                return Err(format!("no track '{track_id}' — tracks: {}", track_ids(p)));
            }
            Ok(p.add_audio_clip(&track_id, &path, start_sec, src_len).to_string())
        })?;
        self.with_summary(format!("audio clip [{idx}] added on {track_id}"))
    }

    pub fn audio_clip(
        &self,
        index: usize,
        move_to_sec: Option<f64>,
        gain: Option<f32>,
        len_sec: Option<f64>,
        remove: Option<bool>,
    ) -> Result<String, String> {
        self.store.mutate(|p| {
            if index >= p.audio_clips.len() {
                return Err(format!("no audio clip [{index}] — {} clips", p.audio_clips.len()));
            }
            if remove.unwrap_or(false) {
                p.remove_audio_clip(index);
                return Ok(format!("clip [{index}] removed"));
            }
            if let Some(s) = move_to_sec {
                p.move_audio_clip(index, s);
            }
            if let Some(g) = gain {
                p.set_audio_clip_gain(index, g);
            }
            if let Some(l) = len_sec {
                p.crop_audio_clip_end(index, l);
            }
            Ok(format!("clip [{index}] updated"))
        })?;
        self.with_summary(format!("audio clip [{index}] updated"))
    }

    // ── CLAP ─────────────────────────────────────────────────────────────────

    pub fn list_clap_plugins(&self) -> Result<String, String> {
        let plugs = clap_cache();
        if plugs.is_empty() {
            return Ok("no CLAP plugins found ($CLAP_PATH, ~/.clap, /usr/lib/clap)".into());
        }
        Ok(plugs
            .iter()
            .map(|d| {
                format!(
                    "{} — {} [{}{}] {}",
                    d.id,
                    d.name,
                    if d.is_instrument { "I" } else { "" },
                    if d.is_effect { "FX" } else { "" },
                    d.path
                )
            })
            .collect::<Vec<_>>()
            .join("\n"))
    }

    pub fn rescan_clap_plugins(&self) -> Result<String, String> {
        let found=std::sync::Arc::new(daw_core::audio::clap::discover());
        *clap_catalog().lock().unwrap_or_else(|e|e.into_inner())=found;
        self.list_clap_plugins()
    }

    /// Read plugin-declared parameter bounds/defaults from a separate instance.
    /// Saved overrides are identified explicitly; this does not claim to read
    /// an active plugin's meter, automation or unsaved internal state.
    pub fn get_clap_params(&self, uid: String) -> Result<String, String> {
        let (project,base)=if self.store.live_socket.is_some() {
            let state=self.store.inspect_live()?;
            (state.project,state.project_directory.unwrap_or_default())
        } else {(self.store.load()?,self.store.path.parent().unwrap_or(std::path::Path::new(".")).to_path_buf())};
        let resolved=daw_core::project::format::resolve_assets(&project,&base,std::path::Path::new("."));
        let spec=daw_core::audio::clap::slot_specs(&resolved).into_iter().find(|s|s.uid==uid)
            .ok_or_else(||format!("no CLAP slot '{uid}'"))?;
        let mut instance=daw_core::audio::clap::ClapInstance::from_spec(&spec,44100)?;
        let params: Vec<_>=instance.handle.param_infos.iter().map(|p|serde_json::json!({
            "id":p.id,"name":p.name,"min":p.min,"max":p.max,"default":p.default,"stepped":p.stepped,"readonly":p.readonly,
            "saved_override":spec.params.iter().find(|(id,_)|*id==p.id).map(|(_,value)|*value)
        })).collect();
        let name=instance.handle.name.clone();
        if let Some(processor)=instance.processor.take() {instance.handle.deactivate(processor);}
        Ok(serde_json::json!({"uid":uid,"name":name,"source":"plugin metadata and saved overrides; not live readback","params":params}).to_string())
    }

    pub(crate) fn resolve_clap(&self, plugin_id: &str) -> Result<(String, String), String> {
        clap_cache()
            .iter()
            .find(|d| d.id == plugin_id)
            .map(|d| (d.path.clone(), d.id.clone()))
            .ok_or_else(|| {
                format!(
                    "no CLAP plugin '{plugin_id}' — available: {}",
                    clap_cache().iter().map(|d| d.id.clone()).collect::<Vec<_>>().join(", ")
                )
            })
    }

    pub fn add_clap_fx(&self, track_id: String, plugin_id: String) -> Result<String, String> {
        let (path, id) = self.resolve_clap(&plugin_id)?;
        let uid = self.store.mutate(|p| {
            p.add_clap_fx(&track_id, &path, &id)
                .ok_or_else(|| format!("no track '{track_id}' — tracks: {}", track_ids(p)))
        })?;
        self.with_summary(format!("clap fx {plugin_id} added as {uid} on {track_id}"))
    }

    pub fn set_clap_instrument(&self, track_id: String, plugin_id: String) -> Result<String, String> {
        let (path, id) = self.resolve_clap(&plugin_id)?;
        let uid = self.store.mutate(|p| {
            p.set_track_clap_instrument(&track_id, &path, &id)
                .ok_or_else(|| format!("no track '{track_id}' — tracks: {}", track_ids(p)))
        })?;
        self.with_summary(format!("{track_id} instrument = {plugin_id} ({uid})"))
    }

    pub fn remove_clap_fx(&self, track_id: String, uid: String) -> Result<String, String> {
        self.store.mutate(|p| {
            if p.remove_clap_fx(&track_id, &uid) {
                Ok("removed".into())
            } else {
                Err(format!("no clap slot '{uid}' on '{track_id}'"))
            }
        })?;
        self.with_summary(format!("clap slot {uid} removed"))
    }

    pub fn set_clap_param(&self, uid: String, param_id: u32, value: f64) -> Result<String, String> {
        self.store.mutate(|p| {
            if p.set_clap_param(&uid, param_id, value) {
                Ok("set".into())
            } else {
                Err(format!("no clap slot with uid '{uid}'"))
            }
        })?;
        self.with_summary(format!("clap {uid} param {param_id} = {value}"))
    }

    /// Solo-render every track, measure active-bar RMS, and set volumes so
    /// all tracks hit the median loudness. Returns the per-track report.
    pub fn auto_balance(&self) -> Result<String, String> {
        let p = self.store.load()?;
        if !self.sf2_path.exists() {
            return Err(format!(
                "soundfont missing at {} — download GeneralUser.sf2 (see README)",
                self.sf2_path.display()
            ));
        }
        let plan = daw_core::audio::balance::auto_balance(&self.runtime_project(&p)?, &self.sf2_path)
            .map_err(|e| e.to_string())?;
        let mut report = String::from("balanced:\n");
        for r in &plan {
            report.push_str(&format!(
                "  {} \"{}\" {}: vol {:.2} -> {:.2}\n",
                r.track_id,
                r.name,
                if r.rms_db.is_finite() {
                    format!("{:.1} dB", r.rms_db)
                } else {
                    "silent".into()
                },
                r.old_volume,
                r.new_volume
            ));
        }
        let analyzed_hash = daw_core::project::format::project_revision(&p).map_err(|e| e.to_string())?;
        self.store.mutate(|p| {
            if daw_core::project::format::project_revision(p).map_err(|e| e.to_string())? != analyzed_hash {
                return Err("project changed during analysis; rerun auto_balance".into());
            }
            for r in &plan {
                p.set_track_volume(&r.track_id, r.new_volume);
            }
            Ok(String::new())
        })?;
        self.with_summary(report)
    }

    /// Symbolic groove report: how notes sit against the 16th grid plus the
    /// project's swing/humanize/timing. No render needed.
    pub fn analyze_groove(&self) -> Result<String, String> {
        Ok(crate::groove::groove_report(&self.store.load()?))
    }

    /// Baseline snapshot path: `<project>.snapshot.json` beside the project.
    fn snapshot_path(&self) -> std::path::PathBuf {
        let mut p = self.store.path.clone();
        p.set_extension("snapshot.json");
        p
    }

    /// Render the project and save an analyzed fingerprint as the CI baseline.
    pub fn snapshot(&self) -> Result<String, String> {
        let p = self.runtime_project(&self.store.load()?)?;
        if !self.sf2_path.exists() {
            return Err(format!("soundfont missing at {} — download GeneralUser.sf2 (see README)", self.sf2_path.display()));
        }
        let fp = crate::snapshot::render_fingerprint(&p, &self.sf2_path).map_err(|e| e.to_string())?;
        let path = self.snapshot_path();
        let json = serde_json::to_string_pretty(&fp).map_err(|e| e.to_string())?;
        std::fs::write(&path, json).map_err(|e| e.to_string())?;
        Ok(format!(
            "snapshot saved to {}: peak {:.1} dBFS, rms {:.1} dBFS, {} tracks, {} notes, {} clipped",
            path.display(), fp.peak_db, fp.rms_db, fp.tracks, fp.notes, fp.clipped_samples
        ))
    }

    /// Re-render and report regressions vs the saved snapshot baseline.
    pub fn check(&self) -> Result<String, String> {
        let p = self.runtime_project(&self.store.load()?)?;
        if !self.sf2_path.exists() {
            return Err(format!("soundfont missing at {} — download GeneralUser.sf2 (see README)", self.sf2_path.display()));
        }
        let path = self.snapshot_path();
        let baseline: crate::snapshot::Fingerprint = std::fs::read_to_string(&path)
            .map_err(|_| format!("no snapshot at {} — run `snapshot` first", path.display()))
            .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))?;
        let current = crate::snapshot::render_fingerprint(&p, &self.sf2_path).map_err(|e| e.to_string())?;
        let regs = crate::snapshot::regressions(&baseline, &current);
        if regs.is_empty() {
            return Ok(format!("PASS: no regressions vs {}", path.display()));
        }
        let mut s = format!("{} regression(s) vs {}:\n", regs.len(), path.display());
        for r in &regs {
            s.push_str(&format!("  [{:?}] {}\n", r.level, r.msg));
        }
        Ok(s)
    }

    /// Describe the musical changes from another `.daw.json` (the "before") to
    /// the current project.
    pub fn diff_project(&self, other_path: String) -> Result<String, String> {
        let current = self.store.load()?;
        let other = daw_core::project::format::load(&other_path)
            .map_err(|e| format!("load {other_path}: {e}"))?;
        let changes = crate::diff::diff_projects(&other, &current);
        let body = changes.iter().map(|c| format!("  {c}")).collect::<Vec<_>>().join("\n");
        Ok(format!("changes from {other_path} to current project:\n{body}"))
    }

    /// Report the song's density (tracks active per bar) and dynamic arc, and
    /// flag flat/static textures or missing intro builds.
    pub fn analyze_arrangement(&self) -> Result<String, String> {
        let p = self.runtime_project(&self.store.load()?)?;
        if !self.sf2_path.exists() {
            return Err(format!(
                "soundfont missing at {} — download GeneralUser.sf2 (see README)",
                self.sf2_path.display()
            ));
        }
        crate::arrangement::arrangement_report(&p, &self.sf2_path).map_err(|e| e.to_string())
    }

    /// Solo-render each track, profile its active-bar spectrum, and report
    /// masking collisions plus optional per-bar foreground Lead-to-Accompaniment Ratio.
    pub fn analyze_mix(
        &self,
        lead_track_id: Option<String>,
        start_bar: Option<u32>,
        end_bar: Option<u32>,
    ) -> Result<String, String> {
        let p = self.runtime_project(&self.store.load()?)?;
        if !self.sf2_path.exists() {
            return Err(format!(
                "soundfont missing at {} — download GeneralUser.sf2 (see README)",
                self.sf2_path.display()
            ));
        }
        crate::mix_analysis::mix_report_with_lead(
            &p,
            &self.sf2_path,
            lead_track_id.as_deref(),
            start_bar,
            end_bar,
        )
        .map_err(|e| e.to_string())
    }

    /// Analyze a melodic track's symbolic contour, rhythmic diversity, motif
    /// recurrence, breathing rests, and accompaniment range collisions.
    pub fn analyze_melody(
        &self,
        track_id: String,
        start_bar: Option<u32>,
        end_bar: Option<u32>,
    ) -> Result<String, String> {
        let p = self.store.load()?;
        crate::melody::melody_report(&p, &track_id, start_bar, end_bar)
    }

    // ── Listening ────────────────────────────────────────────────────────────

    /// Render `[start_bar, end_bar)` (whole song by default; `tracks` solos a
    /// subset on an in-memory copy). Returns (wav_path, bpm).
    fn render_range(
        &self,
        start_bar: Option<u32>,
        end_bar: Option<u32>,
        tracks: Option<Vec<String>>,
    ) -> Result<(std::path::PathBuf, Project, std::sync::Arc<(Vec<f32>, u32)>), String> {
        let mut p = self.store.load()?;
        if let Some(keep) = &tracks {
            for id in keep {
                if !p.tracks.iter().any(|t| &t.id == id) {
                    return Err(format!("no track '{id}' — tracks: {}", track_ids(&p)));
                }
            }
            for t in &mut p.tracks {
                if !keep.contains(&t.id) {
                    t.muted = true;
                }
            }
        }
        if !self.sf2_path.exists() {
            return Err(format!(
                "soundfont missing at {} — download GeneralUser.sf2 (see README)",
                self.sf2_path.display()
            ));
        }
        let dir = self
            .store
            .path
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .join("renders");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let stem = self
            .store
            .path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let s = start_bar.unwrap_or(0);
        let e_label = end_bar.map(|e| e.to_string()).unwrap_or_else(|| "end".into());
        let out = dir.join(format!("{stem}-{s}-{e_label}-{}.wav", daw_io::session::operation_id()));
        let p = self.runtime_project(&p)?;
        let range = if start_bar.is_some() || end_bar.is_some() { Some((s, end_bar.unwrap_or_else(|| p.song_bars()))) } else { None };
        let rendered = crate::render_cache::render_cached(&p, &self.sf2_path, range).map_err(|e| e.to_string())?;
        let (samples, sr) = (&rendered.0, rendered.1);
        let spec = hound::WavSpec { channels: 2, sample_rate: sr, bits_per_sample: 32, sample_format: hound::SampleFormat::Float };
        let mut writer = hound::WavWriter::create(&out, spec).map_err(|e| e.to_string())?;
        for &sample in samples { writer.write_sample(sample).map_err(|e| e.to_string())?; }
        writer.finalize().map_err(|e| e.to_string())?;
        Ok((out, p, rendered))
    }

    pub fn render(
        &self,
        start_bar: Option<u32>,
        end_bar: Option<u32>,
        tracks: Option<Vec<String>>,
    ) -> Result<String, String> {
        let (path, _p, _rendered) = self.render_range(start_bar, end_bar, tracks)?;
        let dur = daw_core::audio::wav_duration_sec(&path).unwrap_or(0.0);
        Ok(format!("rendered {} ({dur:.2}s) — play it to audition", path.display()))
    }

    pub fn listen(
        &self,
        start_bar: Option<u32>,
        end_bar: Option<u32>,
        tracks: Option<Vec<String>>,
    ) -> Result<String, String> {
        let (path, p, rendered) = self.render_range(start_bar, end_bar, tracks)?;
        let (samples, sr) = (&rendered.0, rendered.1);
        let l: Vec<f32> = samples.iter().step_by(2).copied().collect();
        let r: Vec<f32> = samples.iter().skip(1).step_by(2).copied().collect();
        let rep = crate::analysis::analyze_with_timing(
            &l,
            &r,
            sr,
            p.project.bpm,
            p.project.time_signature,
            &p.tempo_changes,
        );
        Ok(format!("render: {}\n{}", path.display(), rep.to_text()))
    }

    pub fn analyze_wav(&self, path: String) -> Result<String, String> {
        let p = self.store.load().ok();
        let bpm = p.as_ref().map(|p| p.project.bpm).unwrap_or(120.0);
        let ts = p.as_ref().map(|p| p.project.time_signature).unwrap_or([4, 4]);
        let tc = p.as_ref().map(|p| p.tempo_changes.as_slice()).unwrap_or(&[]);
        let rep = crate::analysis::analyze_wav_file_with_timing(std::path::Path::new(&path), bpm, ts, tc)?;
        Ok(rep.to_text())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools(name: &str) -> (DawTools, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("daw_mcp_tools_{}_{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("song.daw.json");
        let _ = std::fs::remove_file(&path);
        (DawTools::new(path.clone()), path)
    }

    #[test]
    fn agents_can_build_a_sampler_kit_and_add_movement() {
        let (t, _path) = tools("sampler-pad");
        // A SoundFont drum track becomes a sampler on its first pad.
        let out = t.set_sampler_pad("t1".into(), 36, "kick.wav".into(), None, None).unwrap();
        assert!(out.contains("sampler(pads 36)"), "{out}");
        let out = t.set_sampler_pad("t1".into(), 48, "808.wav".into(), Some(0.8), Some(true)).unwrap();
        assert!(out.contains("sampler(pads 36,48g)"), "summary marks gated pads: {out}");
        // Re-setting a pad changes only what was passed.
        t.set_sampler_pad("t1".into(), 48, "808.wav".into(), None, Some(false)).unwrap();
        let p = t.store.load().unwrap();
        let daw_core::project::Instrument::Sampler { pads } = &p.tracks[0].instrument else { panic!("sampler") };
        assert_eq!((pads.len(), pads[1].gain, pads[1].gate), (2, 0.8, false));
        assert!(t.set_sampler_pad("t1".into(), 36, "".into(), None, None).is_err());
        assert!(t.set_sampler_pad("t1".into(), 36, "kick.wav".into(), Some(3.0), None).is_err());
        assert!(t.set_sampler_pad("nope".into(), 36, "kick.wav".into(), None, None).unwrap_err().contains("tracks: t1"));

        let out = t.set_modulators("t1".into(), serde_json::json!([
            {"dest":"cutoff","shape":"sine","rate_hz":0.25,"depth":0.3},
            {"dest":"pan","shape":"triangle","rate_hz":2.0,"depth":0.5,"phase":0.25}])).unwrap();
        assert!(out.contains("2 modulator(s)") && out.contains("lfo[cutoff,pan]"), "{out}");
        let err = t.set_modulators("t1".into(), serde_json::json!([{"dest":"wobble"}])).unwrap_err();
        assert!(err.contains("expected"), "the error shows the accepted shape: {err}");
        assert!(t.set_modulators("t1".into(), serde_json::json!([{"dest":"pan","shape":"sine","rate_hz":500.0,"depth":0.5}])).is_err(),
            "out-of-range values are rejected by project validation");
        t.set_modulators("t1".into(), serde_json::json!([])).unwrap();
        assert!(t.store.load().unwrap().tracks[0].modulators.is_empty());

        t.set_track("t1".into(), None, None, None, None, None, None, Some(-35.0)).unwrap();
        assert_eq!(t.store.load().unwrap().tracks[0].tuning_cents, -35.0);
        assert!(t.set_track("t1".into(), None, None, None, None, None, None, Some(900.0)).is_err());
    }

    #[test]
    fn sampler_variants_are_validated_and_preserved_by_mcp_mutations() {
        let (t,path)=tools("sampler-variants");
        t.store.mutate(|p| {
            p.tracks[0].instrument=serde_json::from_value(serde_json::json!({"type":"sampler","pads":[{"pitch":36,"path":"base.wav"}]})).unwrap();
            Ok("sampler".into())
        }).unwrap();
        t.set_sampler_variants("t1".into(),36,serde_json::json!([
            {"path":"soft.wav","min_velocity":1,"max_velocity":63},
            {"path":"soft-2.wav","min_velocity":1,"max_velocity":63}
        ])).unwrap();
        let before=std::fs::read(&path).unwrap();
        assert!(t.set_sampler_variants("t1".into(),36,serde_json::json!([
            {"path":"one.wav","min_velocity":1,"max_velocity":80},
            {"path":"two.wav","min_velocity":60,"max_velocity":127}
        ])).is_err());
        assert_eq!(before,std::fs::read(&path).unwrap());
        t.set_sampler_variants("t1".into(),36,serde_json::json!([])).unwrap();
        let p=t.store.load().unwrap();
        let daw_core::project::Instrument::Sampler { pads }=&p.tracks[0].instrument else { panic!("sampler") };
        assert!(pads[0].variants.is_empty());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn track_and_tempo_ops() {
        let (t, path) = tools("track");
        let out = t.add_track("melodic".into()).unwrap();
        assert!(out.contains("t3"), "{out}");
        t.set_track("t3".into(), Some(0.5), Some(-0.2), Some(true), Some("Lead".into()), Some(81), None, None)
            .unwrap();
        t.set_tempo(140.0).unwrap();
        let p = daw_core::project::format::load(&path).unwrap();
        assert_eq!(p.project.bpm, 140.0);
        let tr = p.tracks.iter().find(|x| x.id == "t3").unwrap();
        assert_eq!((tr.volume, tr.muted, tr.name.as_str()), (0.5, true, "Lead"));
        let err = t.set_track("nope".into(), Some(1.0), None, None, None, None, None, None).unwrap_err();
        assert!(err.contains("t1"), "error lists valid ids: {err}");
    }

    #[test]
    fn notes_steps_and_mini_notation() {
        let (t, path) = tools("notes");
        t.set_steps("p1".into(), vec![StepRowArg { pitch: 36, steps: "x...x...x...x...".into() }])
            .unwrap();
        t.set_notes("p2".into(), vec![NoteArg { pitch: 48, tick: 0, duration: 240, vel: 100 }])
            .unwrap();
        t.apply_mini_notation("t2".into(), "c3 e3 g3 c4".into()).unwrap();
        let p = daw_core::project::format::load(&path).unwrap();
        match p.patterns.iter().find(|x| x.id() == "p1").unwrap() {
            daw_core::project::Pattern::Step(sp) => {
                assert_eq!(sp.rows[0].pitch, 36);
                assert_eq!(sp.rows[0].steps.iter().filter(|&&v| v > 0).count(), 4);
            }
            _ => panic!("p1 is a step pattern"),
        }
    }

    #[test]
    fn arrange_region_effects_and_raw_json() {
        let (t, path) = tools("arrange");
        t.place_clip("t1".into(), "p1".into(), 4, Some(2), Some(240), None).unwrap();
        t.set_loop_region(0, 4, Some(true), None, None).unwrap();
        t.set_effects("t1".into(), serde_json::json!({"reverb": 0.4, "drive": 0.2})).unwrap();
        let p = daw_core::project::format::load(&path).unwrap();
        assert!(p
            .arrangement
            .iter()
            .any(|a| a.track == "t1" && a.bar == 4 && a.len_bars == Some(2) && a.offset_ticks == 240));
        assert!(p.loop_region.enabled);
        let fx = &p.tracks[0].effects;
        assert_eq!((fx.reverb, fx.drive), (0.4, 0.2));
        let err = t.set_effects("t1".into(), serde_json::json!({"bogus": 1.0})).unwrap_err();
        assert!(err.contains("bogus"));
        // Raw escape hatch.
        let mut full: serde_json::Value = serde_json::from_str(&t.get_project().unwrap()).unwrap();
        full["project"]["name"] = "Renamed".into();
        t.set_project(full.to_string()).unwrap();
        assert_eq!(daw_core::project::format::load(&path).unwrap().project.name, "Renamed");
        assert!(t.set_project("{не json".into()).is_err());
    }

    #[test]
    fn default_soundfont_is_found_above_the_project() {
        // Repo layout: <root>/assets/GeneralUser.sf2 and <root>/projects/x/song.daw.json,
        // with the server started from some unrelated folder.
        let root = std::env::temp_dir().join(format!("daw_mcp_sf2_{}", std::process::id()));
        std::fs::create_dir_all(root.join("assets")).unwrap();
        std::fs::create_dir_all(root.join("projects/x")).unwrap();
        std::fs::create_dir_all(root.join("elsewhere")).unwrap();
        std::fs::write(root.join("assets/GeneralUser.sf2"), b"").unwrap();
        let song = root.join("projects/x/song.daw.json");
        assert_eq!(default_sf2(&song, &root.join("elsewhere")), root.join("assets/GeneralUser.sf2"));
        // A relative project path resolves against the working directory.
        assert_eq!(default_sf2(std::path::Path::new("projects/x/song.daw.json"), &root),
            root.join("assets/GeneralUser.sf2"));
        // Nothing anywhere: the working-directory default (for the error message).
        let bare = std::env::temp_dir().join(format!("daw_mcp_sf2_none_{}", std::process::id()));
        std::fs::create_dir_all(&bare).unwrap();
        assert_eq!(default_sf2(&bare.join("s.daw.json"), &bare), bare.join("assets/GeneralUser.sf2"));
        std::fs::remove_dir_all(&root).ok();
        std::fs::remove_dir_all(&bare).ok();
    }

    #[test]
    fn analysis_tools_resolve_samples_relative_to_the_project() {
        let sf2 = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/GeneralUser.sf2");
        if !sf2.exists() {
            assert!(std::env::var_os("DAW_REQUIRE_TEST_ASSETS").is_none(), "required audio test assets missing");
            eprintln!("skip: no soundfont");
            return;
        }
        // The kick pad lives next to the project as `samples/kick.wav`; the
        // test runs from the crate directory, so cwd-relative lookups miss it.
        let dir = std::env::temp_dir().join(format!("daw_mcp_relassets_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("samples")).unwrap();
        let spec = hound::WavSpec { channels: 1, sample_rate: 44100, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut w = hound::WavWriter::create(dir.join("samples/kick.wav"), spec).unwrap();
        for i in 0..4410 { w.write_sample(((i as f32 * 0.05).sin() * 12000.0) as i16).unwrap(); }
        w.finalize().unwrap();
        let path = dir.join("song.daw.json");
        let mut p = Project::default_project();
        p.tracks[0].instrument = daw_core::project::Instrument::Sampler {
            pads: vec![serde_json::from_value(serde_json::json!({"pitch": 36, "path": "samples/kick.wav"})).unwrap()],
        };
        let t = DawTools { store: crate::store::ProjectStore::new(path.clone()), sf2_path: sf2, history: Default::default() };
        t.store.save(&p).unwrap();
        t.analyze_mix(None, None, None).expect("analyze_mix finds project-relative samples");
        t.analyze_arrangement().expect("analyze_arrangement finds project-relative samples");
        t.snapshot().expect("snapshot finds project-relative samples");
        t.check().expect("check finds project-relative samples");
        t.auto_balance().expect("auto_balance finds project-relative samples");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn auto_balance_tool_applies_volumes() {
        let sf2 = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/GeneralUser.sf2");
        if !sf2.exists() {
            assert!(std::env::var_os("DAW_REQUIRE_TEST_ASSETS").is_none(), "required audio test assets missing"); eprintln!("skip: no soundfont");
            return;
        }
        let (_, path) = tools("balance");
        let t = DawTools { store: crate::store::ProjectStore::new(path.clone()), sf2_path: sf2, history: Default::default() };
        t.set_track("t1".into(), Some(0.2), None, None, None, None, None, None).unwrap();
        let out = t.auto_balance().unwrap();
        assert!(out.contains("balanced:"), "{out}");
        let p = daw_core::project::format::load(&path).unwrap();
        assert!(p.tracks[0].volume > 0.2, "quiet drums boosted, got {}", p.tracks[0].volume);
    }

    #[test]
    fn listen_renders_and_reports() {
        let sf2 = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/GeneralUser.sf2");
        if !sf2.exists() {
            assert!(std::env::var_os("DAW_REQUIRE_TEST_ASSETS").is_none(), "required audio test assets missing"); eprintln!("skip: no soundfont");
            return;
        }
        let (_, path) = tools("listen");
        let t = DawTools { store: crate::store::ProjectStore::new(path.clone()), sf2_path: sf2, history: Default::default() };
        let report = t.listen(None, None, None).unwrap();
        assert!(report.contains("peak"), "{report}");
        assert!(report.contains("per-bar RMS"));
        assert!(report.contains(".wav"), "mentions the render path");
        // Range render: 1 bar at 120bpm = 2.0s.
        let report = t.listen(Some(0), Some(1), None).unwrap();
        assert!(report.contains("duration 2.0"), "{report}");
        // Unknown solo track errors with the valid list.
        let err = t.listen(None, None, Some(vec!["t9_missing".into()])).unwrap_err();
        assert!(err.contains("t1"), "unknown track listed: {err}");
        // Solo a real track works.
        let report = t.listen(Some(0), Some(1), Some(vec!["t2".into()])).unwrap();
        assert!(report.contains("peak"), "{report}");
    }

    #[test]
    fn returns_and_region_merge() {
        let (t, path) = tools("returns");
        t.set_returns(serde_json::json!({"reverb": {"room_size": 0.8}, "delay": {"time_ms": 500}}))
            .unwrap();
        let p = daw_core::project::format::load(&path).unwrap();
        assert_eq!(p.returns.reverb.room_size, 0.8);
        assert_eq!(p.returns.delay.time_ms, 500);
        let err = t.set_returns(serde_json::json!({"chorus": {}})).unwrap_err();
        assert!(err.contains("chorus"));
    }

    #[test]
    fn spatial_options_are_saved_and_invalid_controls_do_not_write() {
        let (t,path)=tools("spatial");
        t.set_returns(serde_json::json!({"reverb":{"gain":0.37,"predelay_ms":24,"low_cut_hz":180.,"high_cut_hz":7000.},"delay":{"gain":0.28,"sync":"eighth_dotted","modulation_ms":2.5}})).unwrap();
        t.apply_spatial_preset("tape_echo".into()).unwrap();
        let p=daw_core::project::format::load(&path).unwrap();
        assert_eq!(p.returns.delay.sync,Some(daw_core::project::EchoDivision::EighthDotted));
        assert_eq!(p.returns.delay.gain,0.28);assert_eq!(p.returns.reverb.predelay_ms,24);
        let saved=std::fs::read(&path).unwrap();
        for bad in [serde_json::json!({"delay":{"modulation_ms":21}}),serde_json::json!({"reverb":{"low_cut_hz":1800,"high_cut_hz":1000}}),serde_json::json!({"delay":{"sync":"random"}})] {
            assert!(t.set_returns(bad).is_err()); assert_eq!(std::fs::read(&path).unwrap(),saved);
        }
        assert!(t.apply_spatial_preset("unknown".into()).is_err());assert_eq!(std::fs::read(&path).unwrap(),saved);
    }

    #[test]
    fn clap_parameter_metadata_uses_real_ids_without_editing_project() {
        let (t,path)=tools("clap-metadata");
        let plugin=std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/libdaw_clap_testplug_gain.so");
        assert!(plugin.exists(),"build the workspace test plugin before this regression");
        // Project-file plugin paths must sit inside a CLAP search path.
        std::env::set_var("CLAP_PATH",plugin.parent().unwrap());
        let uid=t.store.mutate(|p|Ok(p.add_clap_fx("t1",plugin.to_str().unwrap(),"test.gain").unwrap())).unwrap();
        let saved=std::fs::read(&path).unwrap();
        let data: serde_json::Value=serde_json::from_str(&t.get_clap_params(uid).unwrap()).unwrap();
        let gain=&data["params"][0];
        assert_eq!(gain["name"],"Gain");assert_eq!(gain["default"],1.0);
        assert_eq!(gain["readonly"],false);assert_eq!(gain["stepped"],false);
        assert!(gain["id"].is_u64());assert_eq!(std::fs::read(&path).unwrap(),saved);
        assert!(t.get_clap_params("missing".into()).is_err());
    }

    #[test]
    fn foreground_and_melody_tools_validate_and_persist() {
        let (t, path) = tools("fg");
        t.set_volume_automation(
            "t2".into(),
            serde_json::json!([
                {"tick": 0, "gain": 0.45},
                {"tick": 480, "gain": 1.0}
            ]),
        )
        .unwrap();
        t.set_pattern_cc(
            "p2".into(),
            serde_json::json!([
                {"tick": 0, "cc": 64, "value": 127},
                {"tick": 420, "cc": 64, "value": 0},
                {"tick": 0, "cc": 11, "value": 95}
            ]),
        )
        .unwrap();
        t.set_legato("p2".into(), true, Some(15), Some(90)).unwrap();
        t.set_clip_gain("t2".into(), 0, 0.85, None).unwrap();
        t.set_notes(
            "p2".into(),
            vec![
                NoteArg { pitch: 67, tick: 0, duration: 90, vel: 82 },
                NoteArg { pitch: 72, tick: 120, duration: 180, vel: 98 },
                NoteArg { pitch: 71, tick: 300, duration: 60, vel: 88 },
                NoteArg { pitch: 69, tick: 360, duration: 90, vel: 80 },
            ],
        )
        .unwrap();
        let report = t.analyze_melody("t2".into(), None, None).unwrap();
        assert!(report.contains("melody (t2"), "{report}");
        let p = daw_core::project::format::load(&path).unwrap();
        assert_eq!(p.tracks[1].volume_automation.len(), 2);
        assert_eq!(p.arrangement[1].gain, 0.85);
        let daw_core::project::Pattern::PianoRoll(pr) = &p.patterns[1] else { panic!() };
        assert!(pr.legato);
        assert_eq!(pr.legato_overlap_ticks, 15);
        assert_eq!(pr.legato_max_gap_ticks, Some(90));
        assert_eq!(pr.cc_events.len(), 3);
        assert!(t.set_clip_gain("t2".into(), 0, 2.5, None).is_err());
        assert!(t.set_pattern_cc("p2".into(), serde_json::json!([{"tick": 0, "cc": 99, "value": 64}])).is_err());
    }
}
