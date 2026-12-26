//! Sync tool core: every method = load → pure daw-core op → validate →
//! atomic save, returning a text reply ending in the fresh project summary.
//! The rmcp wrappers in `main.rs` are one-liners over this, so everything
//! here is testable without MCP plumbing.

use crate::store::{summary, ProjectStore};
use daw_core::project::{format::resolve_asset_path, Note, Pattern, Project, TrackType};
use std::path::Path;
use std::sync::OnceLock;

pub const COMPOSITION_GUIDE_DOC: &str = include_str!("../../../docs/music-collaboration.md");

/// Extract a named task section from `docs/music-collaboration.md`, or return
/// the full document when `section` is `None` or `"all"`.
pub fn composition_guide_section(section: Option<&str>) -> Result<String, String> {
    let Some(raw) = section.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(COMPOSITION_GUIDE_DOC.to_string());
    };
    let key = raw.to_ascii_lowercase().replace('-', "_");
    if key == "all" || key == "full" {
        return Ok(COMPOSITION_GUIDE_DOC.to_string());
    }
    let heading = match key.as_str() {
        "overview" | "workflow" | "compose" => "## Compose, render, revise",
        "listening" | "listen" | "audition" => "### Listening tools",
        "admin" | "administrative" | "quick_edits" => "### Administrative edits",
        "melody" | "two_stave" | "lead" => "### Melody (Two-Stave Gate)",
        "groove" | "rhythm" => "### Groove",
        "texture" | "arrangement" | "ambient" => "### Texture",
        "sound_design" | "synth" => "### Sound design",
        "mix_repair" | "mix" | "mixing" => "### Mix repair",
        "sustained_leads" | "blending" => "### Blending sustained leads (violin, sax, trumpet)",
        "performance" => "## Performance notes",
        "research" | "evaluation" => "## Research and evaluation",
        _ => {
            return Err(format!(
                "unknown composition_guide section '{raw}'. Valid sections: overview, listening, admin, melody, groove, texture, sound_design, mix_repair, sustained_leads, performance, research, all"
            ));
        }
    };
    let heading_level = heading.chars().take_while(|&c| c == '#').count();
    let mut lines = COMPOSITION_GUIDE_DOC.lines();
    let mut out = Vec::new();
    let mut capturing = false;
    for line in &mut lines {
        if !capturing {
            if line.trim() == heading {
                capturing = true;
                out.push(line);
            }
        } else {
            let trimmed = line.trim_start();
            let hashes = trimmed.chars().take_while(|&c| c == '#').count();
            if hashes > 0 && hashes <= heading_level && trimmed.as_bytes().get(hashes) == Some(&b' ') {
                break;
            }
            out.push(line);
        }
    }
    if out.is_empty() {
        return Err(format!("composition_guide section '{raw}' not found in documentation"));
    }
    Ok(out.join("\n").trim().to_string())
}

pub struct DawTools {
    pub store: ProjectStore,
    pub sf2_path: std::path::PathBuf,
    /// Versions of each designed sound this server session (sound_design).
    pub history: crate::sound_design::SoundHistory,
    /// Immutable-base AI Takes / variation drafts (H1–H7), isolated from the song.
    pub variations: std::sync::Arc<std::sync::Mutex<daw_core::session::VariationStore>>,
    /// Offline operation-id ledger (`operation_id -> (payload_digest, cached_reply)`) for H5/H6 idempotency.
    pub applied_op_ids:
        std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, (String, String)>>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClipTargeting {
    /// Legacy covering-bar mode: clears or targets clips covering `bar` (warning: may erase an earlier multi-bar clip).
    #[default]
    Covering,
    /// Exact `(track_id, bar, offset_ticks)` targeting: preserves all neighboring/overlapping clips in order and rejects missing or ambiguous targets.
    Exact,
}

fn format_clip_report(headline: String, warnings: &[String]) -> String {
    if warnings.is_empty() {
        headline
    } else {
        format!("{headline}\nwarnings: {}", warnings.join("; "))
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct NoteArg {
    /// MIDI pitch (60 = C4).
    pub pitch: u8,
    /// Start tick within the pattern (120 ticks per quarter note; bar length = project `ticks_per_bar`, e.g. 480 in 4/4).
    pub tick: u32,
    /// Length in ticks (120 = quarter note, 60 = eighth, 30 = sixteenth).
    pub duration: u32,
    /// Velocity 1-127.
    pub vel: u8,
}

fn default_batch_clip_gain() -> f32 { 1.0 }

/// Typed edit operations for `edit_batch` (excludes full-project replacement).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BatchEditArg {
    /// Set base tempo in BPM (20..=400).
    Tempo { bpm: f64 },
    /// Adjust track mix fields (`volume` 0..=2, `pan` -1..=1, `muted`).
    Track {
        id: String,
        volume: Option<f32>,
        pan: Option<f32>,
        muted: Option<bool>,
    },
    /// Create a new piano-roll pattern on `track_id`.
    AddPianoRoll {
        track_id: String,
        pattern_id: String,
        name: String,
        bars: u8,
        #[serde(default)]
        notes: Vec<NoteArg>,
    },
    /// Replace all notes in an existing piano-roll pattern.
    SetNotes {
        pattern_id: String,
        notes: Vec<NoteArg>,
    },
    /// Place or replace a clip at exact `(track_id, bar, offset_ticks)` without disturbing neighbors.
    PlaceClip {
        track_id: String,
        pattern_id: String,
        bar: u32,
        #[serde(default)]
        offset_ticks: u32,
        len_bars: Option<u32>,
        #[serde(default = "default_batch_clip_gain")]
        gain: f32,
    },
    /// Remove the clip at exact `(track_id, bar, offset_ticks)` without disturbing neighbors.
    RemoveClip {
        track_id: String,
        bar: u32,
        #[serde(default)]
        offset_ticks: u32,
    },
}

impl BatchEditArg {
    pub fn into_core_edit(self) -> Result<daw_core::session::Edit, String> {
        match self {
            BatchEditArg::Tempo { bpm } => {
                if !bpm.is_finite() {
                    return Err(format!("bpm must be finite, got {bpm}"));
                }
                Ok(daw_core::session::Edit::Tempo { bpm })
            }
            BatchEditArg::Track {
                id,
                volume,
                pan,
                muted,
            } => {
                if let Some(v) = volume {
                    if !v.is_finite() {
                        return Err(format!("volume must be finite, got {v}"));
                    }
                }
                if let Some(p) = pan {
                    if !p.is_finite() {
                        return Err(format!("pan must be finite, got {p}"));
                    }
                }
                Ok(daw_core::session::Edit::Track {
                    id,
                    volume,
                    pan,
                    muted,
                })
            }
            BatchEditArg::AddPianoRoll {
                track_id,
                pattern_id,
                name,
                bars,
                notes,
            } => Ok(daw_core::session::Edit::AddPianoRoll {
                track_id,
                pattern_id,
                name,
                bars,
                notes: notes
                    .into_iter()
                    .map(|n| Note {
                        pitch: n.pitch,
                        tick: n.tick,
                        duration: n.duration,
                        vel: n.vel,
                    })
                    .collect(),
            }),
            BatchEditArg::SetNotes { pattern_id, notes } => {
                Ok(daw_core::session::Edit::SetNotes {
                    pattern_id,
                    notes: notes
                        .into_iter()
                        .map(|n| Note {
                            pitch: n.pitch,
                            tick: n.tick,
                            duration: n.duration,
                            vel: n.vel,
                        })
                        .collect(),
                })
            }
            BatchEditArg::PlaceClip {
                track_id,
                pattern_id,
                bar,
                offset_ticks,
                len_bars,
                gain,
            } => {
                if !gain.is_finite() {
                    return Err(format!("clip gain must be finite, got {gain}"));
                }
                Ok(daw_core::session::Edit::PlaceClip {
                    track_id,
                    pattern_id,
                    bar,
                    offset_ticks,
                    len_bars,
                    gain,
                })
            }
            BatchEditArg::RemoveClip {
                track_id,
                bar,
                offset_ticks,
            } => Ok(daw_core::session::Edit::RemoveClip {
                track_id,
                bar,
                offset_ticks,
            }),
        }
    }
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct BatchChangedIds {
    pub tempo: bool,
    pub track_ids: Vec<String>,
    pub pattern_ids: Vec<String>,
    pub clip_positions: Vec<String>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct EditBatchReport {
    pub status: &'static str,
    pub operation_id: String,
    pub revision: u64,
    pub applied_revision: u64,
    pub project_hash: String,
    pub engine_status: String,
    pub loading_audio_resources: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_generation: Option<u64>,
    pub changed: BatchChangedIds,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub next_action: String,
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
pub fn default_sf2(project: &std::path::Path, cwd: &std::path::Path, server: &std::path::Path) -> std::path::PathBuf {
    const REL: &str = "assets/GeneralUser.sf2";
    let in_cwd = cwd.join(REL);
    if in_cwd.exists() {
        return in_cwd;
    }
    let project = if project.is_absolute() { project.to_path_buf() } else { cwd.join(project) };
    // An installed server keeps the soundfont in the folder above its own.
    project.ancestors().skip(1).chain(server.ancestors().skip(1))
        .map(|dir| dir.join(REL)).find(|p| p.exists()).unwrap_or(in_cwd)
}

struct VersionSong {
    dir: std::path::PathBuf,
    /// `None` while the song has not been saved.
    file: Option<String>,
    /// Which document is open in the app; `None` when working on a file.
    generation: Option<u64>,
    project: Project,
}

impl DawTools {
    pub fn new(path: std::path::PathBuf) -> Self {
        Self::with_store(ProjectStore::new(path))
    }

    pub fn with_store(store: ProjectStore) -> Self {
        let sf2_path = std::env::var("DAW_SF2").map(std::path::PathBuf::from).unwrap_or_else(|_| {
            let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
            default_sf2(&store.path, &cwd, &std::env::current_exe().unwrap_or_default())
        });
        Self {
            store,
            sf2_path,
            history: Default::default(),
            variations: std::sync::Arc::new(std::sync::Mutex::new(
                daw_core::session::VariationStore::default(),
            )),
            applied_op_ids: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
        }
    }

    /// Build a per-request view sharing `sf2_path`, sound-design history, and
    /// variation drafts, bound to a fresh request-scoped `ProjectStore`.
    pub fn with_request_store(&self, store: ProjectStore) -> Self {
        Self {
            store,
            sf2_path: self.sf2_path.clone(),
            history: std::sync::Arc::clone(&self.history),
            variations: std::sync::Arc::clone(&self.variations),
            applied_op_ids: std::sync::Arc::clone(&self.applied_op_ids),
        }
    }

    /// Snapshot the current document identity, revision, project, and hash without
    /// modifying the song, file bytes, or undo stack.
    /// The open song and a name for it that survives edits: its file name, or
    /// the title of a live song that has not been saved yet.
    fn song_with_key(&self) -> Result<(Project, String), String> {
        if self.store.live_socket.is_some() {
            let state = self.store.inspect_live()?;
            let key = state.project_file.unwrap_or_else(|| format!("unsaved {}", state.project.project.name));
            return Ok((state.project, key));
        }
        let key = self.store.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Ok((self.store.load()?, key))
    }

    pub(crate) fn current_document_snapshot(
        &self,
    ) -> Result<(String, Option<u64>, Option<u64>, Project, String), String> {
        if self.store.live_socket.is_some() {
            let state = self.store.inspect_live()?;
            let doc_id = state
                .project_directory
                .as_ref()
                .map(|d| d.display().to_string())
                .unwrap_or_else(|| self.store.path.display().to_string());
            let hash = daw_core::project::format::project_revision(&state.project)
                .map_err(|e| e.to_string())?;
            Ok((
                doc_id,
                state.document_generation,
                Some(state.revision),
                state.project,
                hash,
            ))
        } else {
            let project = self.store.load()?;
            let doc_id = std::fs::canonicalize(&self.store.path)
                .unwrap_or_else(|_| self.store.path.clone())
                .display()
                .to_string();
            let hash = daw_core::project::format::project_revision(&project)
                .map_err(|e| e.to_string())?;
            Ok((doc_id, None, None, project, hash))
        }
    }

    // ── H1 / H2: Variation drafts & phrase transforms ────────────────────────

    #[allow(clippy::too_many_arguments)]
    pub fn create_variation(
        &self,
        id: Option<String>,
        label: String,
        prompt: String,
        track_ids: Vec<String>,
        clip_refs: Vec<daw_core::session::ClipRef>,
        start_bar: u32,
        end_bar: u32,
        protected_track_ids: Vec<String>,
        preserve_outside_range: bool,
    ) -> Result<String, String> {
        let (doc_id, doc_gen, rev, project, _hash) = self.current_document_snapshot()?;
        let var_id = id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("var-{}", daw_io::session::operation_id()));
        let mut store = self
            .variations
            .lock()
            .map_err(|_| "variation store lock poisoned".to_string())?;
        let draft = store
            .create_variation(
                var_id,
                doc_id,
                doc_gen,
                rev,
                project,
                track_ids,
                clip_refs,
                start_bar,
                end_bar,
                daw_core::session::VariationConstraints {
                    label,
                    prompt,
                    protected_track_ids,
                    preserve_outside_range,
                },
            )
            .map_err(|e| e.to_string())?;
        let payload = serde_json::json!({
            "variation_id": draft.id,
            "label": draft.binding.constraints.label,
            "base_hash": draft.binding.base_hash,
            "base_revision": draft.binding.base_revision,
            "document_generation": draft.binding.document_generation,
            "track_ids": draft.binding.track_ids,
            "clip_refs": draft.binding.clip_refs,
            "start_bar": draft.binding.start_bar,
            "end_bar": draft.binding.end_bar,
            "protected_track_ids": draft.binding.constraints.protected_track_ids,
            "preserve_outside_range": draft.binding.constraints.preserve_outside_range,
            "draft_hash": draft.draft_hash,
            "stale": false,
        });
        serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
    }

    pub fn list_variations(&self) -> Result<String, String> {
        let (doc_id, doc_gen, rev, _project, hash) = self.current_document_snapshot()?;
        let store = self
            .variations
            .lock()
            .map_err(|_| "variation store lock poisoned".to_string())?;
        let items: Vec<_> = store
            .iter()
            .map(|d| {
                serde_json::json!({
                    "variation_id": d.id,
                    "label": d.binding.constraints.label,
                    "track_ids": d.binding.track_ids,
                    "start_bar": d.binding.start_bar,
                    "end_bar": d.binding.end_bar,
                    "base_hash": d.binding.base_hash,
                    "base_revision": d.binding.base_revision,
                    "draft_hash": d.draft_hash,
                    "isolated_patterns": d.isolated_patterns,
                    "compared_render_id": d.compared_render_id,
                    "stale": d.is_stale(&doc_id, doc_gen, rev, &hash),
                })
            })
            .collect();
        serde_json::to_string_pretty(&serde_json::json!({ "variations": items }))
            .map_err(|e| e.to_string())
    }

    pub fn discard_variation(&self, variation_id: String) -> Result<String, String> {
        let mut store = self
            .variations
            .lock()
            .map_err(|_| "variation store lock poisoned".to_string())?;
        if !store.discard(&variation_id) {
            return Err(format!("unknown variation '{variation_id}'"));
        }
        serde_json::to_string_pretty(&serde_json::json!({
            "variation_id": variation_id,
            "status": "discarded",
        }))
        .map_err(|e| e.to_string())
    }

    pub fn transform_phrase(
        &self,
        variation_id: String,
        track_id: String,
        transform: daw_core::project::phrase::PhraseTransform,
    ) -> Result<String, String> {
        let (doc_id, doc_gen, rev, _project, hash) = self.current_document_snapshot()?;
        let mut store = self
            .variations
            .lock()
            .map_err(|_| "variation store lock poisoned".to_string())?;
        let draft = store
            .get_mut(&variation_id)
            .ok_or_else(|| format!("unknown variation '{variation_id}'"))?;
        if draft.is_stale(&doc_id, doc_gen, rev, &hash) {
            return Err(format!(
                "variation '{variation_id}' is stale (open song changed); create a fresh variation against the current revision"
            ));
        }
        if !draft.binding.track_ids.iter().any(|t| t == &track_id) {
            return Err(format!(
                "track '{track_id}' is not in variation '{variation_id}' targets ({:?})",
                draft.binding.track_ids
            ));
        }
        let outcome = daw_core::project::phrase::isolate_and_transform_phrase(
            &draft.draft_project,
            &track_id,
            draft.binding.start_bar,
            draft.binding.end_bar,
            &draft.binding.constraints.protected_track_ids,
            draft.binding.constraints.preserve_outside_range,
            &transform,
        )
        .map_err(|e| e.to_string())?;

        // Also re-verify all protected tracks and outside-selection events against the
        // original immutable base so repeated transforms on one draft can never drift.
        let tpb = draft.base_project.ticks_per_bar();
        let sel_start = draft.binding.start_bar.saturating_mul(tpb);
        let sel_end = draft.binding.end_bar.saturating_mul(tpb);
        let total_ticks = draft
            .base_project
            .song_bars()
            .max(draft.binding.end_bar)
            .saturating_mul(tpb);
        for pid in &draft.binding.constraints.protected_track_ids {
            let base_ev = daw_core::project::phrase::capture_track_scheduled_events(
                &draft.base_project,
                pid,
                total_ticks,
            );
            let next_ev = daw_core::project::phrase::capture_track_scheduled_events(
                &outcome.project,
                pid,
                total_ticks,
            );
            if base_ev != next_ev {
                return Err(format!(
                    "transformation rejected: protected track '{pid}' drifted from immutable base"
                ));
            }
        }
        if draft.binding.constraints.preserve_outside_range {
            let filter_out = |evs: Vec<daw_core::project::phrase::ScheduledEventTuple>| {
                evs.into_iter()
                    .filter(|ev| {
                        let t = match ev {
                            daw_core::project::phrase::ScheduledEventTuple::NoteOn { tick, .. }
                            | daw_core::project::phrase::ScheduledEventTuple::Cc { tick, .. }
                            | daw_core::project::phrase::ScheduledEventTuple::PitchBend { tick, .. }
                            | daw_core::project::phrase::ScheduledEventTuple::VolumeAuto { tick, .. } => *tick,
                        };
                        t < sel_start || t >= sel_end
                    })
                    .collect::<Vec<_>>()
            };
            let base_out = filter_out(daw_core::project::phrase::capture_track_scheduled_events(
                &draft.base_project,
                &track_id,
                total_ticks,
            ));
            let next_out = filter_out(daw_core::project::phrase::capture_track_scheduled_events(
                &outcome.project,
                &track_id,
                total_ticks,
            ));
            if base_out != next_out {
                return Err(format!(
                    "transformation rejected: track '{track_id}' events outside bars {}..{} drifted from immutable base",
                    draft.binding.start_bar, draft.binding.end_bar
                ));
            }
        }

        let new_hash = daw_core::project::format::project_revision(&outcome.project)
            .map_err(|e| e.to_string())?;
        draft.draft_project = outcome.project;
        draft.draft_hash = new_hash.clone();
        draft.compared_render_id = None;
        draft.compared_base_render_id = None;
        draft
            .isolated_patterns
            .retain(|(tid, _)| tid != &track_id);
        draft
            .isolated_patterns
            .push((track_id.clone(), outcome.isolated_pattern_id.clone()));
        draft.applied_transforms.push((
            track_id.clone(),
            draft.binding.start_bar,
            draft.binding.end_bar,
            transform,
        ));

        let payload = serde_json::json!({
            "variation_id": variation_id,
            "track_id": track_id,
            "isolated_pattern_id": outcome.isolated_pattern_id,
            "split_left": outcome.split_left,
            "split_right": outcome.split_right,
            "right_phase_rotated": outcome.right_phase_rotated,
            "base_hash": draft.binding.base_hash,
            "draft_hash": new_hash,
        });
        serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
    }

    /// H3 · Render a controlled comparison of the immutable base plus 1–2 variation
    /// drafts with identical warm-up, release tail, mix, and asset context,
    /// reusing compatible completed renders within E6's budget and keeping the
    /// last valid comparison intact if a candidate is missing, cancelled, or fails.
    #[allow(clippy::too_many_arguments)]
    pub fn compare_variations(
        &self,
        variation_ids: Vec<String>,
        tail_bars: u32,
        dry: bool,
        wait_seconds: f64,
        question: Option<String>,
        prepare_blind_pair: bool,
    ) -> Result<String, String> {
        if variation_ids.is_empty() || variation_ids.len() > 2 {
            return Err("compare_variations requires 1 or 2 variation_ids".into());
        }
        if !wait_seconds.is_finite() || !(0.5..=30.0).contains(&wait_seconds) {
            return Err("wait_seconds must be finite and in 0.5–30".into());
        }
        let (doc_id, doc_gen, rev, _cur_proj, cur_hash) = self.current_document_snapshot()?;
        let base_dir = if self.store.live_socket.is_some() {
            self.store
                .inspect_live()?
                .project_directory
                .unwrap_or_else(|| std::path::PathBuf::from("."))
        } else {
            self.store
                .path
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .to_path_buf()
        };

        // Snapshot candidates and preserve the last valid comparison in case anything fails.
        let (last_valid, base_project, base_hash, range, candidates, missing) = {
            let store = self
                .variations
                .lock()
                .map_err(|_| "variation store lock poisoned".to_string())?;
            let last_valid = store.last_valid_comparison.clone();
            let mut found = Vec::new();
            let mut missing = Vec::new();
            for vid in &variation_ids {
                match store.get(vid) {
                    Some(d) => {
                        if d.is_stale(&doc_id, doc_gen, rev, &cur_hash) {
                            missing.push(serde_json::json!({
                                "variation_id": vid,
                                "error": "stale variation (song changed since creation)",
                            }));
                        } else {
                            found.push((
                                d.id.clone(),
                                d.binding.constraints.label.clone(),
                                d.binding.base_hash.clone(),
                                d.draft_hash.clone(),
                                d.binding.start_bar,
                                d.binding.end_bar,
                                std::sync::Arc::clone(&d.base_project),
                                d.draft_project.clone(),
                            ));
                        }
                    }
                    None => {
                        missing.push(serde_json::json!({
                            "variation_id": vid,
                            "error": format!("unknown variation '{vid}'"),
                        }));
                    }
                }
            }
            if found.is_empty() {
                let payload = serde_json::json!({
                    "status": "incomplete",
                    "errors": missing,
                    "last_valid_comparison": last_valid,
                });
                return serde_json::to_string_pretty(&payload).map_err(|e| e.to_string());
            }
            let base_hash = found[0].2.clone();
            let base_project = std::sync::Arc::clone(&found[0].6);
            let mut min_start = found[0].4;
            let mut max_end = found[0].5;
            for item in &found {
                if item.2 != base_hash {
                    return Err("all compared variations must share the same base_hash".into());
                }
                min_start = min_start.min(item.4);
                max_end = max_end.max(item.5);
            }
            let song_bars = base_project.song_bars().max(max_end);
            let render_end = max_end.saturating_add(tail_bars).min(song_bars);
            (
                last_valid,
                base_project,
                base_hash,
                (min_start, render_end),
                found,
                missing,
            )
        };

        // Helper to render-or-reuse one immutable candidate within E6's budget,
        // pinning asset fingerprints before and after so a changed sample is caught.
        let render_or_reuse = |candidate_proj: &Project,
                               source_hash: &str|
         -> Result<(crate::jobs::JobReport, bool), String> {
            let runtime = daw_core::project::format::resolve_assets(
                candidate_proj,
                &base_dir,
                &std::env::current_dir().map_err(|e| e.to_string())?,
            );
            let expected_assets =
                daw_core::project::format::asset_fingerprints(&runtime, &self.sf2_path)
                    .map_err(|e| e.to_string())?;
            let effective_hash = if dry {
                let mut tmp = candidate_proj.clone();
                for tr in &mut tmp.tracks {
                    tr.effects = Default::default();
                    tr.clap_fx.clear();
                    tr.modulators.retain(|m| {
                        matches!(
                            m.dest,
                            daw_core::project::ModDest::Volume | daw_core::project::ModDest::Pan
                        )
                    });
                }
                tmp.returns.reverb.muted = true;
                tmp.returns.delay.muted = true;
                daw_core::project::format::project_revision(&tmp).map_err(|e| e.to_string())?
            } else {
                daw_core::project::format::project_revision(candidate_proj)
                    .map_err(|e| e.to_string())?
            };
            if let Some(reused) = crate::jobs::manager().find_reusable_in(
                &base_dir,
                &effective_hash,
                Some(range),
                dry,
                &expected_assets,
            ) {
                return Ok((reused, true));
            }
            let job_id = crate::jobs::manager().submit_with_provenance(
                candidate_proj.clone(),
                source_hash.to_string(),
                None,
                rev,
                doc_gen,
                base_dir.clone(),
                self.sf2_path.clone(),
                Some(range),
                dry,
            )?;
            let report = crate::jobs::manager().status_in_wait(
                &base_dir,
                &job_id,
                Some(wait_seconds),
            )?;
            if report.state != "completed" {
                return Err(format!(
                    "render {} ended in state '{}' ({:?})",
                    report.id, report.state, report.error
                ));
            }
            Ok((report, false))
        };

        let mut errors = missing;
        let base_res = render_or_reuse(&base_project, &base_hash);
        let (base_report, base_reused) = match base_res {
            Ok(pair) => pair,
            Err(err) => {
                errors.push(serde_json::json!({ "candidate": "base", "error": err }));
                let payload = serde_json::json!({
                    "status": "incomplete",
                    "range": [range.0, range.1],
                    "errors": errors,
                    "last_valid_comparison": last_valid,
                });
                return serde_json::to_string_pretty(&payload).map_err(|e| e.to_string());
            }
        };

        let mut draft_results = Vec::new();
        let mut completed_links: Vec<(String, String, String)> = Vec::new();
        let mut blind_pairs = Vec::new();
        for (vid, label, _bhash, dhash, _s, _e, _bp, dproj) in &candidates {
            match render_or_reuse(dproj, dhash) {
                Ok((rep, reused)) => {
                    completed_links.push((vid.clone(), dhash.clone(), rep.id.clone()));
                    if prepare_blind_pair {
                        let q = question
                            .clone()
                            .unwrap_or_else(|| format!("Compare base vs variation ({label}) on bars {}–{}: which works better?", range.0 + 1, range.1));
                        let dur = rep
                            .artifacts
                            .iter()
                            .find(|p| p.file_name().is_some_and(|n| n == "audio.wav"))
                            .and_then(|p| daw_core::audio::wav_duration_sec(p).ok())
                            .unwrap_or(0.0);
                        if dur >= 5.0 {
                            let clip_dur = dur.min(30.0);
                            if let Ok(pair) = crate::audition::prepare_with_options(
                                &base_dir,
                                base_report.clone(),
                                rep.clone(),
                                0.0,
                                clip_dur,
                                q,
                                crate::audition::ComparisonMode::Controlled,
                                None,
                            ) {
                                blind_pairs.push(pair);
                            }
                        }
                    }
                    draft_results.push(serde_json::json!({
                        "variation_id": vid,
                        "label": label,
                        "draft_hash": dhash,
                        "job_id": rep.id,
                        "reused": reused,
                        "artifacts": rep.artifacts,
                        "analysis": rep.analysis,
                    }));
                }
                Err(err) => {
                    errors.push(serde_json::json!({
                        "variation_id": vid,
                        "error": err,
                    }));
                }
            }
        }

        let complete = errors.is_empty() && completed_links.len() == variation_ids.len();
        let record = if complete {
            let rec = daw_core::session::ComparisonRecord {
                id: format!("cmp-{}", daw_io::session::operation_id()),
                base_hash: base_hash.clone(),
                base_render_id: base_report.id.clone(),
                start_bar: range.0,
                end_bar: range.1,
                draft_render_ids: completed_links.clone(),
            };
            let mut store = self
                .variations
                .lock()
                .map_err(|_| "variation store lock poisoned".to_string())?;
            for (vid, _dhash, rid) in &completed_links {
                if let Some(d) = store.get_mut(vid) {
                    d.compared_render_id = Some(rid.clone());
                    d.compared_base_render_id = Some(base_report.id.clone());
                }
            }
            store.last_valid_comparison = Some(rec.clone());
            Some(rec)
        } else {
            // Even on partial completion, pin the drafts that DID succeed, while
            // preserving `last_valid_comparison` untouched!
            let mut store = self
                .variations
                .lock()
                .map_err(|_| "variation store lock poisoned".to_string())?;
            for (vid, _dhash, rid) in &completed_links {
                if let Some(d) = store.get_mut(vid) {
                    d.compared_render_id = Some(rid.clone());
                    d.compared_base_render_id = Some(base_report.id.clone());
                }
            }
            last_valid
        };

        let payload = serde_json::json!({
            "status": if complete { "complete" } else { "incomplete" },
            "range": [range.0, range.1],
            "dry": dry,
            "base": {
                "base_hash": base_hash,
                "job_id": base_report.id,
                "reused": base_reused,
                "artifacts": base_report.artifacts,
                "analysis": base_report.analysis,
            },
            "variations": draft_results,
            "blind_pairs": blind_pairs,
            "errors": errors,
            "last_valid_comparison": record,
        });
        serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
    }

    /// Resolve the active project base directory (live session directory or file parent).
    fn project_base_dir(&self) -> Result<std::path::PathBuf, String> {
        if self.store.live_socket.is_some() {
            Ok(self
                .store
                .inspect_live()?
                .project_directory
                .unwrap_or_else(|| std::path::PathBuf::from(".")))
        } else {
            Ok(self
                .store
                .path
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .to_path_buf())
        }
    }

    /// H4 · Show structured musical differences (exact bar+tick positions and
    /// before/after values for notes, controllers, bends, and automation) between
    /// a variation draft and its immutable base. When `blind` is true, identifying
    /// differences are withheld during blind voting.
    pub fn diff_variation(&self, variation_id: String, blind: bool) -> Result<String, String> {
        let store = self
            .variations
            .lock()
            .map_err(|_| "variation store lock poisoned".to_string())?;
        let draft = store
            .get(&variation_id)
            .ok_or_else(|| format!("unknown variation '{variation_id}'"))?;
        let mut report =
            crate::diff::diff_projects_structured(&draft.base_project, &draft.draft_project, blind);
        if let Some(obj) = report.as_object_mut() {
            obj.insert("variation_id".into(), serde_json::json!(draft.id));
            obj.insert("base_hash".into(), serde_json::json!(draft.binding.base_hash));
            obj.insert("draft_hash".into(), serde_json::json!(draft.draft_hash));
            if !blind {
                obj.insert(
                    "label".into(),
                    serde_json::json!(draft.binding.constraints.label),
                );
                obj.insert(
                    "range".into(),
                    serde_json::json!([draft.binding.start_bar, draft.binding.end_bar]),
                );
                obj.insert(
                    "source_draft_ids".into(),
                    serde_json::json!(draft.source_draft_ids),
                );
            }
        }
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
    }

    /// Helper to commit a validated replacement project as ONE checked batch (live)
    /// or ONE conditional atomic file save (offline), honoring `expected_base_hash`,
    /// `expected_revision`, and `operation_id` idempotency.
    fn commit_checked_project_replacement(
        &self,
        label: String,
        expected_base_hash: &str,
        expected_revision: Option<u64>,
        expected_document_generation: Option<u64>,
        operation_id: &str,
        payload_digest: &str,
        next_project: &Project,
    ) -> Result<serde_json::Value, String> {
        if operation_id.trim().is_empty() || operation_id.len() > 128 {
            return Err(serde_json::json!({
                "error_code": "invalid_operation_id",
                "message": "operation_id must be 1..=128 characters",
            })
            .to_string());
        }
        if let Err(err) = next_project.validate() {
            return Err(serde_json::json!({
                "error_code": "invalid_edit",
                "message": format!("candidate project failed validation: {err}"),
                "draft_preserved": true,
            })
            .to_string());
        }

        if self.store.live_socket.is_some() {
            let snapshot = self.store.inspect_live_for_write()?;
            let cur_hash = daw_core::project::format::project_revision(&snapshot.project)
                .map_err(|e| e.to_string())?;
            let exp_rev = expected_revision.unwrap_or(snapshot.revision);
            let exp_gen = expected_document_generation.or(snapshot.document_generation);

            // Check replay/conflict against the live session FIRST only if the live
            // session already has this operation_id? Actually, let Session::execute handle
            // duplicate/reused operation_id when hashes/revisions might have advanced
            // due to the exact same retry! Check if operation_id was already applied?
            // If cur_hash != expected_base_hash, send the request ONLY when we know
            // Session might replay an identical operation_id — wait: if expected_revision
            // is passed to Session::execute, Session checks `completed` BEFORE checking
            // `expected_revision`! Let's check: yes, Session checks completed op_id first,
            // then expected_document_generation, then expected_revision!
            if cur_hash != expected_base_hash && expected_revision.is_none() {
                let conflict_changes =
                    crate::diff::diff_projects(&snapshot.project, next_project);
                return Err(serde_json::json!({
                    "error_code": "stale_base",
                    "message": "open song changed since draft/version base; rebuild and re-compare before acceptance",
                    "expected_base_hash": expected_base_hash,
                    "current_project_hash": cur_hash,
                    "current_revision": snapshot.revision,
                    "conflict_changes": conflict_changes,
                    "draft_preserved": true,
                })
                .to_string());
            }

            let resp = self.store.live_request(daw_core::session::Request {
                version: daw_core::session::PROTOCOL_VERSION,
                operation_id: operation_id.to_string(),
                expected_revision: Some(exp_rev),
                expected_document_generation: exp_gen,
                command: daw_core::session::Command::Batch {
                    label,
                    edits: vec![daw_core::session::Edit::Replace {
                        project: next_project.clone(),
                    }],
                },
            })?;
            if let Some(err) = resp.error {
                return Err(serde_json::json!({
                    "error_code": err.code,
                    "message": err.message,
                    "revision": resp.revision,
                    "current_project_hash": resp.project_hash,
                    "draft_preserved": true,
                })
                .to_string());
            }
            return Ok(serde_json::json!({
                "status": "applied",
                "mode": "live",
                "operation_id": operation_id,
                "revision": resp.revision,
                "applied_revision": resp.applied_revision,
                "engine_status": resp.engine_status,
                "project_hash": resp.project_hash,
                "one_undo_step": true,
            }));
        }

        // Offline conditional file save with operation_id idempotency.
        {
            let ledger = self
                .applied_op_ids
                .lock()
                .map_err(|_| "operation ledger lock poisoned".to_string())?;
            if let Some((seen_digest, cached_reply)) = ledger.get(operation_id) {
                if seen_digest == payload_digest {
                    return serde_json::from_str(cached_reply).map_err(|e| e.to_string());
                }
                return Err(serde_json::json!({
                    "error_code": "operation_id_reused",
                    "message": format!("operation_id '{operation_id}' was already used for a different payload"),
                    "draft_preserved": true,
                })
                .to_string());
            }
        }

        let (disk_proj, disk_bytes_rev) = if self.store.path.exists() {
            let (p, r) = daw_core::project::format::load_versioned(&self.store.path)
                .map_err(|e| e.to_string())?;
            (p, Some(r))
        } else {
            (Project::default_project(), None)
        };
        let disk_hash =
            daw_core::project::format::project_revision(&disk_proj).map_err(|e| e.to_string())?;
        if disk_hash != expected_base_hash {
            return Err(serde_json::json!({
                "error_code": "stale_base",
                "message": "saved project changed since draft base (even if only another track changed); rebuild and re-compare before acceptance",
                "expected_base_hash": expected_base_hash,
                "current_project_hash": disk_hash,
                "draft_preserved": true,
            })
            .to_string());
        }
        let next_bytes_rev = daw_core::project::format::save_if_unchanged(
            next_project,
            &self.store.path,
            disk_bytes_rev.as_deref(),
        )
        .map_err(|e| {
            serde_json::json!({
                "error_code": "save_conflict",
                "message": e.to_string(),
                "draft_preserved": true,
            })
            .to_string()
        })?;
        let new_hash = daw_core::project::format::project_revision(next_project)
            .map_err(|e| e.to_string())?;
        let out = serde_json::json!({
            "status": "applied",
            "mode": "file",
            "operation_id": operation_id,
            "project_hash": new_hash,
            "file_revision": next_bytes_rev,
            "one_undo_step": false,
        });
        let cached = out.to_string();
        if let Ok(mut ledger) = self.applied_op_ids.lock() {
            ledger.insert(
                operation_id.to_string(),
                (payload_digest.to_string(), cached),
            );
        }
        Ok(out)
    }

    /// H5 · Accept one compared variation draft as a single checked batch (live)
    /// or conditional atomic file save (offline). Requires the compared source
    /// and draft identities, rejects stale songs even if only another track
    /// changed (showing the semantic conflict and keeping the draft for rebuild),
    /// rejects invalid final edits, and enforces operation_id idempotency.
    pub fn apply_revision(
        &self,
        variation_id: String,
        expected_base_hash: String,
        expected_draft_hash: String,
        expected_revision: Option<u64>,
        operation_id: String,
    ) -> Result<String, String> {
        let payload_digest = daw_core::project::format::digest(
            format!("apply:{variation_id}:{expected_base_hash}:{expected_draft_hash}").as_bytes(),
        );

        // In offline mode, check idempotent retry BEFORE stale-base check so an
        // identical retry after a successful save replays cleanly instead of flagging stale.
        if self.store.live_socket.is_none() {
            if let Ok(ledger) = self.applied_op_ids.lock() {
                if let Some((seen_digest, cached_reply)) = ledger.get(&operation_id) {
                    if seen_digest == &payload_digest {
                        return Ok(cached_reply.clone());
                    }
                    return Err(serde_json::json!({
                        "error_code": "operation_id_reused",
                        "message": format!("operation_id '{operation_id}' was already used for a different payload"),
                        "draft_preserved": true,
                    })
                    .to_string());
                }
            }
        }

        let draft = {
            let store = self
                .variations
                .lock()
                .map_err(|_| "variation store lock poisoned".to_string())?;
            store
                .get(&variation_id)
                .cloned()
                .ok_or_else(|| format!("unknown variation '{variation_id}'"))?
        };

        if draft.compared_render_id.is_none() || draft.compared_base_render_id.is_none() {
            return Err(serde_json::json!({
                "error_code": "comparison_required",
                "message": format!("variation '{variation_id}' has not been compared against its current base; run compare_variations first"),
                "variation_id": variation_id,
                "draft_preserved": true,
            })
            .to_string());
        }
        if expected_base_hash != draft.binding.base_hash {
            return Err(serde_json::json!({
                "error_code": "identity_mismatch",
                "message": "expected_base_hash does not match draft's compared base_hash",
                "expected_base_hash": expected_base_hash,
                "draft_base_hash": draft.binding.base_hash,
                "draft_preserved": true,
            })
            .to_string());
        }
        if expected_draft_hash != draft.draft_hash {
            return Err(serde_json::json!({
                "error_code": "identity_mismatch",
                "message": "expected_draft_hash does not match draft's compared draft_hash",
                "expected_draft_hash": expected_draft_hash,
                "current_draft_hash": draft.draft_hash,
                "draft_preserved": true,
            })
            .to_string());
        }

        // Check whether the open song drifted (even on another track!).
        // In live mode, let identical operation_id replays pass through to Session::execute
        // ONLY when expected_revision == draft.binding.base_revision; otherwise if the song
        // drifted with a fresh operation_id, report the rich semantic conflict.
        let (doc_id, doc_gen, cur_rev, cur_proj, cur_hash) = self.current_document_snapshot()?;
        let song_drifted = draft.is_stale(&doc_id, doc_gen, cur_rev, &cur_hash)
            || expected_revision.is_some_and(|r| Some(r) != cur_rev);

        if song_drifted {
            // In live mode, first check if Session already completed this exact operation_id
            // (duplicate retry of an already-applied commit).
            if self.store.live_socket.is_some() {
                let probe = self.store.live_request(daw_core::session::Request {
                    version: daw_core::session::PROTOCOL_VERSION,
                    operation_id: operation_id.clone(),
                    expected_revision: expected_revision.or(draft.binding.base_revision),
                    expected_document_generation: draft.binding.document_generation,
                    command: daw_core::session::Command::Batch {
                        label: format!("Accept take: {}", draft.binding.constraints.label),
                        edits: vec![daw_core::session::Edit::Replace {
                            project: draft.draft_project.clone(),
                        }],
                    },
                })?;
                if probe.error.is_none() {
                    let out = serde_json::json!({
                        "status": "applied",
                        "mode": "live",
                        "replayed": true,
                        "variation_id": variation_id,
                        "operation_id": operation_id,
                        "revision": probe.revision,
                        "applied_revision": probe.applied_revision,
                        "engine_status": probe.engine_status,
                        "project_hash": probe.project_hash,
                        "compared_render_id": draft.compared_render_id,
                        "compared_base_render_id": draft.compared_base_render_id,
                        "one_undo_step": true,
                    });
                    return serde_json::to_string_pretty(&out).map_err(|e| e.to_string());
                }
                if let Some(err) = &probe.error {
                    if err.code == "operation_id_reused" {
                        return Err(serde_json::json!({
                            "error_code": "operation_id_reused",
                            "message": err.message,
                            "variation_id": variation_id,
                            "draft_preserved": true,
                        })
                        .to_string());
                    }
                }
            }

            let conflict_changes = crate::diff::diff_projects(&draft.base_project, &cur_proj);
            return Err(serde_json::json!({
                "error_code": "stale_base",
                "message": "open song changed since variation was created/compared (even if only another track changed); call rebuild_variation then compare_variations before accepting",
                "variation_id": variation_id,
                "expected_base_hash": expected_base_hash,
                "current_project_hash": cur_hash,
                "expected_revision": expected_revision.or(draft.binding.base_revision),
                "current_revision": cur_rev,
                "conflict_changes": conflict_changes,
                "draft_preserved": true,
                "next_action": "Call rebuild_variation to rebase onto the new base (preserving intervening edits), then compare_variations before calling apply_revision.",
            })
            .to_string());
        }

        let mut committed = self.commit_checked_project_replacement(
            format!("Accept take: {}", draft.binding.constraints.label),
            &expected_base_hash,
            expected_revision.or(draft.binding.base_revision),
            draft.binding.document_generation,
            &operation_id,
            &payload_digest,
            &draft.draft_project,
        )?;
        if let Some(obj) = committed.as_object_mut() {
            obj.insert("variation_id".into(), serde_json::json!(variation_id));
            obj.insert(
                "compared_render_id".into(),
                serde_json::json!(draft.compared_render_id),
            );
            obj.insert(
                "compared_base_render_id".into(),
                serde_json::json!(draft.compared_base_render_id),
            );
        }
        let reply = serde_json::to_string_pretty(&committed).map_err(|e| e.to_string())?;
        // Keep the formatted reply in offline ledger so idempotent retries return identical JSON.
        if self.store.live_socket.is_none() {
            if let Ok(mut ledger) = self.applied_op_ids.lock() {
                ledger.insert(operation_id, (payload_digest, reply.clone()));
            }
        }
        Ok(reply)
    }

    /// H5 · Rebuild an existing (e.g. stale) variation draft against the current
    /// open song, replaying its saved phrase transforms (or explicit override
    /// transforms) while preserving intervening edits on other tracks, and
    /// clearing `compared_render_id` so a fresh comparison is required before acceptance.
    pub fn rebuild_variation(
        &self,
        variation_id: String,
        transforms_override: Option<Vec<(String, daw_core::project::phrase::PhraseTransform)>>,
    ) -> Result<String, String> {
        let (doc_id, doc_gen, cur_rev, cur_proj, cur_hash) = self.current_document_snapshot()?;
        let mut store = self
            .variations
            .lock()
            .map_err(|_| "variation store lock poisoned".to_string())?;
        let existing = store
            .get(&variation_id)
            .cloned()
            .ok_or_else(|| format!("unknown variation '{variation_id}'"))?;

        let steps: Vec<(String, u32, u32, daw_core::project::phrase::PhraseTransform)> =
            match transforms_override {
                Some(override_steps) => override_steps
                    .into_iter()
                    .map(|(tid, tr)| (tid, existing.binding.start_bar, existing.binding.end_bar, tr))
                    .collect(),
                None => existing.applied_transforms.clone(),
            };
        let mut rebuilt = cur_proj.clone();
        let mut isolated_patterns = Vec::new();
        for (track_id, sb, eb, transform) in &steps {
            let outcome = daw_core::project::phrase::isolate_and_transform_phrase(
                &rebuilt,
                track_id,
                *sb,
                *eb,
                &existing.binding.constraints.protected_track_ids,
                existing.binding.constraints.preserve_outside_range,
                transform,
            )
            .map_err(|e| format!("rebuild failed on track '{track_id}': {e}"))?;
            rebuilt = outcome.project;
            isolated_patterns.retain(|(t, _)| t != track_id);
            isolated_patterns.push((track_id.clone(), outcome.isolated_pattern_id));
        }

        let new_draft_hash =
            daw_core::project::format::project_revision(&rebuilt).map_err(|e| e.to_string())?;
        let conflict_changes = crate::diff::diff_projects(&existing.base_project, &cur_proj);

        let draft = store.get_mut(&variation_id).expect("verified exists");
        draft.binding.document_id = doc_id;
        draft.binding.document_generation = doc_gen;
        draft.binding.base_revision = cur_rev;
        draft.binding.base_hash = cur_hash.clone();
        draft.base_project = std::sync::Arc::new(cur_proj);
        draft.draft_project = rebuilt;
        draft.draft_hash = new_draft_hash.clone();
        draft.isolated_patterns = isolated_patterns;
        draft.applied_transforms = steps;
        // Mandatory H5 rule: fresh comparison is required after rebuild before acceptance.
        draft.compared_render_id = None;
        draft.compared_base_render_id = None;

        let payload = serde_json::json!({
            "variation_id": variation_id,
            "status": "rebuilt",
            "new_base_hash": cur_hash,
            "new_base_revision": cur_rev,
            "new_draft_hash": new_draft_hash,
            "comparison_cleared": true,
            "base_changes_incorporated": conflict_changes,
            "next_action": "Run compare_variations on the rebuilt draft before calling apply_revision.",
        });
        serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
    }

    // ── H6: Durable Named Versions ───────────────────────────────────────────

    /// The open song as saved versions see it, read in one step.
    fn version_song(&self) -> Result<VersionSong, String> {
        if self.store.live_socket.is_some() {
            let state = self.store.inspect_live()?;
            return Ok(VersionSong {
                dir: state.project_directory.unwrap_or_else(|| std::path::PathBuf::from(".")),
                file: state.project_file,
                generation: state.document_generation,
                project: state.project,
            });
        }
        Ok(VersionSong {
            dir: self.project_base_dir()?,
            file: self.store.path.file_name().map(|n| n.to_string_lossy().into_owned()),
            generation: None,
            project: self.store.load()?,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_version(
        &self,
        id: Option<String>,
        name: String,
        notes: String,
        parent_id: Option<String>,
        source_range: Option<[u32; 2]>,
        variation_id: Option<String>,
    ) -> Result<String, String> {
        let song = self.version_song()?;
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        let ver_id = id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("ver-{}", daw_io::session::operation_id()));

        let (project, eff_range) = if let Some(vid) = variation_id {
            let store = self
                .variations
                .lock()
                .map_err(|_| "variation store lock poisoned".to_string())?;
            let draft = store
                .get(&vid)
                .ok_or_else(|| format!("unknown variation '{vid}'"))?;
            if draft.binding.document_generation != song.generation {
                return Err(format!("variation '{vid}' was made for a song that is no longer open"));
            }
            (
                draft.draft_project.clone(),
                source_range.or(Some([draft.binding.start_bar, draft.binding.end_bar])),
            )
        } else {
            (song.project, source_range)
        };

        let manifest = daw_core::project::format::save_named_version(
            &song.dir,
            &cwd,
            &project,
            &ver_id,
            &name,
            &notes,
            parent_id.as_deref(),
            eff_range,
            song.file.as_deref(),
        )
        .map_err(|e| e.to_string())?;
        serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())
    }

    pub fn list_versions(&self) -> Result<String, String> {
        let song = self.version_song()?;
        let (versions, errors) = daw_core::project::format::list_named_versions_for_project(
            &song.dir,
            song.file.as_deref(),
        )
        .map_err(|e| e.to_string())?;
        let payload = serde_json::json!({
            "versions": versions,
            "errors": errors,
        });
        serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
    }

    /// H6 · Read-only preview of a durable named version without mutating the open song.
    pub fn preview_version(&self, id: String) -> Result<String, String> {
        let song = self.version_song()?;
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        let loaded = daw_core::project::format::load_project_version(&song.dir, &cwd, &id, song.file.as_deref())
            .map_err(|e| e.to_string())?;
        let diff_vs_current = crate::diff::diff_projects(&song.project, &loaded.project);
        let payload = serde_json::json!({
            "manifest": loaded.manifest,
            "parent_missing": loaded.parent_missing,
            "missing_assets": loaded.missing_assets,
            "changed_assets": loaded.changed_assets,
            "warnings": loaded.warnings,
            "diff_from_current": diff_vs_current,
            "song_modified": false,
        });
        serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
    }

    /// H6 · Restore a durable named version as ONE checked undoable edit,
    /// preserving the current song untouched on any load, hash, or revision failure.
    pub fn restore_version(
        &self,
        id: String,
        expected_base_hash: String,
        expected_revision: Option<u64>,
        operation_id: String,
    ) -> Result<String, String> {
        let song = self.version_song()?;
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        let loaded = daw_core::project::format::load_project_version(&song.dir, &cwd, &id, song.file.as_deref())
            .map_err(|e| {
                serde_json::json!({
                    "error_code": "version_load_failed",
                    "message": e.to_string(),
                    "current_song_preserved": true,
                })
                .to_string()
            })?;
        let payload_digest = daw_core::project::format::digest(
            format!("restore:{id}:{expected_base_hash}:{}", loaded.manifest.project_hash).as_bytes(),
        );
        let mut committed = self.commit_checked_project_replacement(
            format!("Restore version: {}", loaded.manifest.name),
            &expected_base_hash,
            expected_revision,
            song.generation,
            &operation_id,
            &payload_digest,
            &loaded.project,
        )?;
        if let Some(obj) = committed.as_object_mut() {
            obj.insert("restored_version_id".into(), serde_json::json!(id));
            obj.insert("restored_version_name".into(), serde_json::json!(loaded.manifest.name));
            obj.insert("parent_missing".into(), serde_json::json!(loaded.parent_missing));
            obj.insert("missing_assets".into(), serde_json::json!(loaded.missing_assets));
            obj.insert("changed_assets".into(), serde_json::json!(loaded.changed_assets));
            obj.insert("warnings".into(), serde_json::json!(loaded.warnings));
        }
        serde_json::to_string_pretty(&committed).map_err(|e| e.to_string())
    }

    // ── H7: Combine parts of two variation drafts ────────────────────────────

    pub fn combine_variations(
        &self,
        id: Option<String>,
        label: String,
        slices: Vec<daw_core::project::phrase::CombineSlice>,
    ) -> Result<String, String> {
        let (doc_id, doc_gen, rev, _cur_proj, cur_hash) = self.current_document_snapshot()?;
        let new_id = id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("var-comb-{}", daw_io::session::operation_id()));

        let mut store = self
            .variations
            .lock()
            .map_err(|_| "variation store lock poisoned".to_string())?;
        if store.get(&new_id).is_some() {
            return Err(format!("variation '{new_id}' already exists"));
        }
        if slices.is_empty() {
            return Err("combine_variations requires at least one slice".into());
        }

        // Resolve source drafts and verify they exist and aren't stale.
        let mut source_drafts = Vec::with_capacity(slices.len());
        for s in &slices {
            let d = store
                .get(&s.variation_id)
                .ok_or_else(|| format!("unknown source variation '{}'", s.variation_id))?;
            if d.is_stale(&doc_id, doc_gen, rev, &cur_hash) {
                return Err(format!(
                    "source variation '{}' is stale against the current song; rebuild first",
                    s.variation_id
                ));
            }
            source_drafts.push(d.clone());
        }

        let base_arc = std::sync::Arc::clone(&source_drafts[0].base_project);
        let pairs: Vec<_> = source_drafts.iter().zip(slices.iter()).collect();
        let outcome = daw_core::project::phrase::combine_variation_slices(&base_arc, &pairs)
            .map_err(|e| e.to_string())?;
        let draft_hash = daw_core::project::format::project_revision(&outcome.project)
            .map_err(|e| e.to_string())?;
        let base_hash = source_drafts[0].binding.base_hash.clone();

        let new_draft = daw_core::session::VariationDraft {
            id: new_id.clone(),
            binding: daw_core::session::VariationBinding {
                document_id: doc_id,
                document_generation: doc_gen,
                base_revision: rev,
                base_hash: base_hash.clone(),
                track_ids: outcome.track_ids.clone(),
                clip_refs: Vec::new(),
                start_bar: outcome.start_bar,
                end_bar: outcome.end_bar,
                constraints: daw_core::session::VariationConstraints {
                    label: label.clone(),
                    prompt: format!("Combined from {:?}", outcome.source_draft_ids),
                    protected_track_ids: outcome.protected_track_ids.clone(),
                    preserve_outside_range: true,
                },
            },
            base_project: base_arc,
            draft_project: outcome.project,
            draft_hash: draft_hash.clone(),
            isolated_patterns: outcome.isolated_patterns,
            compared_render_id: None,
            compared_base_render_id: None,
            source_draft_ids: outcome.source_draft_ids.clone(),
            applied_transforms: outcome.applied_transforms,
        };
        store.insert_draft(new_draft).map_err(|e| e.to_string())?;

        let payload = serde_json::json!({
            "variation_id": new_id,
            "label": label,
            "base_hash": base_hash,
            "draft_hash": draft_hash,
            "range": [outcome.start_bar, outcome.end_bar],
            "track_ids": outcome.track_ids,
            "protected_track_ids": outcome.protected_track_ids,
            "source_draft_ids": outcome.source_draft_ids,
            "sources_preserved": true,
        });
        serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
    }

    // ── SR4: Opt-in live Studio Room cue claim/return/list/cancel ────────────

    pub fn claim_cue(
        &self,
        client_id: String,
        cue_id: Option<String>,
    ) -> Result<String, String> {
        self.claim_cue_with_options(client_id, cue_id, false)
    }

    pub fn claim_cue_with_options(
        &self,
        client_id: String,
        cue_id: Option<String>,
        compact: bool,
    ) -> Result<String, String> {
        if self.store.live_socket.is_none() {
            return Err("claim_cue requires live mode (run daw-mcp --live or --session <socket>)".into());
        }
        let resp = self.store.live_request(daw_core::session::Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: daw_io::session::operation_id(),
            expected_revision: None,
            expected_document_generation: self.store.bound_document_generation(),
            command: daw_core::session::Command::ClaimCue { client_id, cue_id },
        })?;
        if let Some(err) = resp.error {
            return Err(format!("{}: {}", err.code, err.message));
        }
        if compact {
            return Ok(serde_json::json!({
                "claimed_cue":resp.claimed_cue, "revision":resp.revision,
                "document_generation":resp.document_generation,
            }).to_string());
        }
        serde_json::to_string_pretty(&serde_json::json!({
            "claimed_cue": resp.claimed_cue,
            "revision": resp.revision,
            "document_generation": resp.document_generation,
            "cues": resp.cues,
        }))
        .map_err(|e| e.to_string())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn return_cue_draft(
        &self,
        reply_id: String,
        cue_id: String,
        client_id: String,
        actor: String,
        label: String,
        base_revision: u64,
        base_hash: String,
        edits: Vec<BatchEditArg>,
        diff_summary: Vec<String>,
        compared_render_id: Option<String>,
        compared_base_render_id: Option<String>,
    ) -> Result<String, String> {
        self.return_cue_draft_with_part(None, reply_id, cue_id, client_id, actor, label,
            base_revision, base_hash, edits, diff_summary, compared_render_id, compared_base_render_id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn return_cue_draft_with_part(
        &self,
        part: Option<daw_core::composition::Part>,
        reply_id: String,
        cue_id: String,
        client_id: String,
        actor: String,
        label: String,
        base_revision: u64,
        base_hash: String,
        edits: Vec<BatchEditArg>,
        diff_summary: Vec<String>,
        compared_render_id: Option<String>,
        compared_base_render_id: Option<String>,
    ) -> Result<String, String> {
        if self.store.live_socket.is_none() {
            return Err("return_cue_draft requires live mode".into());
        }
        let compact = part.is_some();
        let core_edits = match part {
            Some(_) if !edits.is_empty() => return Err("send either part or edits".into()),
            Some(part) => vec![daw_core::session::Edit::CuePart { part: Box::new(part) }],
            None => edits.into_iter().map(BatchEditArg::into_core_edit).collect::<Result<_, _>>()?,
        };
        let resp = self.store.live_request(daw_core::session::Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: daw_io::session::operation_id(),
            expected_revision: None,
            expected_document_generation: self.store.bound_document_generation(),
            command: daw_core::session::Command::ReturnCueDraft {
                reply_id: reply_id.clone(),
                cue_id: cue_id.clone(),
                client_id,
                actor,
                label,
                base_revision,
                base_hash,
                edits: core_edits,
                diff_summary,
                compared_render_id,
                compared_base_render_id,
            },
        })?;
        if let Some(err) = resp.error {
            return Err(format!("{}: {}", err.code, err.message));
        }
        if compact {
            return Ok(serde_json::json!({
                "status":"returned", "cue_id":cue_id, "reply_id":reply_id, "revision":resp.revision,
            }).to_string());
        }
        serde_json::to_string_pretty(&serde_json::json!({
            "status": "returned",
            "cue_id": cue_id,
            "reply_id": reply_id,
            "revision": resp.revision,
            "cues": resp.cues,
        }))
        .map_err(|e| e.to_string())
    }

    pub fn list_cues(&self) -> Result<String, String> {
        if self.store.live_socket.is_none() {
            return Err("list_cues requires live mode".into());
        }
        let resp = self.store.live_request(daw_core::session::Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: daw_io::session::operation_id(),
            expected_revision: None,
            expected_document_generation: None,
            command: daw_core::session::Command::ListCues,
        })?;
        if let Some(err) = resp.error {
            return Err(format!("{}: {}", err.code, err.message));
        }
        serde_json::to_string_pretty(&serde_json::json!({
            "revision": resp.revision,
            "document_generation": resp.document_generation,
            "cues": resp.cues,
            "shared_history": resp.shared_history,
        }))
        .map_err(|e| e.to_string())
    }

    pub fn cancel_cue(&self, cue_id: String) -> Result<String, String> {
        if self.store.live_socket.is_none() {
            return Err("cancel_cue requires live mode".into());
        }
        let resp = self.store.live_request(daw_core::session::Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: daw_io::session::operation_id(),
            expected_revision: None,
            expected_document_generation: self.store.bound_document_generation(),
            command: daw_core::session::Command::CancelCue {
                cue_id: cue_id.clone(),
            },
        })?;
        if let Some(err) = resp.error {
            return Err(format!("{}: {}", err.code, err.message));
        }
        serde_json::to_string_pretty(&serde_json::json!({
            "status": "cancelled",
            "cue_id": cue_id,
            "cues": resp.cues,
        }))
        .map_err(|e| e.to_string())
    }

    // ── I2 / I3 / I4 / SR6 / SR7 / SR8 (0.2.8) ───────────────────────────────

    pub fn set_sections(
        &self,
        sections: Vec<daw_core::project::SectionMarker>,
    ) -> Result<String, String> {
        let count = sections.len();
        if self.store.live_socket.is_some() {
            let committed = self.store.commit_live_edits(
                format!("set {count} section(s)"),
                vec![daw_core::session::Edit::SetSections { sections }],
                |_| count,
            )?;
            return Ok(self.format_commit_summary(
                format!("sections updated ({count})"),
                &committed,
            ));
        }
        let committed = self.store.commit(format!("set {count} section(s)"), |p| {
            p.sections = sections;
            Ok(count)
        })?;
        Ok(self.format_commit_summary(format!("sections updated ({count})"), &committed))
    }

    pub fn set_chords(&self, chords: Vec<daw_core::project::ChordChange>) -> Result<String, String> {
        let count = chords.len();
        if self.store.live_socket.is_some() {
            let committed = self.store.commit_live_edits(
                format!("set {count} chord(s)"),
                vec![daw_core::session::Edit::SetChords { chords }],
                |_| count,
            )?;
            return Ok(self.format_commit_summary(
                format!("chords updated ({count})"),
                &committed,
            ));
        }
        let committed = self.store.commit(format!("set {count} chord(s)"), |p| {
            p.chords = chords;
            Ok(count)
        })?;
        Ok(self.format_commit_summary(format!("chords updated ({count})"), &committed))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compare_to_reference(
        &self,
        reference_path: String,
        reference_offset_sec: f64,
        start_bar: u32,
        end_bar: u32,
        brief: Option<String>,
        write_previews: bool,
    ) -> Result<String, String> {
        let project = self.store.load()?;
        let base_dir = self.project_base_dir()?;
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        let report = crate::reference::compare_to_reference(
            &project,
            &self.sf2_path,
            &base_dir,
            &cwd,
            &reference_path,
            reference_offset_sec,
            start_bar,
            end_bar,
            brief.as_deref(),
            write_previews,
        )
        .map_err(|e| e.to_string())?;
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
    }

    pub fn review_section(
        &self,
        start_bar: u32,
        end_bar: u32,
        lead_track_id: Option<String>,
        brief: Option<String>,
        include_render: bool,
    ) -> Result<String, String> {
        let project = self.store.load()?;
        let val = crate::reference::review_section(
            &project,
            &self.store.path,
            &self.sf2_path,
            start_bar,
            end_bar,
            lead_track_id.as_deref(),
            brief.as_deref(),
            include_render,
        )
        .map_err(|e| e.to_string())?;
        serde_json::to_string_pretty(&val).map_err(|e| e.to_string())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn coordinate_band_cue(
        &self,
        id: Option<String>,
        label: String,
        start_bar: u32,
        end_bar: u32,
        protected_track_ids: Vec<String>,
        protected_pickup_ticks: Option<(String, u32, u32)>,
        proposals: Vec<crate::ensemble::BandPlayerProposal>,
    ) -> Result<String, String> {
        let (doc_id, doc_gen, rev, cur_proj, cur_hash) = self.current_document_snapshot()?;
        let (candidate, mut report) = crate::ensemble::coordinate_band_cue_project(
            &cur_proj,
            &self.store.path,
            start_bar,
            end_bar,
            &protected_track_ids,
            protected_pickup_ticks,
            &proposals,
        )
        .map_err(|e| e.to_string())?;
        let var_id = id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("band-{}", daw_io::session::operation_id()));
        let draft = daw_core::session::VariationDraft {
            id: var_id.clone(),
            binding: daw_core::session::VariationBinding {
                document_id: doc_id,
                document_generation: doc_gen,
                base_revision: rev,
                base_hash: cur_hash,
                track_ids: proposals.iter().map(|p| p.track_id.clone()).collect(),
                clip_refs: Vec::new(),
                start_bar,
                end_bar,
                constraints: daw_core::session::VariationConstraints {
                    label,
                    prompt: "coordinated band cue".into(),
                    protected_track_ids,
                    preserve_outside_range: true,
                },
            },
            base_project: std::sync::Arc::new(cur_proj),
            draft_project: candidate,
            draft_hash: report.draft_hash.clone(),
            isolated_patterns: Vec::new(),
            compared_render_id: None,
            compared_base_render_id: None,
            source_draft_ids: Vec::new(),
            applied_transforms: Vec::new(),
        };
        self.variations
            .lock()
            .map_err(|_| "variation store lock poisoned".to_string())?
            .insert_draft(draft)
            .map_err(|e| e.to_string())?;
        report.variation_id = var_id;
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
    }

    pub fn propose_producer_decision(
        &self,
        id: Option<String>,
        start_bar: u32,
        end_bar: u32,
        protected_track_ids: Vec<String>,
        decision: crate::ensemble::ProducerMove,
    ) -> Result<String, String> {
        let (doc_id, doc_gen, rev, cur_proj, cur_hash) = self.current_document_snapshot()?;
        let (candidate, mut report) = crate::ensemble::build_producer_decision(
            &cur_proj,
            start_bar,
            end_bar,
            &protected_track_ids,
            &decision,
        )
        .map_err(|e| e.to_string())?;
        if !report.left_alone {
            let var_id = id
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("prod-{}", daw_io::session::operation_id()));
            let draft = daw_core::session::VariationDraft {
                id: var_id.clone(),
                binding: daw_core::session::VariationBinding {
                    document_id: doc_id,
                    document_generation: doc_gen,
                    base_revision: rev,
                    base_hash: cur_hash,
                    track_ids: cur_proj.tracks.iter().map(|t| t.id.clone()).collect(),
                    clip_refs: Vec::new(),
                    start_bar,
                    end_bar,
                    constraints: daw_core::session::VariationConstraints {
                        label: "Producer decision".into(),
                        prompt: report.listening_question.clone(),
                        protected_track_ids,
                        preserve_outside_range: true,
                    },
                },
                base_project: std::sync::Arc::new(cur_proj),
                draft_project: candidate,
                draft_hash: report.draft_hash.clone(),
                isolated_patterns: Vec::new(),
                compared_render_id: None,
                compared_base_render_id: None,
                source_draft_ids: Vec::new(),
                applied_transforms: Vec::new(),
            };
            self.variations
                .lock()
                .map_err(|_| "variation store lock poisoned".to_string())?
                .insert_draft(draft)
                .map_err(|e| e.to_string())?;
            report.variation_id = Some(var_id);
        }
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
    }

    pub fn propose_mix_decision(
        &self,
        id: Option<String>,
        start_bar: u32,
        end_bar: u32,
        proposal: crate::ensemble::MixDecisionProposal,
    ) -> Result<String, String> {
        let (doc_id, doc_gen, rev, cur_proj, cur_hash) = self.current_document_snapshot()?;
        let base_dir = self.project_base_dir()?;
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        let (candidate, mut report) = crate::ensemble::build_mix_decision(
            &cur_proj,
            &self.sf2_path,
            &base_dir,
            &cwd,
            start_bar,
            end_bar,
            &proposal,
        )
        .map_err(|e| e.to_string())?;
        let var_id = id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("mix-{}", daw_io::session::operation_id()));
        let draft = daw_core::session::VariationDraft {
            id: var_id.clone(),
            binding: daw_core::session::VariationBinding {
                document_id: doc_id,
                document_generation: doc_gen,
                base_revision: rev,
                base_hash: cur_hash,
                track_ids: vec![proposal.track_id.clone()],
                clip_refs: Vec::new(),
                start_bar,
                end_bar,
                constraints: daw_core::session::VariationConstraints {
                    label: format!("Mix decision ({})", proposal.track_id),
                    prompt: report.listening_question.clone(),
                    protected_track_ids: Vec::new(),
                    preserve_outside_range: true,
                },
            },
            base_project: std::sync::Arc::new(cur_proj),
            draft_project: candidate,
            draft_hash: report.draft_hash.clone(),
            isolated_patterns: Vec::new(),
            compared_render_id: None,
            compared_base_render_id: None,
            source_draft_ids: Vec::new(),
            applied_transforms: Vec::new(),
        };
        self.variations
            .lock()
            .map_err(|_| "variation store lock poisoned".to_string())?
            .insert_draft(draft)
            .map_err(|e| e.to_string())?;
        report.variation_id = Some(var_id);
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
    }

    // ── J1 / J2 / J3 / SR9 (0.2.9) Musical preferences ───────────────────────

    #[allow(clippy::too_many_arguments)]
    pub fn record_preference_choice(
        &self,
        choice_id: Option<String>,
        role: String,
        passage_bars: [u32; 2],
        question: String,
        render_a_id: String,
        render_b_id: String,
        outcome: crate::preferences::ChoiceOutcome,
        listener_words: String,
        opt_in: bool,
    ) -> Result<String, String> {
        let base_dir = self.project_base_dir()?;
        let (project, song_key) = self.song_with_key()?;
        let cid = choice_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("pref-{}", daw_io::session::operation_id()));
        let saved = crate::preferences::record_explicit_choice(
            &base_dir,
            &cid,
            &song_key,
            &project.project.name,
            &role,
            passage_bars,
            &question,
            &render_a_id,
            &render_b_id,
            outcome,
            &listener_words,
            opt_in,
        )
        .map_err(|e| e.to_string())?;
        serde_json::to_string_pretty(&serde_json::json!({
            "recorded": saved.is_some(),
            "entry": saved,
        }))
        .map_err(|e| e.to_string())
    }

    pub fn inspect_preferences(&self) -> Result<String, String> {
        let base_dir = self.project_base_dir()?;
        let priv_dir = crate::preferences::default_private_profile_dir();
        let (_, song_key) = self.song_with_key()?;
        let val = crate::preferences::inspect_preferences(&base_dir, &priv_dir, &song_key)
            .map_err(|e| e.to_string())?;
        serde_json::to_string_pretty(&val).map_err(|e| e.to_string())
    }

    pub fn edit_preference(&self, choice_id: String, new_summary: String) -> Result<String, String> {
        let base_dir = self.project_base_dir()?;
        let priv_dir = crate::preferences::default_private_profile_dir();
        let (_, song_key) = self.song_with_key()?;
        let updated = crate::preferences::edit_preference(
            &base_dir,
            &priv_dir,
            &song_key,
            &choice_id,
            &new_summary,
        )
        .map_err(|e| e.to_string())?;
        serde_json::to_string_pretty(&updated).map_err(|e| e.to_string())
    }

    pub fn promote_preference(
        &self,
        choice_id: String,
        target_scope: crate::preferences::PreferenceScope,
    ) -> Result<String, String> {
        let base_dir = self.project_base_dir()?;
        let priv_dir = crate::preferences::default_private_profile_dir();
        let (_, song_key) = self.song_with_key()?;
        let promoted = crate::preferences::promote_preference(
            &base_dir,
            &priv_dir,
            &song_key,
            &choice_id,
            target_scope,
        )
        .map_err(|e| e.to_string())?;
        serde_json::to_string_pretty(&promoted).map_err(|e| e.to_string())
    }

    pub fn forget_preference(&self, choice_id: String) -> Result<String, String> {
        let base_dir = self.project_base_dir()?;
        let priv_dir = crate::preferences::default_private_profile_dir();
        let (_, song_key) = self.song_with_key()?;
        let removed = crate::preferences::forget_preference(
            &base_dir,
            &priv_dir,
            &song_key,
            &choice_id,
        )
        .map_err(|e| e.to_string())?;
        serde_json::to_string_pretty(&serde_json::json!({
            "forgotten": true,
            "removed_existing": removed,
            "choice_id": choice_id,
        }))
        .map_err(|e| e.to_string())
    }

    pub fn get_preferences(
        &self,
        mut query: crate::preferences::PreferenceQuery,
    ) -> Result<String, String> {
        let base_dir = self.project_base_dir()?;
        let priv_dir = crate::preferences::default_private_profile_dir();
        query.song_key = self.song_with_key()?.1;
        let val = crate::preferences::get_preferences(&base_dir, &priv_dir, &query)
            .map_err(|e| e.to_string())?;
        serde_json::to_string_pretty(&val).map_err(|e| e.to_string())
    }

    // ── K5 / K7 / SR10 / SR11 (0.3.0) Groove, Transcription & Follow Me ─────

    pub fn extract_groove(
        &self,
        track_id: String,
        start_bar: u32,
        end_bar: u32,
        grid_steps_per_bar: u32,
    ) -> Result<String, String> {
        let project = self.store.load()?;
        let tpl = daw_core::project::phrase::extract_groove_template(
            &project,
            &track_id,
            start_bar,
            end_bar,
            grid_steps_per_bar,
        )
        .map_err(|e| e.to_string())?;
        serde_json::to_string_pretty(&tpl).map_err(|e| e.to_string())
    }

    pub fn transcribe_audio_clip(
        &self,
        audio_track_id: String,
        clip_index: Option<usize>,
        sample_rate: Option<u32>,
        materialize_name: Option<String>,
    ) -> Result<String, String> {
        // One snapshot for the notes and the draft, so an edit meanwhile cannot mix songs.
        let (doc_id, doc_gen, rev, project, cur_hash) = self.current_document_snapshot()?;
        let clip = crate::ensemble::select_take(&project, &audio_track_id, clip_index)
            .map_err(|e| e.to_string())?;
        let base_dir = self.project_base_dir()?;
        let p = std::path::Path::new(&clip.path);
        let resolved = if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_dir.join(p)
        };
        let opts = daw_core::audio::transcribe::TranscribeOptions {
            base_bpm: project.project.bpm,
            tempo_changes: project.tempo_changes.clone(),
            ..Default::default()
        };
        let result = daw_core::audio::transcribe::transcribe_audio_clip(
            clip,
            &resolved,
            sample_rate.unwrap_or(44_100),
            &opts,
            None,
        )
        .map_err(|e| e.to_string())?;

        let mut created_track: Option<(String, String)> = None;
        if let Some(name) = materialize_name.filter(|s| !s.trim().is_empty()) {
            let mut next = project.clone();
            let pair = daw_core::audio::transcribe::materialize_transcribed_midi(
                &mut next, &name, &result,
            )
            .map_err(|e| e.to_string())?;
            let draft_id = format!("transcribe-{}", daw_io::session::operation_id());
            let draft_hash = daw_core::project::format::project_revision(&next)
                .map_err(|e| e.to_string())?;
            let draft = daw_core::session::VariationDraft {
                id: draft_id,
                binding: daw_core::session::VariationBinding {
                    document_id: doc_id,
                    document_generation: doc_gen,
                    base_revision: rev,
                    base_hash: cur_hash,
                    track_ids: vec![pair.0.clone()],
                    clip_refs: Vec::new(),
                    start_bar: 0,
                    end_bar: next.song_bars().max(1),
                    constraints: daw_core::session::VariationConstraints {
                        label: name,
                        prompt: "K7 audio transcription draft".into(),
                        protected_track_ids: vec![audio_track_id],
                        preserve_outside_range: true,
                    },
                },
                base_project: std::sync::Arc::new(project),
                draft_project: next,
                draft_hash,
                isolated_patterns: Vec::new(),
                compared_render_id: None,
                compared_base_render_id: None,
                source_draft_ids: Vec::new(),
                applied_transforms: Vec::new(),
            };
            self.variations
                .lock()
                .map_err(|e| e.to_string())?
                .insert_draft(draft)
                .map_err(|e| e.to_string())?;
            created_track = Some(pair);
        }

        serde_json::to_string_pretty(&serde_json::json!({
            "transcription": result,
            "materialized_draft_track": created_track,
        }))
        .map_err(|e| e.to_string())
    }

    pub fn follow_midi_pass(
        &self,
        id: Option<String>,
        req: crate::ensemble::FollowMidiRequest,
    ) -> Result<String, String> {
        let (doc_id, doc_gen, rev, base, base_hash) = self.current_document_snapshot()?;
        let (candidate, report) =
            crate::ensemble::follow_midi_pass_project(&base, &req).map_err(|e| e.to_string())?;
        let draft_id = id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("follow-midi-{}", daw_io::session::operation_id()));
        let draft_hash = daw_core::project::format::project_revision(&candidate)
            .map_err(|e| e.to_string())?;
        let mut protected = req.protected_track_ids.clone();
        if !protected.contains(&req.guide_track_id) {
            protected.push(req.guide_track_id.clone());
        }
        let draft = daw_core::session::VariationDraft {
            id: draft_id.clone(),
            binding: daw_core::session::VariationBinding {
                document_id: doc_id,
                document_generation: doc_gen,
                base_revision: rev,
                base_hash,
                track_ids: vec![req.target_track_id.clone()],
                clip_refs: Vec::new(),
                start_bar: req.start_bar,
                end_bar: req.end_bar,
                constraints: daw_core::session::VariationConstraints {
                    label: format!("Follow {} ({:?})", req.guide_track_id, req.mode),
                    prompt: "SR10 MIDI follower draft".into(),
                    protected_track_ids: protected,
                    preserve_outside_range: true,
                },
            },
            base_project: std::sync::Arc::new(base),
            draft_project: candidate,
            draft_hash,
            isolated_patterns: Vec::new(),
            compared_render_id: None,
            compared_base_render_id: None,
            source_draft_ids: Vec::new(),
            applied_transforms: Vec::new(),
        };
        self.variations
            .lock()
            .map_err(|e| e.to_string())?
            .insert_draft(draft)
            .map_err(|e| e.to_string())?;
        serde_json::to_string_pretty(&serde_json::json!({
            "variation_id": draft_id,
            "report": report,
        }))
        .map_err(|e| e.to_string())
    }

    pub fn follow_audio_take(
        &self,
        id: Option<String>,
        req: crate::ensemble::FollowAudioRequest,
    ) -> Result<String, String> {
        let (doc_id, doc_gen, rev, base, base_hash) = self.current_document_snapshot()?;
        let base_dir = self.project_base_dir()?;
        let (candidate, report) =
            crate::ensemble::follow_audio_take_project(&base, &base_dir, &req)
                .map_err(|e| e.to_string())?;
        let draft_id = id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("follow-audio-{}", daw_io::session::operation_id()));
        let draft_hash = daw_core::project::format::project_revision(&candidate)
            .map_err(|e| e.to_string())?;
        let mut protected = req.protected_track_ids.clone();
        if !protected.contains(&req.audio_track_id) {
            protected.push(req.audio_track_id.clone());
        }
        let draft = daw_core::session::VariationDraft {
            id: draft_id.clone(),
            binding: daw_core::session::VariationBinding {
                document_id: doc_id,
                document_generation: doc_gen,
                base_revision: rev,
                base_hash,
                track_ids: vec![req.target_track_id.clone()],
                clip_refs: Vec::new(),
                start_bar: req.start_bar,
                end_bar: req.end_bar,
                constraints: daw_core::session::VariationConstraints {
                    label: format!("Follow {} ({})", req.audio_track_id, report.mode_used),
                    prompt: "SR11 audio follower draft".into(),
                    protected_track_ids: protected,
                    preserve_outside_range: true,
                },
            },
            base_project: std::sync::Arc::new(base),
            draft_project: candidate,
            draft_hash,
            isolated_patterns: Vec::new(),
            compared_render_id: None,
            compared_base_render_id: None,
            source_draft_ids: Vec::new(),
            applied_transforms: Vec::new(),
        };
        self.variations
            .lock()
            .map_err(|e| e.to_string())?
            .insert_draft(draft)
            .map_err(|e| e.to_string())?;
        serde_json::to_string_pretty(&serde_json::json!({
            "variation_id": draft_id,
            "report": report,
        }))
        .map_err(|e| e.to_string())
    }

    // ── L1 / L2 / L3 / L5 / SR12 (0.3.1) Freeze & Sidechain ──

    pub fn freeze_track(&self, track_id: String, tail_sec: Option<f64>) -> Result<String, String> {
        let base_dir = self.project_base_dir()?;
        let project = self.store.load()?;
        let ctrl = daw_core::render_control::RenderControl::new(std::time::Duration::from_secs(60));
        let rendered = daw_core::audio::export::render_track_freeze_pre_fader(
            &project,
            &track_id,
            &self.sf2_path,
            &base_dir,
            tail_sec.unwrap_or(1.0),
            &ctrl,
        )
        .map_err(|e| e.to_string())?;
        let wav_path = daw_core::audio::export::freeze_wav_path(&base_dir, &track_id, &rendered.source_hash);
        let state = daw_core::audio::export::publish_freeze_render_atomic(&wav_path, &rendered)
            .map_err(|e| e.to_string())?;
        let state_clone = state.clone();
        let base_dir_clone = base_dir.clone();
        let tid_clone = track_id.clone();
        self.store.mutate(move |p| {
            daw_core::audio::export::freeze_track_checked(p, &tid_clone, state_clone.clone(), &base_dir_clone)
                .map(|()| format!("froze {tid_clone}"))
                .map_err(|e| e.to_string())
        })?;
        serde_json::to_string_pretty(&serde_json::json!({
            "frozen": true,
            "track_id": track_id,
            "freeze_state": state,
        }))
        .map_err(|e| e.to_string())
    }

    pub fn thaw_track(&self, track_id: String) -> Result<String, String> {
        let tid_clone = track_id.clone();
        let was_frozen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let wf = std::sync::Arc::clone(&was_frozen);
        self.store.mutate(move |p| {
            let thawed = daw_core::audio::export::thaw_track(p, &tid_clone).map_err(|e| e.to_string())?;
            wf.store(thawed, std::sync::atomic::Ordering::Relaxed);
            Ok(format!("thawed {tid_clone}"))
        })?;
        serde_json::to_string_pretty(&serde_json::json!({
            "thawed": true,
            "was_frozen": was_frozen.load(std::sync::atomic::Ordering::Relaxed),
            "track_id": track_id,
        }))
        .map_err(|e| e.to_string())
    }

    pub fn set_track_sidechain(
        &self,
        track_id: String,
        source_track_id: Option<String>,
    ) -> Result<String, String> {
        let tid = track_id.clone();
        let src = source_track_id.clone();
        self.store.mutate(move |p| {
            p.set_track_sidechain(&tid, src.clone())
                .map(|()| format!("sidechain updated for {tid}"))
        })?;
        serde_json::to_string_pretty(&serde_json::json!({
            "track_id": track_id,
            "sidechain_source": source_track_id,
        }))
        .map_err(|e| e.to_string())
    }

    /// renderer needs them: relative to the project file, falling back to
    /// the working directory for older repo-relative assets. Every tool that
    /// renders must go through this, not the raw stored project.
    pub(crate) fn runtime_project(&self, p: &Project) -> Result<Project, String> {
        let base = self.store.path.parent().unwrap_or(std::path::Path::new("."));
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        Ok(daw_core::project::format::resolve_assets(p, base, &cwd))
    }

    pub(crate) fn format_commit_summary<T>(
        &self,
        head: String,
        commit: &crate::store::CommitResult<T>,
    ) -> String {
        let live = match (commit.revision, commit.engine_status.as_deref()) {
            (Some(revision), Some(status)) => {
                format!("\nSession revision {revision} · engine {status}")
            }
            _ => String::new(),
        };
        format!("{head}{live}\n\n{}", summary(&commit.project))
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
        let p = if self.store.live_socket.is_some() {
            self.store.inspect_live_and_bind()?.project
        } else {
            self.store.load()?
        };
        Ok(summary(&p))
    }

    pub fn inspect_context(&self, filter: crate::context::ContextFilter) -> Result<String, String> {
        let ctx = if self.store.live_socket.is_some() {
            let state = self.store.inspect_live_and_bind()?;
            crate::context::build_context(&state.project, &self.store.path, Some(&state), &filter)?
        } else {
            let p = self.store.load()?;
            crate::context::build_context(&p, &self.store.path, None, &filter)?
        };
        serde_json::to_string(&ctx).map_err(|e| e.to_string())
    }

    pub fn edit_batch(
        &self,
        label: String,
        expected_revision: u64,
        operation_id: String,
        preview: bool,
        edits: Vec<BatchEditArg>,
    ) -> Result<String, String> {
        if self.store.live_socket.is_none() {
            return Err("edit_batch requires live mode (run daw-mcp --live or --session <socket>)".into());
        }
        if edits.is_empty() || edits.len() > 256 {
            return Err("edit_batch requires 1–256 edits".into());
        }
        let mut changed = BatchChangedIds::default();
        let mut edited_patterns = Vec::new();
        let mut placed_clips = Vec::new();
        let mut core_edits = Vec::with_capacity(edits.len());

        let push_unique = |list: &mut Vec<String>, item: String| {
            if !list.iter().any(|x| x == &item) {
                list.push(item);
            }
        };

        for edit in edits {
            match edit {
                BatchEditArg::Tempo { bpm } => {
                    if !bpm.is_finite() {
                        return Err(format!("bpm must be finite, got {bpm}"));
                    }
                    changed.tempo = true;
                    core_edits.push(daw_core::session::Edit::Tempo { bpm });
                }
                BatchEditArg::Track { id, volume, pan, muted } => {
                    if let Some(v) = volume {
                        if !v.is_finite() {
                            return Err(format!("volume must be finite, got {v}"));
                        }
                    }
                    if let Some(v) = pan {
                        if !v.is_finite() {
                            return Err(format!("pan must be finite, got {v}"));
                        }
                    }
                    push_unique(&mut changed.track_ids, id.clone());
                    core_edits.push(daw_core::session::Edit::Track { id, volume, pan, muted });
                }
                BatchEditArg::AddPianoRoll { track_id, pattern_id, name, bars, notes } => {
                    push_unique(&mut changed.track_ids, track_id.clone());
                    push_unique(&mut changed.pattern_ids, pattern_id.clone());
                    core_edits.push(daw_core::session::Edit::AddPianoRoll {
                        track_id,
                        pattern_id,
                        name,
                        bars,
                        notes: notes
                            .into_iter()
                            .map(|n| Note { pitch: n.pitch, tick: n.tick, duration: n.duration, vel: n.vel })
                            .collect(),
                    });
                }
                BatchEditArg::SetNotes { pattern_id, notes } => {
                    push_unique(&mut changed.pattern_ids, pattern_id.clone());
                    push_unique(&mut edited_patterns, pattern_id.clone());
                    core_edits.push(daw_core::session::Edit::SetNotes {
                        pattern_id,
                        notes: notes
                            .into_iter()
                            .map(|n| Note { pitch: n.pitch, tick: n.tick, duration: n.duration, vel: n.vel })
                            .collect(),
                    });
                }
                BatchEditArg::PlaceClip { track_id, pattern_id, bar, offset_ticks, len_bars, gain } => {
                    push_unique(&mut changed.track_ids, track_id.clone());
                    push_unique(&mut changed.pattern_ids, pattern_id.clone());
                    let pos = if offset_ticks == 0 {
                        format!("{track_id}@{bar}")
                    } else {
                        format!("{track_id}@{bar}+{offset_ticks}t")
                    };
                    push_unique(&mut changed.clip_positions, pos);
                    placed_clips.push((track_id.clone(), bar, offset_ticks));
                    core_edits.push(daw_core::session::Edit::PlaceClip {
                        track_id,
                        pattern_id,
                        bar,
                        offset_ticks,
                        len_bars,
                        gain,
                    });
                }
                BatchEditArg::RemoveClip { track_id, bar, offset_ticks } => {
                    push_unique(&mut changed.track_ids, track_id.clone());
                    let pos = if offset_ticks == 0 {
                        format!("{track_id}@{bar}")
                    } else {
                        format!("{track_id}@{bar}+{offset_ticks}t")
                    };
                    push_unique(&mut changed.clip_positions, pos);
                    core_edits.push(daw_core::session::Edit::RemoveClip { track_id, bar, offset_ticks });
                }
            }
        }

        let command = if preview {
            daw_core::session::Command::Preview { label, edits: core_edits }
        } else {
            daw_core::session::Command::Batch { label, edits: core_edits }
        };
        let req = daw_core::session::Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: operation_id.clone(),
            expected_revision: Some(expected_revision),
            expected_document_generation: self.store.bound_document_generation(),
            command,
        };
        let resp = self.store.live_request(req)?;
        if let Some(err) = resp.error {
            let next_action = match err.code.as_str() {
                "revision_conflict" => format!(
                    "The project changed (current revision {}); call inspect_context or session_state before retrying with a new operation_id.",
                    resp.revision
                ),
                "document_changed" => "The open document changed; call inspect_context or session_state before editing.".into(),
                "operation_id_reused" => "This operation_id was already used for another request (such as a preview); retry with a fresh operation_id.".into(),
                "resources_require_pause" => "Pause live playback before applying edits that load instruments or audio assets.".into(),
                _ => "All edits in the batch were rolled back; fix the invalid edit and retry with a fresh operation_id.".into(),
            };
            let report = EditBatchReport {
                status: "rejected",
                operation_id,
                revision: resp.revision,
                applied_revision: resp.applied_revision,
                project_hash: resp.project_hash,
                engine_status: resp.engine_status,
                loading_audio_resources: resp.loading_audio_resources,
                document_generation: resp.document_generation,
                changed: BatchChangedIds::default(),
                warnings: vec![],
                error_code: Some(err.code),
                error_message: Some(err.message),
                next_action,
            };
            return Err(serde_json::to_string(&report).map_err(|e| e.to_string())?);
        }

        // Compute pattern-reuse and clip-overlap warnings from the resulting project snapshot.
        let target_project = resp.preview.as_ref().unwrap_or(&resp.project);
        let mut warnings = Vec::new();
        for pid in &edited_patterns {
            let clips: Vec<&str> = target_project
                .arrangement
                .iter()
                .filter(|s| &s.pattern == pid)
                .map(|s| s.track.as_str())
                .collect();
            let mut tracks: Vec<&str> = Vec::new();
            for t in &clips {
                if !tracks.contains(t) {
                    tracks.push(t);
                }
            }
            if clips.len() > 1 || tracks.len() > 1 {
                warnings.push(format!(
                    "pattern '{pid}' is reused in {} arrangement clips (tracks: {}); editing it changes every placement",
                    clips.len(),
                    tracks.join(", ")
                ));
            }
        }
        for (tid, bar, offset) in &placed_clips {
            if let Ok(Some(slot_idx)) = target_project.find_exact_clip(tid, *bar, *offset) {
                for w in target_project.clip_overlap_warnings(slot_idx) {
                    if !warnings.contains(&w) {
                        warnings.push(w);
                    }
                }
            }
        }

        let (status, next_action) = if preview {
            (
                "previewed",
                format!(
                    "Review changed IDs and warnings, then call edit_batch with preview=false, expected_revision={}, and a fresh commit operation_id.",
                    resp.revision
                ),
            )
        } else if resp.engine_status == "pending" {
            (
                "committed",
                format!(
                    "Edit committed as one undo step; check inspect_context or session_state until applied_revision reaches {} before claiming playback.",
                    resp.revision
                ),
            )
        } else {
            (
                "committed",
                "Edit applied as one undo step; use inspect_context or start_listen to verify.".into(),
            )
        };

        let report = EditBatchReport {
            status,
            operation_id,
            revision: resp.revision,
            applied_revision: resp.applied_revision,
            project_hash: resp.project_hash,
            engine_status: resp.engine_status,
            loading_audio_resources: resp.loading_audio_resources,
            document_generation: resp.document_generation,
            changed,
            warnings,
            error_code: None,
            error_message: None,
            next_action,
        };
        serde_json::to_string(&report).map_err(|e| e.to_string())
    }

    pub fn get_project(&self) -> Result<String, String> {
        let p = if self.store.live_socket.is_some() {
            self.store.inspect_live_and_bind()?.project
        } else {
            self.store.load()?
        };
        serde_json::to_string_pretty(&p).map_err(|e| e.to_string())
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
        let volume = match volume {
            Some(v) if !v.is_finite() => return Err(format!("volume must be finite, got {v}")),
            Some(v) => Some(v.clamp(0.0, 2.0)), // 1.0 = unity, up to +6 dB boost
            None => None,
        };
        let pan = match pan {
            Some(v) if !v.is_finite() => return Err(format!("pan must be finite, got {v}")),
            Some(v) => Some(v.clamp(-1.0, 1.0)),
            None => None,
        };
        let mix_only = name.is_none() && preset.is_none() && soundfont.is_none() && tuning_cents.is_none();
        let commit = if self.store.live_socket.is_some() && mix_only {
            self.store.commit_live_edits(
                format!("updated {track_id}"),
                vec![daw_core::session::Edit::Track {
                    id: track_id.clone(),
                    volume,
                    pan,
                    muted,
                }],
                |_| (),
            )?
        } else {
            self.store.commit(format!("updated {track_id}"), |p| {
                {
                    let Some(t) = p.tracks.iter_mut().find(|t| t.id == track_id) else {
                        return Err(format!("no track '{track_id}' — tracks: {}", track_ids(p)));
                    };
                    if let Some(v) = volume {
                        t.volume = v;
                    }
                    if let Some(v) = pan {
                        t.pan = v;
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
                Ok(())
            })?
        };
        Ok(self.format_commit_summary(format!("updated {track_id}"), &commit))
    }

    pub fn set_tempo(&self, bpm: f64) -> Result<String, String> {
        if !bpm.is_finite() {
            return Err(format!("bpm must be finite, got {bpm}"));
        }
        let clamped = bpm.clamp(daw_core::musical_time::MIN_BPM, daw_core::musical_time::MAX_BPM);
        let commit = if self.store.live_socket.is_some() {
            self.store.commit_live_edits(
                format!("bpm {clamped}"),
                vec![daw_core::session::Edit::Tempo { bpm: clamped }],
                |p| p.project.bpm,
            )?
        } else {
            self.store.commit(format!("bpm {clamped}"), |p| {
                p.project.bpm = clamped;
                Ok(p.project.bpm)
            })?
        };
        Ok(self.format_commit_summary(format!("tempo set to {}", commit.value), &commit))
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
        let converted: Vec<Note> = notes
            .into_iter()
            .map(|n| Note { pitch: n.pitch, tick: n.tick, duration: n.duration, vel: n.vel })
            .collect();
        let commit = if self.store.live_socket.is_some() {
            self.store.commit_live_edits(
                format!("{count} notes set on {pattern_id}"),
                vec![daw_core::session::Edit::SetNotes {
                    pattern_id: pattern_id.clone(),
                    notes: converted,
                }],
                |_| (),
            )?
        } else {
            self.store.commit(format!("{count} notes set on {pattern_id}"), |p| {
                let Some(Pattern::PianoRoll(pr)) = p.patterns.iter_mut().find(|x| x.id() == pattern_id)
                else {
                    return Err(format!("no piano-roll pattern '{pattern_id}'"));
                };
                let length = pr.length_ticks();
                if converted.iter().any(|note| note.tick >= length) {
                    return Err(format!("note starts outside pattern {pattern_id}"));
                }
                pr.notes = converted;
                Ok(())
            })?
        };
        Ok(self.format_commit_summary(format!("notes set on {pattern_id}"), &commit))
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
        targeting: Option<ClipTargeting>,
    ) -> Result<String, String> {
        let mode = targeting.unwrap_or_default();
        if let Some(g) = gain {
            if !g.is_finite() || !(0.0..=2.0).contains(&g) {
                return Err(format!("clip gain {g} outside 0.0..=2.0"));
            }
        }
        let detail = self.store.mutate(|p| {
            let off = offset_ticks.unwrap_or(0);
            match mode {
                ClipTargeting::Exact => {
                    let existed = p
                        .find_exact_clip(&track_id, bar, off)
                        .map_err(|e| e.to_string())?
                        .is_some();
                    let idx = p
                        .place_clip_exact(
                            &track_id,
                            &pattern_id,
                            bar,
                            off,
                            len_bars,
                            gain.unwrap_or(1.0),
                        )
                        .map_err(|e| e.to_string())?;
                    let slot = &p.arrangement[idx];
                    let action = if existed { "replaced" } else { "placed" };
                    let warnings = p.clip_overlap_warnings(idx);
                    Ok(format_clip_report(
                        format!(
                            "{action} {pattern_id} on {track_id} at bar {}+{}t (exact, index {idx})",
                            slot.bar, slot.offset_ticks
                        ),
                        &warnings,
                    ))
                }
                ClipTargeting::Covering => {
                    let before_slots: Vec<(u32, u32, String)> = p
                        .arrangement
                        .iter()
                        .filter(|s| s.track == track_id)
                        .map(|s| (s.bar, s.offset_ticks, s.pattern.clone()))
                        .collect();
                    if !p.place_pattern_id(&track_id, bar, &pattern_id) {
                        return Err(format!(
                            "cannot place '{pattern_id}' on '{track_id}' at bar {bar} — tracks: {}",
                            track_ids(p)
                        ));
                    }
                    if let Some(len) = len_bars {
                        p.resize_clip(&track_id, bar, len);
                    }
                    if let Some(off) = offset_ticks {
                        p.set_clip_offset(&track_id, bar, off);
                    }
                    if let Some(g) = gain {
                        p.set_clip_gain(&track_id, bar, off, g);
                    }
                    let idx = p.arrangement.len().saturating_sub(1);
                    let slot = &p.arrangement[idx];
                    let mut warnings = p.clip_overlap_warnings(idx);
                    let removed_count = before_slots
                        .iter()
                        .filter(|(b, o, pat)| {
                            !p.arrangement.iter().any(|s| {
                                s.track == track_id && s.bar == *b && s.offset_ticks == *o && s.pattern == *pat
                            })
                        })
                        .count();
                    let note = if removed_count > 0 {
                        format!(
                            "placed {pattern_id} on {track_id} at bar {}+{}t (covering; cleared {removed_count} covering slot(s))",
                            slot.bar, slot.offset_ticks
                        )
                    } else {
                        format!(
                            "placed {pattern_id} on {track_id} at bar {}+{}t",
                            slot.bar, slot.offset_ticks
                        )
                    };
                    if removed_count > 0 {
                        warnings.push(
                            "legacy covering mode removed overlapping clip(s) covering this bar; pass targeting=\"exact\" to preserve neighboring clips".into(),
                        );
                    }
                    Ok(format_clip_report(note, &warnings))
                }
            }
        })?;
        self.with_summary(detail)
    }

    pub fn set_clip_gain(
        &self,
        track_id: String,
        bar: u32,
        gain: f32,
        offset_ticks: Option<u32>,
        targeting: Option<ClipTargeting>,
    ) -> Result<String, String> {
        let mode = targeting.unwrap_or_default();
        if !gain.is_finite() || !(0.0..=2.0).contains(&gain) {
            return Err(format!("clip gain {gain} outside 0.0..=2.0"));
        }
        let detail = self.store.mutate(|p| match mode {
            ClipTargeting::Exact => {
                let off = offset_ticks.unwrap_or(0);
                let idx = p
                    .set_clip_gain_exact(&track_id, bar, off, gain)
                    .map_err(|e| e.to_string())?;
                let slot = &p.arrangement[idx];
                Ok(format!(
                    "clip at bar {}+{}t on {track_id} gain {gain:.2} (exact)",
                    slot.bar, slot.offset_ticks
                ))
            }
            ClipTargeting::Covering => {
                if p.set_clip_gain(&track_id, bar, offset_ticks.unwrap_or(0), gain) {
                    Ok(format!("clip at bar {bar} on {track_id} gain {gain:.2}"))
                } else {
                    Err(format!("no clip on '{track_id}' at bar {bar}"))
                }
            }
        })?;
        self.with_summary(detail)
    }

    /// Nudge an existing clip off the bar line by `offset_ticks` (480/bar; e.g.
    /// 240 = half a bar, 120 = one beat). In exact mode, uses unambiguous
    /// `(bar, source_offset_ticks)` → `(dest_bar, offset_ticks)` without folding.
    pub fn set_clip_offset(
        &self,
        track_id: String,
        bar: u32,
        offset_ticks: u32,
        source_offset_ticks: Option<u32>,
        dest_bar: Option<u32>,
        targeting: Option<ClipTargeting>,
    ) -> Result<String, String> {
        let mode = targeting.unwrap_or_default();
        let detail = self.store.mutate(|p| match mode {
            ClipTargeting::Exact => {
                let src_off = source_offset_ticks.unwrap_or(0);
                let dst_bar = dest_bar.unwrap_or(bar);
                let idx = p
                    .move_clip_offset_exact(&track_id, bar, src_off, dst_bar, offset_ticks)
                    .map_err(|e| e.to_string())?;
                let warnings = p.clip_overlap_warnings(idx);
                Ok(format_clip_report(
                    format!(
                        "moved clip on {track_id} from bar {bar}+{src_off}t to bar {dst_bar}+{offset_ticks}t (exact)"
                    ),
                    &warnings,
                ))
            }
            ClipTargeting::Covering => {
                if p.set_clip_offset(&track_id, bar, offset_ticks) {
                    Ok(format!("clip at bar {bar} on {track_id} offset {offset_ticks}t"))
                } else {
                    Err(format!("no clip on '{track_id}' at bar {bar}"))
                }
            }
        })?;
        self.with_summary(detail)
    }

    pub fn remove_clip(
        &self,
        track_id: String,
        bar: u32,
        offset_ticks: Option<u32>,
        targeting: Option<ClipTargeting>,
    ) -> Result<String, String> {
        let mode = targeting.unwrap_or_default();
        let detail = self.store.mutate(|p| match mode {
            ClipTargeting::Exact => {
                let off = offset_ticks.unwrap_or(0);
                let removed = p
                    .remove_clip_exact(&track_id, bar, off)
                    .map_err(|e| e.to_string())?;
                Ok(format!(
                    "removed clip '{}' on {track_id} at bar {}+{}t (exact)",
                    removed.pattern, removed.bar, removed.offset_ticks
                ))
            }
            ClipTargeting::Covering => {
                let before = p.arrangement.len();
                if p.remove_clip(&track_id, bar) {
                    let removed = before.saturating_sub(p.arrangement.len());
                    Ok(format!(
                        "removed {removed} covering clip(s) at bar {bar} on {track_id}"
                    ))
                } else {
                    Err(format!("no clip on '{track_id}' at bar {bar}"))
                }
            }
        })?;
        self.with_summary(detail)
    }

    pub fn resize_clip(
        &self,
        track_id: String,
        bar: u32,
        len_bars: u32,
        offset_ticks: Option<u32>,
        targeting: Option<ClipTargeting>,
    ) -> Result<String, String> {
        let mode = targeting.unwrap_or_default();
        let detail = self.store.mutate(|p| match mode {
            ClipTargeting::Exact => {
                let off = offset_ticks.unwrap_or(0);
                let idx = p
                    .resize_clip_exact(&track_id, bar, off, len_bars)
                    .map_err(|e| e.to_string())?;
                let warnings = p.clip_overlap_warnings(idx);
                Ok(format_clip_report(
                    format!(
                        "resized clip on {track_id} at bar {bar}+{off}t to {len_bars} bars (exact)"
                    ),
                    &warnings,
                ))
            }
            ClipTargeting::Covering => {
                if p.resize_clip(&track_id, bar, len_bars) {
                    let warnings = p
                        .arrangement
                        .iter()
                        .position(|s| s.track == track_id && s.bar == bar)
                        .map(|idx| p.clip_overlap_warnings(idx))
                        .unwrap_or_default();
                    Ok(format_clip_report(
                        format!("clip at bar {bar} on {track_id} resized to {len_bars} bars"),
                        &warnings,
                    ))
                } else {
                    Err(format!("no clip on '{track_id}' at bar {bar}"))
                }
            }
        })?;
        self.with_summary(detail)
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

    #[allow(clippy::too_many_arguments)]
    pub fn audio_clip(
        &self,
        index: usize,
        move_to_sec: Option<f64>,
        gain: Option<f32>,
        len_sec: Option<f64>,
        reversed: Option<bool>,
        playback_rate: Option<f32>,
        preserve_pitch: Option<bool>,
        fade_in_sec: Option<f64>,
        fade_out_sec: Option<f64>,
        split_at_sec: Option<f64>,
        duplicate: Option<bool>,
        remove: Option<bool>,
    ) -> Result<String, String> {
        let head = self.store.mutate(|p| {
            if index >= p.audio_clips.len() {
                return Err(format!("no audio clip [{index}] — {} clips", p.audio_clips.len()));
            }
            if remove.unwrap_or(false) {
                p.remove_audio_clip(index);
                return Ok(format!("audio clip [{index}] removed"));
            }
            if let Some(s) = move_to_sec {
                p.move_audio_clip(index, s);
            }
            if let Some(g) = gain {
                p.set_audio_clip_gain(index, g);
            }
            if let Some(rate) = playback_rate {
                p.set_audio_clip_rate(index, rate);
            }
            if let Some(pp) = preserve_pitch {
                p.set_audio_clip_preserve_pitch(index, pp);
            }
            if let Some(rev) = reversed {
                if p.audio_clips[index].reversed != rev {
                    p.reverse_audio_clip(index);
                }
            }
            if let Some(l) = len_sec {
                p.crop_audio_clip_end(index, l);
            }
            if fade_in_sec.is_some() || fade_out_sec.is_some() {
                let fi = fade_in_sec.unwrap_or(p.audio_clips[index].fade_in_sec);
                let fo = fade_out_sec.unwrap_or(p.audio_clips[index].fade_out_sec);
                p.set_audio_clip_fades(index, fi, fo);
            }
            if let Some(split_sec) = split_at_sec {
                let right = p
                    .split_audio_clip(index, split_sec)
                    .ok_or_else(|| format!("split_at_sec {split_sec:.3} is outside clip [{index}] interior"))?;
                return Ok(format!("audio clip [{index}] split at {split_sec:.3}s into [{index}] and [{right}]"));
            }
            if duplicate.unwrap_or(false) {
                if let Some(dup) = p.duplicate_audio_clip(index) {
                    return Ok(format!("audio clip [{index}] duplicated as [{dup}]"));
                }
            }
            Ok(format!("audio clip [{index}] updated"))
        })?;
        self.with_summary(head)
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

    /// Require the default SoundFont only when the project actually uses it
    /// (tracks with `Soundfont { path: None, .. }`, or the metronome).
    /// Audio-only, sampler, SFZ, and CLAP projects render without a default `.sf2`.
    fn ensure_sf2_for_project(&self, project: &Project) -> Result<(), String> {
        let needs_default_sf2 = project.project.metronome
            || project.tracks.iter().any(|t| {
                matches!(
                    &t.instrument,
                    daw_core::project::Instrument::Soundfont { soundfont: None, .. }
                )
            });
        if needs_default_sf2 && !self.sf2_path.exists() {
            return Err(format!(
                "soundfont missing at {} — download GeneralUser.sf2 (see README)",
                self.sf2_path.display()
            ));
        }
        Ok(())
    }

    /// Solo-render every track, measure active-bar RMS, and set volumes so
    /// all tracks hit the median loudness. Returns the per-track report.
    pub fn auto_balance(&self) -> Result<String, String> {
        let p = self.store.load()?;
        self.ensure_sf2_for_project(&p)?;
        let plan = daw_core::audio::balance::auto_balance(&self.runtime_project(&p)?, &self.sf2_path)
            .map_err(|e| e.to_string())?;
        let mut report = String::from("balanced:\n");
        for r in &plan {
            let phase_warn = if r.mono_cancellation {
                format!(" [WARNING: mono cancellation, corr {:+.2}]", r.stereo_correlation)
            } else {
                String::new()
            };
            report.push_str(&format!(
                "  {} \"{}\" {}: vol {:.2} -> {:.2}{phase_warn}\n",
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
        self.ensure_sf2_for_project(&p)?;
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
        self.ensure_sf2_for_project(&p)?;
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
        self.ensure_sf2_for_project(&p)?;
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
        self.ensure_sf2_for_project(&p)?;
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

    /// Resolve a render snapshot (applying optional solo tracks and validating
    /// soundfont presence) without touching the filesystem for output files.
    fn prepare_render_project(
        &self,
        start_bar: Option<u32>,
        end_bar: Option<u32>,
        tracks: Option<Vec<String>>,
    ) -> Result<(Project, Option<(u32, u32)>), String> {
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
        self.ensure_sf2_for_project(&p)?;
        let s = start_bar.unwrap_or(0);
        let p = self.runtime_project(&p)?;
        let range = if start_bar.is_some() || end_bar.is_some() {
            Some((s, end_bar.unwrap_or_else(|| p.song_bars())))
        } else {
            None
        };
        Ok((p, range))
    }

    /// Write rendered interleaved stereo float samples to a unique file under `renders/`.
    fn write_render_wav(
        &self,
        start_bar: Option<u32>,
        end_bar: Option<u32>,
        samples: &[f32],
        sr: u32,
    ) -> Result<std::path::PathBuf, String> {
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
        let e_label = end_bar
            .map(|e| e.to_string())
            .unwrap_or_else(|| "end".into());
        let out = dir.join(format!(
            "{stem}-{s}-{e_label}-{}.wav",
            daw_io::session::operation_id()
        ));
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: sr,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut writer = hound::WavWriter::create(&out, spec).map_err(|e| e.to_string())?;
        for &sample in samples {
            writer.write_sample(sample).map_err(|e| e.to_string())?;
        }
        writer.finalize().map_err(|e| e.to_string())?;
        Ok(out)
    }

    /// Render `[start_bar, end_bar)` (whole song by default; `tracks` solos a
    /// subset on an in-memory copy) and write a WAV artifact.
    fn render_range(
        &self,
        start_bar: Option<u32>,
        end_bar: Option<u32>,
        tracks: Option<Vec<String>>,
    ) -> Result<(std::path::PathBuf, Project, std::sync::Arc<(Vec<f32>, u32)>), String> {
        let (p, range) = self.prepare_render_project(start_bar, end_bar, tracks)?;
        let rendered =
            crate::render_cache::render_cached(&p, &self.sf2_path, range).map_err(|e| e.to_string())?;
        let out = self.write_render_wav(start_bar, end_bar, &rendered.0, rendered.1)?;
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
        self.listen_with_options(start_bar, end_bar, tracks, false)
    }

    /// Numeric listening analysis for `[start_bar, end_bar)`. When
    /// `metrics_only` is true, no `renders/` directory or WAV file is created
    /// and the `AnalysisReport` is cached by safe render key.
    pub fn listen_with_options(
        &self,
        start_bar: Option<u32>,
        end_bar: Option<u32>,
        tracks: Option<Vec<String>>,
        metrics_only: bool,
    ) -> Result<String, String> {
        if metrics_only {
            let (p, range) = self.prepare_render_project(start_bar, end_bar, tracks)?;
            let rep = crate::render_cache::analyze_cached(&p, &self.sf2_path, range, false)
                .map_err(|e| e.to_string())?;
            return Ok(rep.to_text());
        }
        let (path, p, rendered) = self.render_range(start_bar, end_bar, tracks)?;
        let (samples, sr) = (&rendered.0, rendered.1);
        let first_bar = start_bar.unwrap_or(0);
        let rep = crate::analysis::analyze_interleaved_from_bar_with_timing(
            samples,
            sr,
            p.project.bpm,
            p.project.time_signature,
            &p.tempo_changes,
            first_bar,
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
        t.place_clip("t1".into(), "p1".into(), 4, Some(2), Some(240), None, None).unwrap();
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
        let none = std::path::Path::new("");
        assert_eq!(default_sf2(&song, &root.join("elsewhere"), none), root.join("assets/GeneralUser.sf2"));
        // A relative project path resolves against the working directory.
        assert_eq!(default_sf2(std::path::Path::new("projects/x/song.daw.json"), &root, none),
            root.join("assets/GeneralUser.sf2"));
        // Nothing anywhere: the working-directory default (for the error message).
        let bare = std::env::temp_dir().join(format!("daw_mcp_sf2_none_{}", std::process::id()));
        std::fs::create_dir_all(&bare).unwrap();
        assert_eq!(default_sf2(&bare.join("s.daw.json"), &bare, none), bare.join("assets/GeneralUser.sf2"));
        // Installed: the soundfont is in the folder above the server's own.
        assert_eq!(default_sf2(&bare.join("s.daw.json"), &bare, &root.join("bin/daw-mcp")), root.join("assets/GeneralUser.sf2"));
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
        let t = DawTools { store: crate::store::ProjectStore::new(path.clone()), sf2_path: sf2, history: Default::default(), variations: Default::default(), applied_op_ids: Default::default() };
        t.store.save(&p).unwrap();
        t.analyze_mix(None, None, None).expect("analyze_mix finds project-relative samples");
        t.analyze_arrangement().expect("analyze_arrangement finds project-relative samples");
        t.snapshot().expect("snapshot finds project-relative samples");
        t.check().expect("check finds project-relative samples");
        t.auto_balance().expect("auto_balance finds project-relative samples");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn preferences_stay_with_the_song_after_edits() {
        let (t, path) = tools("prefs_after_edit");
        t.set_tempo(118.0).unwrap();
        t.record_preference_choice(Some("loose".into()), "player:drums".into(), [0, 4], "pocket".into(), "r1".into(),
            "r2".into(), crate::preferences::ChoiceOutcome::A, "looser hats".into(), true).unwrap();
        t.set_tempo(121.0).unwrap();
        let listed = |t: &DawTools| -> usize {
            let v: serde_json::Value = serde_json::from_str(&t.inspect_preferences().unwrap()).unwrap();
            v["project_entries"].as_array().unwrap().len()
        };
        assert_eq!(listed(&t), 1);
        let other = DawTools::with_store(crate::store::ProjectStore::new(path.with_file_name("another-song.daw.json")));
        assert_eq!(listed(&other), 0, "songs in one folder stay separate");
        std::fs::remove_dir_all(path.with_file_name("preferences")).ok();
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn auto_balance_tool_applies_volumes() {
        let sf2 = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/GeneralUser.sf2");
        if !sf2.exists() {
            assert!(std::env::var_os("DAW_REQUIRE_TEST_ASSETS").is_none(), "required audio test assets missing"); eprintln!("skip: no soundfont");
            return;
        }
        let (_, path) = tools("balance");
        let t = DawTools { store: crate::store::ProjectStore::new(path.clone()), sf2_path: sf2, history: Default::default(), variations: Default::default(), applied_op_ids: Default::default() };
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
        let t = DawTools { store: crate::store::ProjectStore::new(path.clone()), sf2_path: sf2, history: Default::default(), variations: Default::default(), applied_op_ids: Default::default() };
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
        t.set_clip_gain("t2".into(), 0, 0.85, None, None).unwrap();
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
        assert!(t.set_clip_gain("t2".into(), 0, 2.5, None, None).is_err());
        assert!(t.set_pattern_cc("p2".into(), serde_json::json!([{"tick": 0, "cc": 99, "value": 64}])).is_err());
    }

    #[test]
    fn exact_clip_tools_preserve_neighbors_warn_on_shadowing_and_support_typed_batch() {
        let (t, path) = tools("a4_exact");
        t.store.mutate(|p| {
            p.patterns.push(Pattern::PianoRoll(daw_core::project::PianoRollPattern {
                id: "bass_long".into(), name: "Bass Long".into(), bars: 8, ticks_per_bar: 480,
                notes: vec![Note { pitch: 36, tick: 0, duration: 120, vel: 90 }],
                legato: false, cc_events: Vec::new(), pitch_bends: Vec::new(),
                legato_overlap_ticks: 0, legato_max_gap_ticks: None, swing: None,
            }));
            p.patterns.push(Pattern::PianoRoll(daw_core::project::PianoRollPattern {
                id: "bass_fill".into(), name: "Bass Fill".into(), bars: 1, ticks_per_bar: 480,
                notes: vec![Note { pitch: 48, tick: 0, duration: 120, vel: 95 }],
                legato: false, cc_events: Vec::new(), pitch_bends: Vec::new(),
                legato_overlap_ticks: 0, legato_max_gap_ticks: None, swing: None,
            }));
            let bass = p.tracks.iter_mut().find(|tr| tr.id == "t2").unwrap();
            bass.patterns.push("bass_long".into());
            bass.patterns.push("bass_fill".into());
            Ok(String::new())
        }).unwrap();
        // Place an 8-bar bass clip at index 0 via legacy covering (replaces default p2 at bar 0).
        t.place_clip("t2".into(), "bass_long".into(), 0, Some(8), Some(0), Some(1.0), None).unwrap();

        // Exact placement at 2+120t preserves the 8-bar clip at bar 0 and reports shadowing!
        let placed = t
            .place_clip(
                "t2".into(),
                "bass_fill".into(),
                2,
                Some(1),
                Some(120),
                Some(0.9),
                Some(ClipTargeting::Exact),
            )
            .unwrap();
        assert!(placed.contains("bar 2+120t"), "{placed}");
        assert!(placed.contains("shadowed"), "must warn about shadowed clip: {placed}");

        let p = daw_core::project::format::load(&path).unwrap();
        let bass_clips: Vec<_> = p.arrangement.iter().filter(|s| s.track == "t2").collect();
        assert_eq!(bass_clips.len(), 2);
        assert_eq!((bass_clips[0].bar, bass_clips[0].offset_ticks, bass_clips[0].len_bars), (0, 0, Some(8)));
        assert_eq!((bass_clips[1].bar, bass_clips[1].offset_ticks, bass_clips[1].len_bars), (2, 120, Some(1)));

        // Place a second offset on bar 2 (2+240t) without disturbing 2+120t or bar 0.
        t.place_clip(
            "t2".into(),
            "p2".into(),
            2,
            Some(1),
            Some(240),
            Some(0.8),
            Some(ClipTargeting::Exact),
        )
        .unwrap();

        // Exact resize, gain, and offset move target only 2+120t.
        let resized = t
            .resize_clip("t2".into(), 2, 2, Some(120), Some(ClipTargeting::Exact))
            .unwrap();
        assert!(resized.contains("bar 2+120t"), "{resized}");
        assert!(resized.contains("shadowed"), "{resized}");

        let gained = t
            .set_clip_gain("t2".into(), 2, 0.75, Some(120), Some(ClipTargeting::Exact))
            .unwrap();
        assert!(gained.contains("bar 2+120t"), "{gained}");

        // Reject colliding destination move (onto 2+240t) and out-of-range offset (480).
        assert!(t
            .set_clip_offset("t2".into(), 2, 240, Some(120), None, Some(ClipTargeting::Exact))
            .is_err());
        assert!(t
            .set_clip_offset("t2".into(), 2, 480, Some(120), None, Some(ClipTargeting::Exact))
            .is_err());

        // Move 2+120t to 3+60t unambiguously.
        let moved = t
            .set_clip_offset("t2".into(), 2, 60, Some(120), Some(3), Some(ClipTargeting::Exact))
            .unwrap();
        assert!(moved.contains("bar 2+120t to bar 3+60t"), "{moved}");

        // Remove 3+60t leaves bar 0 (8-bar) and 2+240t intact in order.
        let removed = t
            .remove_clip("t2".into(), 3, Some(60), Some(ClipTargeting::Exact))
            .unwrap();
        assert!(removed.contains("bar 3+60t"), "{removed}");
        let p = daw_core::project::format::load(&path).unwrap();
        let bass_clips: Vec<_> = p.arrangement.iter().filter(|s| s.track == "t2").collect();
        assert_eq!(bass_clips.len(), 2);
        assert_eq!((bass_clips[0].bar, bass_clips[0].offset_ticks), (0, 0));
        assert_eq!((bass_clips[1].bar, bass_clips[1].offset_ticks), (2, 240));

        // Typed batch preview without mutation + single-undo commit on the same fixture.
        let mut session = daw_core::session::Session::new(p).unwrap();
        let base_hash = session.snapshot("init").project_hash;
        let edits: Vec<daw_core::session::Edit> = serde_json::from_value(serde_json::json!([
            {"type": "place_clip", "track_id": "t2", "pattern_id": "bass_fill", "bar": 2, "offset_ticks": 120, "len_bars": 1, "gain": 0.9},
            {"type": "resize_clip", "track_id": "t2", "bar": 2, "offset_ticks": 120, "len_bars": 2},
            {"type": "set_clip_gain", "track_id": "t2", "bar": 2, "offset_ticks": 120, "gain": 0.7},
            {"type": "move_clip_offset", "track_id": "t2", "source_bar": 2, "source_offset_ticks": 120, "dest_bar": 4, "dest_offset_ticks": 60}
        ])).unwrap();
        let preview = session.execute(&daw_core::session::Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: "p1".into(),
            expected_revision: Some(0),
            expected_document_generation: None,
            command: daw_core::session::Command::Preview { label: "exact batch".into(), edits: edits.clone() },
        });
        assert!(preview.error.is_none());
        assert_eq!(preview.revision, 0);
        assert_eq!(preview.project_hash, base_hash);
        let proposed = preview.preview.unwrap();
        assert!(proposed.arrangement.iter().any(|s| s.track == "t2" && s.bar == 4 && s.offset_ticks == 60 && s.len_bars == Some(2)));

        let applied = session.execute(&daw_core::session::Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: "b1".into(),
            expected_revision: Some(0),
            expected_document_generation: None,
            command: daw_core::session::Command::Batch { label: "exact batch".into(), edits },
        });
        assert!(applied.error.is_none());
        assert_eq!(applied.revision, 1);

        let undone = session.execute(&daw_core::session::Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: "u1".into(),
            expected_revision: Some(1),
            expected_document_generation: None,
            command: daw_core::session::Command::Undo,
        });
        assert!(undone.error.is_none());
        assert_eq!(undone.project_hash, base_hash, "one undo restores exact pre-batch state");
    }

    #[test]
    fn listen_and_jobs_use_actual_range_origin_across_tempo_step() {
        let dir = std::env::temp_dir().join(format!("daw_mcp_b1_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav_path = dir.join("bed.wav");
        let sr = 44_100u32;
        // 16 seconds = bars 0..6 (bars 0..4 @ 120 BPM = 8s, bars 4..6 @ 60 BPM = 8s).
        {
            let mut w = hound::WavWriter::create(
                &wav_path,
                hound::WavSpec { channels: 2, sample_rate: sr, bits_per_sample: 16, sample_format: hound::SampleFormat::Int },
            ).unwrap();
            for i in 0..(16 * sr) {
                let amp = if i < 12 * sr { 4000.0 } else { 12000.0 };
                let s = (amp * (2.0 * std::f64::consts::PI * 220.0 * i as f64 / sr as f64).sin()) as i16;
                w.write_sample(s).unwrap();
                w.write_sample(s).unwrap();
            }
            w.finalize().unwrap();
        }
        let song_path = dir.join("song.daw.json");
        let mut p = Project::default_project();
        p.project.bpm = 120.0;
        p.project.time_signature = [4, 4];
        p.tempo_changes = vec![daw_core::project::TempoPoint { tick: 1920, bpm: 60.0, ramp: false }];
        p.patterns.clear();
        p.arrangement.clear();
        p.tracks = vec![daw_core::project::Track {
            id: "bed".into(), name: "bed".into(), track_type: TrackType::Audio,
            instrument: daw_core::project::Instrument::AudioFile { path: "bed.wav".into() },
            volume: 1.0, pan: 0.0, muted: false, patterns: vec![], effects: Default::default(),
            comments: vec![], volume_automation: vec![], modulators: vec![], clap_fx: vec![],
            tuning_cents: 0.0, pitch_bend_range_semitones: 2, input: None, freeze: None, sidechain_source: None,
        }];
        daw_core::project::format::save(&p, &song_path).unwrap();
        let mut t = DawTools::new(song_path.clone());
        // Dummy SF2 path check in listen: point sf2_path to an existing file (audio track doesn't load SF2).
        t.sf2_path = wav_path.clone();

        let text = t.listen(Some(4), Some(6), None).unwrap();
        assert!(text.contains("duration 8.00s"), "{text}");
        assert!(text.contains("per-bar RMS dBFS: 5:") && text.contains(" 6:"), "expected 1-based bars 5 and 6:\n{text}");
        assert!(!text.contains(" 1:") && !text.contains(" 4:"), "must not relabel from bar 1:\n{text}");

        let job_id = crate::jobs::manager()
            .submit(p, None, dir.clone(), wav_path, Some((4, 6)))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let report = loop {
            let st = crate::jobs::manager().status(&job_id).unwrap();
            if st.state == "completed" { break st; }
            assert_eq!(st.state, "running", "unexpected job error: {:?}", st.error);
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let bars = report.analysis.unwrap()["bar_rms_db"].as_array().unwrap().clone();
        assert_eq!(bars.len(), 2, "expected 2 bar readings: {bars:?}");
        assert_eq!(bars[0][0], 5);
        assert_eq!(bars[1][0], 6);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn set_tempo_returns_clamped_value_and_rejects_non_finite() {
        let dir = std::env::temp_dir().join(format!("daw_mcp_c1_offline_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let song = dir.join("song.daw.json");
        let _ = std::fs::remove_file(&song);
        let t = DawTools::new(song.clone());

        assert!(t.set_tempo(f64::NAN).is_err());
        assert!(t.set_tempo(f64::INFINITY).is_err());

        let low = t.set_tempo(5.0).unwrap();
        assert!(low.starts_with("tempo set to 20\n"), "{low}");
        assert!(low.contains("bpm 20"), "{low}");

        let high = t.set_tempo(999.0).unwrap();
        assert!(high.starts_with("tempo set to 400\n"), "{high}");
        assert!(high.contains("bpm 400"), "{high}");

        // Offline commit result must reuse the saved project directly without re-reading disk:
        // deleting/overwriting the file after commit does not affect format_commit_summary.
        let commit = t.store.commit("bpm 110", |p| {
            p.project.bpm = 110.0;
            Ok(p.project.bpm)
        }).unwrap();
        let mut rival = Project::default_project();
        rival.project.bpm = 77.0;
        daw_core::project::format::save(&rival, &song).unwrap();
        let text = t.format_commit_summary(format!("tempo set to {}", commit.value), &commit);
        assert!(text.starts_with("tempo set to 110\n"), "{text}");
        assert!(text.contains("bpm 110"), "{text}");
        assert!(!text.contains("bpm 77"), "{text}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn live_set_tempo_uses_commit_response_even_if_post_commit_inspect_fails_and_other_writer_commits() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, Mutex};

        let dir = std::env::temp_dir().join(format!("daw_mcp_c1_live_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("live.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();

        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let log_srv = Arc::clone(&log);
        let dir_srv = dir.clone();

        let server = std::thread::spawn(move || {
            let mut session = daw_core::session::Session::new(Project::default_project()).unwrap();
            session.project_directory = Some(dir_srv);

            for conn in listener.incoming() {
                let Ok(mut stream) = conn else { break };
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let req: daw_core::session::Request = serde_json::from_str(&line).unwrap();
                let kind = match &req.command {
                    daw_core::session::Command::Inspect => "inspect",
                    daw_core::session::Command::Batch { .. } => "batch",
                    _ => "other",
                };
                log_srv.lock().unwrap().push(kind.into());

                let mut resp = session.execute(&req);
                resp.applied_revision = resp.revision;
                resp.engine_status = "applied".into();
                serde_json::to_writer(&mut stream, &resp).unwrap();
                stream.write_all(b"\n").unwrap();
                drop(stream);

                if kind == "batch" {
                    // Simulate another writer immediately overwriting BPM to 77 right after commit,
                    // then stop accepting connections so any post-commit inspect would fail.
                    let _ = session.execute(&daw_core::session::Request {
                        version: daw_core::session::PROTOCOL_VERSION,
                        operation_id: "rival-writer".into(),
                        expected_revision: Some(resp.revision),
                        expected_document_generation: None,
                        command: daw_core::session::Command::Batch {
                            label: "rival".into(),
                            edits: vec![daw_core::session::Edit::Tempo { bpm: 77.0 }],
                        },
                    });
                    break;
                }
            }
        });

        let store = ProjectStore::live(socket.clone()).unwrap();
        let tools = DawTools::with_store(store);
        let reply = tools.set_tempo(999.0).unwrap();
        server.join().unwrap();

        assert!(reply.starts_with("tempo set to 400\nSession revision 1 · engine applied"), "{reply}");
        assert!(reply.contains("bpm 400"), "reply must describe the first commit:\n{reply}");
        assert!(!reply.contains("bpm 77"), "reply must not reflect rival commit:\n{reply}");
        // Only the initial ProjectStore::live inspect + mutate's inspect + 1 batch (0 post-commit inspects).
        let recorded = log.lock().unwrap().clone();
        assert_eq!(recorded.last().map(String::as_str), Some("batch"), "no post-commit inspect: {recorded:?}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn live_mutate_never_appends_revision_text_to_generated_ids() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("daw_mcp_c1_ids_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("live.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let dir_srv = dir.clone();

        let server = std::thread::spawn(move || {
            let mut session = daw_core::session::Session::new(Project::default_project()).unwrap();
            session.project_directory = Some(dir_srv);
            for conn in listener.incoming().take(5) {
                let Ok(mut stream) = conn else { break };
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let req: daw_core::session::Request = serde_json::from_str(&line).unwrap();
                let mut resp = session.execute(&req);
                resp.applied_revision = resp.revision;
                resp.engine_status = "applied".into();
                serde_json::to_writer(&mut stream, &resp).unwrap();
                stream.write_all(b"\n").unwrap();
            }
        });

        let store = ProjectStore::live(socket.clone()).unwrap();
        let track_id = store.mutate(|p| Ok(p.add_track(TrackType::Melodic))).unwrap();
        assert_eq!(track_id, "t3", "generated track ID must not contain revision text");
        let fx_uid = store
            .mutate(|p| p.add_clap_fx(&track_id, "/fake/plugin.clap", "test.fx").ok_or_else(|| "missing".into()))
            .unwrap();
        assert!(!fx_uid.contains("revision") && !fx_uid.contains("engine"), "generated plugin UID polluted: {fx_uid}");
        server.join().unwrap();

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn edit_batch_preview_rollback_intervening_musician_edit_reuse_warning_and_single_undo() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, Mutex};

        // Full replacement must not deserialize into BatchEditArg.
        assert!(serde_json::from_str::<BatchEditArg>(r#"{"type":"replace","project":{}}"#).is_err());

        // Offline mode rejects edit_batch cleanly.
        let dir = std::env::temp_dir().join(format!("daw_mcp_c5_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let offline = DawTools::new(dir.join("offline.daw.json"));
        assert!(offline
            .edit_batch("t".into(), 0, "op1".into(), false, vec![BatchEditArg::Tempo { bpm: 110.0 }])
            .is_err());

        let mut base = Project::default_project();
        // Reuse p2 in two places so SetNotes triggers a pattern-reuse warning.
        base.arrangement.push(daw_core::project::ArrangementSlot {
            track: "t2".into(),
            pattern: "p2".into(),
            bar: 4,
            len_bars: Some(2),
            offset_ticks: 0,
            gain: 1.0,
        });
        let session = Arc::new(Mutex::new(daw_core::session::Session::new(base).unwrap()));
        session.lock().unwrap().project_directory = Some(dir.clone());
        let socket = dir.join("c5.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();

        let srv_session = Arc::clone(&session);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stop_srv.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = conn else { break };
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let req: daw_core::session::Request = serde_json::from_str(&line).unwrap();
                let mut resp = srv_session.lock().unwrap().execute(&req);
                resp.document_generation = Some(1);
                resp.applied_revision = resp.revision;
                resp.engine_status = "applied".into();
                serde_json::to_writer(&mut stream, &resp).unwrap();
                stream.write_all(b"\n").unwrap();
            }
        });

        let tools = DawTools::with_store(ProjectStore::live(socket.clone()).unwrap());

        // 1. Preview with pattern-reuse warning does not commit.
        let edits = vec![
            BatchEditArg::Tempo { bpm: 126.0 },
            BatchEditArg::Track { id: "t2".into(), volume: Some(0.9), pan: Some(-0.1), muted: None },
            BatchEditArg::SetNotes {
                pattern_id: "p2".into(),
                notes: vec![NoteArg { pitch: 40, tick: 0, duration: 120, vel: 100 }],
            },
            BatchEditArg::AddPianoRoll {
                track_id: "t2".into(),
                pattern_id: "turnaround".into(),
                name: "Turnaround".into(),
                bars: 1,
                notes: vec![NoteArg { pitch: 43, tick: 0, duration: 240, vel: 105 }],
            },
            BatchEditArg::PlaceClip {
                track_id: "t2".into(),
                pattern_id: "turnaround".into(),
                bar: 6,
                offset_ticks: 0,
                len_bars: Some(1),
                gain: 1.0,
            },
        ];
        let prev_json = tools.edit_batch("Bass turnaround".into(), 0, "prev-1".into(), true, edits.clone()).unwrap();
        let prev: serde_json::Value = serde_json::from_str(&prev_json).unwrap();
        assert_eq!(prev["status"], "previewed");
        assert_eq!(prev["revision"], 0);
        assert!(prev["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap().contains("reused")));
        assert_eq!(session.lock().unwrap().revision, 0);

        // 2. Reusing preview ID for commit fails with operation_id_reused.
        let reused_err = tools.edit_batch("Bass turnaround".into(), 0, "prev-1".into(), false, edits.clone()).unwrap_err();
        let reused_val: serde_json::Value = serde_json::from_str(&reused_err).unwrap();
        assert_eq!(reused_val["error_code"], "operation_id_reused");

        // 3. A bad final edit rolls back the entire batch (tempo + clip untouched).
        let bad_edits = vec![
            BatchEditArg::Tempo { bpm: 150.0 },
            BatchEditArg::RemoveClip { track_id: "t2".into(), bar: 99, offset_ticks: 0 },
        ];
        let bad_err = tools.edit_batch("Bad batch".into(), 0, "bad-1".into(), false, bad_edits).unwrap_err();
        let bad_val: serde_json::Value = serde_json::from_str(&bad_err).unwrap();
        assert_eq!(bad_val["error_code"], "invalid_edit");
        assert_eq!(session.lock().unwrap().project.project.bpm, 120.0);
        assert_eq!(session.lock().unwrap().revision, 0);

        // 4. Intervening musician edit bumps revision to 1 -> stale expected_revision 0 is rejected without auto-rebase.
        {
            let mut s = session.lock().unwrap();
            let r = s.execute(&daw_core::session::Request {
                version: daw_core::session::PROTOCOL_VERSION,
                operation_id: "musician-edit".into(),
                expected_revision: Some(0),
                expected_document_generation: None,
                command: daw_core::session::Command::Batch {
                    label: "musician".into(),
                    edits: vec![daw_core::session::Edit::Track {
                        id: "t1".into(),
                        volume: Some(0.65),
                        pan: None,
                        muted: None,
                    }],
                },
            });
            assert!(r.error.is_none());
        }
        let stale_err = tools.edit_batch("Bass turnaround".into(), 0, "commit-stale".into(), false, edits.clone()).unwrap_err();
        let stale_val: serde_json::Value = serde_json::from_str(&stale_err).unwrap();
        assert_eq!(stale_val["error_code"], "revision_conflict");
        assert_eq!(stale_val["revision"], 1);
        assert_eq!(session.lock().unwrap().project.tracks[0].volume, 0.65);

        // 5. Reinspect via inspect_context, then commit with fresh ID at revision 1 -> single undo step!
        let ctx: serde_json::Value = serde_json::from_str(
            &tools.inspect_context(crate::context::ContextFilter::default()).unwrap(),
        ).unwrap();
        assert_eq!(ctx["revision"], 1);
        let commit_json = tools.edit_batch("Bass turnaround".into(), 1, "commit-1".into(), false, edits).unwrap();
        let commit: serde_json::Value = serde_json::from_str(&commit_json).unwrap();
        assert_eq!(commit["status"], "committed");
        assert_eq!(commit["revision"], 2);
        assert!(commit["changed"]["tempo"].as_bool().unwrap());
        assert_eq!(session.lock().unwrap().project.tracks[0].volume, 0.65, "musician edit preserved");
        assert_eq!(session.lock().unwrap().project.project.bpm, 126.0);

        // One Undo reverts all 5 edits cleanly back to the musician's revision 1 state!
        let undone = session.lock().unwrap().execute(&daw_core::session::Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: "undo-batch".into(),
            expected_revision: Some(2),
            expected_document_generation: None,
            command: daw_core::session::Command::Undo,
        });
        assert!(undone.error.is_none());
        assert_eq!(undone.project.project.bpm, 120.0);
        assert_eq!(undone.project.tracks[0].volume, 0.65);
        assert!(undone.project.patterns.iter().all(|p| p.id() != "turnaround"));

        stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        server.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn composition_guide_sections_extract_all_branches_and_preserve_full_default() {
        let full = composition_guide_section(None).unwrap();
        assert!(full.contains("## Compose, render, revise"));
        assert!(full.contains("### Melody (Two-Stave Gate)"));
        assert!(full.contains("### Groove"));
        assert!(full.contains("### Texture"));
        assert!(full.contains("### Sound design"));
        assert!(full.contains("### Mix repair"));
        assert!(full.contains("### Administrative edits"));

        for (name, needle) in [
            ("melody", "Two-Stave Gate"),
            ("groove", "compare_groove"),
            ("texture", "analyze_arrangement"),
            ("sound_design", "find_patches"),
            ("mix_repair", "check_tracks"),
            ("admin", "skip composition exercises"),
            ("listening", "technical measurements"),
            ("overview", "Compose, render, revise"),
        ] {
            let sec = composition_guide_section(Some(name)).unwrap();
            assert!(sec.contains(needle), "section {name} missing '{needle}':\n{sec}");
            assert!(sec.len() < full.len(), "section {name} must be shorter than full guide");
        }
        assert!(composition_guide_section(Some("no_such_section")).is_err());
    }

    #[test]
    fn listen_metrics_only_writes_zero_wav_bytes_and_preserves_default_wav_path() {
        let dir = std::env::temp_dir().join(format!(
            "daw_mcp_metrics_only_{}",
            daw_io::session::operation_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sf2 = dir.join("dummy.sf2");
        std::fs::write(&sf2, b"").unwrap();
        let song_path = dir.join("song.daw.json");
        let mut proj = Project::default_project();
        proj.tracks.clear();
        proj.patterns.clear();
        proj.arrangement.clear();
        proj.add_track(TrackType::Audio);
        daw_core::project::format::save(&proj, &song_path).unwrap();

        let mut tools = DawTools::new(song_path);
        tools.sf2_path = sf2;

        // Three repeated metrics-only calls must write 0 WAV bytes and not create renders/.
        let first = tools.listen_with_options(Some(0), Some(2), None, true).unwrap();
        let second = tools.listen_with_options(Some(0), Some(2), None, true).unwrap();
        let third = tools.listen_with_options(Some(0), Some(2), None, true).unwrap();
        assert_eq!(first, second);
        assert_eq!(second, third);
        assert!(!first.starts_with("render:"), "metrics_only must not report a WAV path: {first}");
        assert!(first.contains("duration "), "expected analysis summary: {first}");
        assert!(!dir.join("renders").exists(), "metrics_only must not create renders/");

        // Default listen() preserves path-returning behavior and writes a WAV.
        let with_wav = tools.listen(Some(0), Some(2), None).unwrap();
        assert!(with_wav.starts_with("render: "), "default listen must return WAV path: {with_wav}");
        let wav_bytes: u64 = std::fs::read_dir(dir.join("renders"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("wav"))
            .map(|e| e.metadata().unwrap().len())
            .sum();
        assert!(wav_bytes > 0, "default listen must still write a WAV file");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn h3_h4_h5_h6_h7_two_bass_takes_conflict_rebuild_versions_and_combine_live() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, Mutex};

        let dir = std::env::temp_dir().join(format!(
            "daw_mcp_h3_h7_live_{}",
            daw_io::session::operation_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // Write a tiny deterministic WAV so Sampler tracks render fast with zero external SF2 needed.
        let sample_path = dir.join("tone.wav");
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 44100,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::create(&sample_path, spec).unwrap();
            for i in 0..2205 {
                let s = ((i as f32 * 0.08).sin() * 10000.0) as i16;
                w.write_sample(s).unwrap();
            }
            w.finalize().unwrap();
        }
        let dummy_sf2 = dir.join("dummy.sf2");
        std::fs::write(&dummy_sf2, b"").unwrap();

        // Build a 16-bar song with drums, repeated 4-bar bass pattern, and chords.
        let mut base = Project::default_project();
        base.project.name = "TwoBassTakes".into();
        base.project.bpm = 120.0;
        base.project.time_signature = [4, 4];
        let sampler = |pitch: u8| daw_core::project::Instrument::Sampler {
            pads: vec![serde_json::from_value(serde_json::json!({
                "pitch": pitch,
                "path": "tone.wav"
            }))
            .unwrap()],
        };
        base.tracks = vec![
            daw_core::project::Track {
                id: "drums".into(), name: "Drums".into(), track_type: TrackType::Drum,
                instrument: sampler(36), volume: 0.85, pan: 0.0, muted: false,
                patterns: vec!["p_drums".into()], effects: Default::default(), comments: vec![],
                volume_automation: vec![], modulators: vec![], clap_fx: vec![],
                tuning_cents: 0.0, pitch_bend_range_semitones: 2, input: None, freeze: None, sidechain_source: None,
            },
            daw_core::project::Track {
                id: "bass".into(), name: "Bass".into(), track_type: TrackType::Melodic,
                instrument: sampler(40), volume: 0.90, pan: 0.0, muted: false,
                patterns: vec!["p_bass".into()], effects: Default::default(), comments: vec![],
                volume_automation: vec![], modulators: vec![], clap_fx: vec![],
                tuning_cents: 0.0, pitch_bend_range_semitones: 2, input: None, freeze: None, sidechain_source: None,
            },
            daw_core::project::Track {
                id: "chords".into(), name: "Chords".into(), track_type: TrackType::Melodic,
                instrument: sampler(60), volume: 0.75, pan: 0.0, muted: false,
                patterns: vec!["p_chords".into()], effects: Default::default(), comments: vec![],
                volume_automation: vec![], modulators: vec![], clap_fx: vec![],
                tuning_cents: 0.0, pitch_bend_range_semitones: 2, input: None, freeze: None, sidechain_source: None,
            },
        ];
        base.patterns = vec![
            Pattern::PianoRoll(daw_core::project::PianoRollPattern {
                id: "p_drums".into(), name: "Drums".into(), bars: 4, ticks_per_bar: 480,
                notes: vec![Note { pitch: 36, tick: 0, duration: 120, vel: 100 }],
                swing: None, legato: false, legato_max_gap_ticks: None, legato_overlap_ticks: 0,
                cc_events: vec![], pitch_bends: vec![],
            }),
            Pattern::PianoRoll(daw_core::project::PianoRollPattern {
                id: "p_bass".into(), name: "Bass4".into(), bars: 4, ticks_per_bar: 480,
                notes: vec![
                    Note { pitch: 40, tick: 0, duration: 240, vel: 100 },
                    Note { pitch: 43, tick: 480, duration: 240, vel: 95 },
                    Note { pitch: 45, tick: 960, duration: 240, vel: 95 },
                    Note { pitch: 40, tick: 1440, duration: 240, vel: 100 },
                ],
                swing: None, legato: false, legato_max_gap_ticks: None, legato_overlap_ticks: 0,
                cc_events: vec![], pitch_bends: vec![],
            }),
            Pattern::PianoRoll(daw_core::project::PianoRollPattern {
                id: "p_chords".into(), name: "Chords4".into(), bars: 4, ticks_per_bar: 480,
                notes: vec![Note { pitch: 60, tick: 0, duration: 480, vel: 85 }],
                swing: None, legato: false, legato_max_gap_ticks: None, legato_overlap_ticks: 0,
                cc_events: vec![], pitch_bends: vec![],
            }),
        ];
        base.arrangement = vec![
            daw_core::project::ArrangementSlot { track: "drums".into(), pattern: "p_drums".into(), bar: 0, offset_ticks: 0, len_bars: Some(16), gain: 1.0 },
            daw_core::project::ArrangementSlot { track: "bass".into(), pattern: "p_bass".into(), bar: 0, offset_ticks: 0, len_bars: Some(16), gain: 1.0 },
            daw_core::project::ArrangementSlot { track: "chords".into(), pattern: "p_chords".into(), bar: 0, offset_ticks: 0, len_bars: Some(16), gain: 1.0 },
        ];

        let orig_chords_events = daw_core::project::phrase::capture_track_scheduled_events(&base, "chords", 16 * 480);
        let orig_bass_events = daw_core::project::phrase::capture_track_scheduled_events(&base, "bass", 16 * 480);

        let session = Arc::new(Mutex::new(daw_core::session::Session::new(base.clone()).unwrap()));
        session.lock().unwrap().project_directory = Some(dir.clone());
        let socket = dir.join("h3_h7.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let srv_session = Arc::clone(&session);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stop_srv.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = conn else { break };
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let req: daw_core::session::Request = serde_json::from_str(&line).unwrap();
                let mut resp = srv_session.lock().unwrap().execute(&req);
                resp.document_generation = Some(1);
                resp.applied_revision = resp.revision;
                resp.engine_status = "applied".into();
                serde_json::to_writer(&mut stream, &resp).unwrap();
                stream.write_all(b"\n").unwrap();
            }
        });

        let mut tools = DawTools::with_store(ProjectStore::live(socket.clone()).unwrap());
        tools.sf2_path = dummy_sf2;

        // 1. Create two bass takes over bars 8..12 (1-based 9..12) on the repeated bass pattern.
        let va: serde_json::Value = serde_json::from_str(
            &tools.create_variation(
                Some("bass_a".into()), "Bass A (octave up)".into(), "lifted".into(),
                vec!["bass".into()], vec![], 8, 12,
                vec!["drums".into(), "chords".into()], true,
            ).unwrap()
        ).unwrap();
        let vb: serde_json::Value = serde_json::from_str(
            &tools.create_variation(
                Some("bass_b".into()), "Bass B (space)".into(), "sparser".into(),
                vec!["bass".into()], vec![], 8, 12,
                vec!["drums".into(), "chords".into()], true,
            ).unwrap()
        ).unwrap();
        let base_hash_0 = va["base_hash"].as_str().unwrap().to_string();
        assert_eq!(base_hash_0, vb["base_hash"].as_str().unwrap());

        let ta: serde_json::Value = serde_json::from_str(
            &tools.transform_phrase(
                "bass_a".into(), "bass".into(),
                daw_core::project::phrase::PhraseTransform::Transpose { semitones: 5 },
            ).unwrap()
        ).unwrap();
        let draft_a_hash_0 = ta["draft_hash"].as_str().unwrap().to_string();
        tools.transform_phrase(
            "bass_b".into(), "bass".into(),
            daw_core::project::phrase::PhraseTransform::AddSpace { keep_every: 2, keep_downbeats: true },
        ).unwrap();

        // H4: diff_variation unblinded shows exact pitch change; blind mode hides identifying info.
        let diff_open: serde_json::Value = serde_json::from_str(&tools.diff_variation("bass_a".into(), false).unwrap()).unwrap();
        assert_eq!(diff_open["blind"], false);
        assert!(diff_open["changes"].as_array().unwrap().iter().any(|c| c.as_str().unwrap().contains("pitch") || c.as_str().unwrap().contains("added pattern")));
        let diff_blind: serde_json::Value = serde_json::from_str(&tools.diff_variation("bass_a".into(), true).unwrap()).unwrap();
        assert_eq!(diff_blind["blind"], true);
        assert_eq!(diff_blind["differences_hidden"], true);
        assert!(diff_blind["changes"].as_array().unwrap().is_empty());

        // H3: Controlled comparison renders base + both drafts, reuses on 2nd call, and retains last_valid on missing candidate.
        let cmp1: serde_json::Value = serde_json::from_str(
            &tools.compare_variations(vec!["bass_a".into(), "bass_b".into()], 1, false, 15.0, None, false).unwrap()
        ).unwrap();
        assert_eq!(cmp1["status"], "complete", "{cmp1}");
        assert_eq!(cmp1["range"], serde_json::json!([8, 13])); // 8..12 + 1 tail bar

        let cmp2: serde_json::Value = serde_json::from_str(
            &tools.compare_variations(vec!["bass_a".into(), "bass_b".into()], 1, false, 15.0, None, false).unwrap()
        ).unwrap();
        assert_eq!(cmp2["status"], "complete");
        assert_eq!(cmp2["base"]["reused"], true, "base render should be reused");
        assert!(cmp2["variations"].as_array().unwrap().iter().all(|v| v["reused"] == true), "draft renders should be reused");
        let valid_cmp_id = cmp2["last_valid_comparison"]["id"].as_str().unwrap().to_string();

        let cmp_inc: serde_json::Value = serde_json::from_str(
            &tools.compare_variations(vec!["bass_a".into(), "does_not_exist".into()], 1, false, 15.0, None, false).unwrap()
        ).unwrap();
        assert_eq!(cmp_inc["status"], "incomplete");
        assert_eq!(cmp_inc["last_valid_comparison"]["id"], valid_cmp_id, "last valid comparison must be retained");

        // H5: Musician edits drums while auditioning -> stale apply_revision MUST fail with conflict, leave song untouched, keep draft!
        {
            let mut s = session.lock().unwrap();
            let r = s.execute(&daw_core::session::Request {
                version: daw_core::session::PROTOCOL_VERSION,
                operation_id: "musician-drums".into(),
                expected_revision: Some(0),
                expected_document_generation: None,
                command: daw_core::session::Command::Batch {
                    label: "Musician drum edit".into(),
                    edits: vec![daw_core::session::Edit::Track {
                        id: "drums".into(), volume: Some(0.55), pan: None, muted: None,
                    }],
                },
            });
            assert!(r.error.is_none());
        }
        let stale_err: serde_json::Value = serde_json::from_str(
            &tools.apply_revision("bass_a".into(), base_hash_0.clone(), draft_a_hash_0.clone(), Some(0), "op-stale".into()).unwrap_err()
        ).unwrap();
        assert_eq!(stale_err["error_code"], "stale_base", "{stale_err}");
        assert_eq!(stale_err["draft_preserved"], true);
        assert!(stale_err["conflict_changes"].as_array().unwrap().iter().any(|c| c.as_str().unwrap().contains("Drums") && c.as_str().unwrap().contains("volume")));
        assert_eq!(session.lock().unwrap().revision, 1, "stale acceptance must change nothing");

        // H5: Rebuild bass_a against new base -> preserves drum edit and clears comparison!
        let reb: serde_json::Value = serde_json::from_str(&tools.rebuild_variation("bass_a".into(), None).unwrap()).unwrap();
        assert_eq!(reb["status"], "rebuilt");
        assert_eq!(reb["comparison_cleared"], true);
        let new_base_hash = reb["new_base_hash"].as_str().unwrap().to_string();
        let new_draft_hash = reb["new_draft_hash"].as_str().unwrap().to_string();

        // Attempting to apply before fresh comparison MUST be rejected.
        let nocmp_err: serde_json::Value = serde_json::from_str(
            &tools.apply_revision("bass_a".into(), new_base_hash.clone(), new_draft_hash.clone(), Some(1), "op-nocmp".into()).unwrap_err()
        ).unwrap();
        assert_eq!(nocmp_err["error_code"], "comparison_required");

        // Re-compare rebuilt bass_a.
        let cmp_reb: serde_json::Value = serde_json::from_str(
            &tools.compare_variations(vec!["bass_a".into()], 1, false, 15.0, None, false).unwrap()
        ).unwrap();
        assert_eq!(cmp_reb["status"], "complete");

        // Invalid final edit in draft is rejected and draft preserved for retry.
        {
            let mut st = tools.variations.lock().unwrap();
            st.get_mut("bass_a").unwrap().draft_project.project.bpm = 0.0;
        }
        let inv_err: serde_json::Value = serde_json::from_str(
            &tools.apply_revision("bass_a".into(), new_base_hash.clone(), new_draft_hash.clone(), Some(1), "op-inv".into()).unwrap_err()
        ).unwrap();
        assert_eq!(inv_err["error_code"], "invalid_edit");
        assert_eq!(inv_err["draft_preserved"], true);
        // Restore valid BPM and accept!
        {
            let mut st = tools.variations.lock().unwrap();
            st.get_mut("bass_a").unwrap().draft_project.project.bpm = 120.0;
        }
        let applied: serde_json::Value = serde_json::from_str(
            &tools.apply_revision("bass_a".into(), new_base_hash.clone(), new_draft_hash.clone(), Some(1), "op-accept-1".into()).unwrap()
        ).unwrap();
        assert_eq!(applied["status"], "applied");
        assert_eq!(applied["revision"], 2);
        assert_eq!(applied["one_undo_step"], true);
        assert!((session.lock().unwrap().project.tracks[0].volume - 0.55).abs() < 1e-6, "musician drum edit preserved");

        // Idempotent retry of same op-accept-1 succeeds without bumping revision.
        let replay: serde_json::Value = serde_json::from_str(
            &tools.apply_revision("bass_a".into(), new_base_hash.clone(), new_draft_hash.clone(), Some(1), "op-accept-1".into()).unwrap()
        ).unwrap();
        assert_eq!(replay["status"], "applied");
        assert_eq!(session.lock().unwrap().revision, 2);

        // One shared Undo reverts bass_a while keeping musician's drum edit and untouched chords!
        let undone = session.lock().unwrap().execute(&daw_core::session::Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: "undo-take".into(),
            expected_revision: Some(2),
            expected_document_generation: None,
            command: daw_core::session::Command::Undo,
        });
        assert!(undone.error.is_none());
        assert!((undone.project.tracks[0].volume - 0.55).abs() < 1e-6, "drum edit survives undo");
        assert_eq!(
            daw_core::project::phrase::capture_track_scheduled_events(&undone.project, "bass", 16 * 480),
            orig_bass_events,
            "original bass restored by single undo"
        );
        assert_eq!(
            daw_core::project::phrase::capture_track_scheduled_events(&undone.project, "chords", 16 * 480),
            orig_chords_events,
            "chords untouched throughout"
        );

        // H6: Save durable named versions, preview read-only, restore as one checked edit.
        let v1: serde_json::Value = serde_json::from_str(
            &tools.save_version(Some("v1-clean".into()), "Clean base".into(), "with drum edit".into(), None, Some([8, 12]), None).unwrap()
        ).unwrap();
        assert_eq!(v1["id"], "v1-clean");
        let v2: serde_json::Value = serde_json::from_str(
            &tools.save_version(Some("v2-bass-a".into()), "Bass A draft".into(), "transposed".into(), Some("v1-clean".into()), None, Some("bass_a".into())).unwrap()
        ).unwrap();
        assert_eq!(v2["parent_id"], "v1-clean");
        let listed: serde_json::Value = serde_json::from_str(&tools.list_versions().unwrap()).unwrap();
        assert_eq!(listed["versions"].as_array().unwrap().len(), 2);

        let rev_before_prev = session.lock().unwrap().revision;
        let prev_v2: serde_json::Value = serde_json::from_str(&tools.preview_version("v2-bass-a".into()).unwrap()).unwrap();
        assert_eq!(prev_v2["song_modified"], false);
        assert_eq!(session.lock().unwrap().revision, rev_before_prev, "preview must not mutate song");

        // Failed restore (missing version) preserves current song untouched.
        assert!(tools.restore_version("missing-ver".into(), new_base_hash.clone(), Some(rev_before_prev), "op-res-bad".into()).is_err());
        assert_eq!(session.lock().unwrap().revision, rev_before_prev);

        // Checked restore of v2-bass-a succeeds as one undoable batch.
        let cur_hash_now = daw_core::project::format::project_revision(&session.lock().unwrap().project).unwrap();
        let restored: serde_json::Value = serde_json::from_str(
            &tools.restore_version("v2-bass-a".into(), cur_hash_now, Some(rev_before_prev), "op-restore-v2".into()).unwrap()
        ).unwrap();
        assert_eq!(restored["status"], "applied");
        assert_eq!(restored["revision"], rev_before_prev + 1);

        // H7: Combine bars 8..12 from c1 (with sustained note at bar 12 beat 4) and bars 12..16 from c2.
        tools.create_variation(
            Some("c1".into()), "Comp 1".into(), "bars 9-12".into(),
            vec!["bass".into()], vec![], 8, 12, vec!["drums".into(), "chords".into()], true,
        ).unwrap();
        tools.create_variation(
            Some("c2".into()), "Comp 2".into(), "bars 13-16".into(),
            vec!["bass".into()], vec![], 12, 16, vec!["drums".into(), "chords".into()], true,
        ).unwrap();
        tools.transform_phrase(
            "c1".into(), "bass".into(),
            daw_core::project::phrase::PhraseTransform::ReplaceNotes {
                notes: vec![Note { pitch: 47, tick: 3 * 480 + 360, duration: 360, vel: 110 }],
            },
        ).unwrap();
        tools.transform_phrase(
            "c2".into(), "bass".into(),
            daw_core::project::phrase::PhraseTransform::ReplaceNotes {
                notes: vec![Note { pitch: 52, tick: 240, duration: 240, vel: 115 }],
            },
        ).unwrap();

        let comb: serde_json::Value = serde_json::from_str(
            &tools.combine_variations(
                Some("c12".into()),
                "Combined 9-16".into(),
                vec![
                    daw_core::project::phrase::CombineSlice { variation_id: "c1".into(), track_id: "bass".into(), start_bar: 8, end_bar: 12 },
                    daw_core::project::phrase::CombineSlice { variation_id: "c2".into(), track_id: "bass".into(), start_bar: 12, end_bar: 16 },
                ],
            ).unwrap()
        ).unwrap();
        assert_eq!(comb["variation_id"], "c12");
        assert_eq!(comb["source_draft_ids"], serde_json::json!(["c1", "c2"]));
        assert_eq!(comb["sources_preserved"], true);
        // Both source takes must still be open in list_variations!
        let all_vars: serde_json::Value = serde_json::from_str(&tools.list_variations().unwrap()).unwrap();
        let var_ids: Vec<&str> = all_vars["variations"].as_array().unwrap().iter().map(|v| v["variation_id"].as_str().unwrap()).collect();
        assert!(var_ids.contains(&"c1") && var_ids.contains(&"c2") && var_ids.contains(&"c12"), "{var_ids:?}");

        stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        server.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    fn two_songs(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        std::fs::create_dir_all(dir).unwrap();
        let (a, b) = (dir.join("alpha.daw.json"), dir.join("beta.daw.json"));
        let mut song = Project::default_project();
        song.project.name = "Alpha".into();
        daw_core::project::format::save(&song, &a).unwrap();
        song.project.name = "Beta".into();
        song.project.bpm = 77.0;
        daw_core::project::format::save(&song, &b).unwrap();
        (a, b)
    }

    fn listed_versions(tools: &DawTools) -> Vec<String> {
        let list: serde_json::Value = serde_json::from_str(&tools.list_versions().unwrap()).unwrap();
        list["versions"].as_array().unwrap().iter()
            .map(|v| v["manifest"]["id"].as_str().or(v["id"].as_str()).unwrap().to_owned()).collect()
    }

    #[test]
    fn versions_stay_with_their_song_in_a_shared_folder() {
        let dir = std::env::temp_dir().join(format!("daw-mcp-versions-{}", daw_io::session::operation_id()));
        let (a, b) = two_songs(&dir);
        let alpha = DawTools::new(a);
        alpha.save_version(Some("a1".into()), "Alpha take".into(), String::new(), None, None, None).unwrap();
        assert_eq!(listed_versions(&alpha), ["a1"]);

        let beta = DawTools::new(b.clone());
        let bytes = std::fs::read(&b).unwrap();
        let hash = daw_core::project::format::project_revision(&beta.store.load().unwrap()).unwrap();
        assert!(listed_versions(&beta).is_empty());
        assert!(beta.preview_version("a1".into()).is_err());
        let refused = beta.restore_version("a1".into(), hash.clone(), None, "r1".into()).unwrap_err();
        assert!(refused.contains("alpha.daw.json"), "{refused}");
        assert_eq!(std::fs::read(&b).unwrap(), bytes);

        // Older releases saved some versions without the song's file name. They stay usable.
        let manifest = dir.join("versions/a1/manifest.json");
        for owner in [serde_json::Value::Null, serde_json::json!("live.daw.json")] {
            let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
            json["source_project_file"] = owner;
            std::fs::write(&manifest, json.to_string()).unwrap();
            assert_eq!(listed_versions(&beta), ["a1"]);
            assert!(beta.preview_version("a1".into()).unwrap().contains("does not record which song"));
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn live_versions_record_the_open_song_and_stay_with_it() {
        let dir = std::env::temp_dir().join(format!("daw-mcp-lv-{}", daw_io::session::operation_id()));
        let (a, b) = two_songs(&dir);
        let load = |p: &std::path::Path| daw_core::project::format::load(p).unwrap();
        let sock = dir.join("s.sock");
        let (live, _rx) = daw_io::session::LiveSession::start_headless(load(&a), Some(&a), sock.clone()).unwrap();
        let tools = DawTools::with_store(crate::store::ProjectStore::live(sock.clone()).unwrap());
        let saved = tools.save_version(Some("a1".into()), "Alpha take".into(), String::new(), None, None, None).unwrap();
        assert!(saved.contains("alpha.daw.json"), "{saved}");
        assert_eq!(live.list_named_versions().unwrap().0.len(), 1, "the app sees it too");

        live.replace_document(&load(&b), Some(&b)).unwrap();
        let tools = DawTools::with_store(crate::store::ProjectStore::live(sock).unwrap());
        assert!(listed_versions(&tools).is_empty());
        let open = live.inspect().unwrap();
        assert!(tools.restore_version("a1".into(), open.project_hash.clone(), Some(open.revision), "r1".into()).is_err());
        assert_eq!(live.inspect().unwrap().project_hash, open.project_hash);
        drop(live);
        std::fs::remove_dir_all(&dir).ok();
    }
}
