//! daw-mcp: stdio MCP server over a live session or a .daw.json file.
//! Usage: daw-mcp --live or daw-mcp <song.daw.json>
//!
//! Every tool is a one-line wrapper over the sync `DawTools` core; a GUI
//! opened on the same file in JAM mode hears every edit live.

use daw_mcp::{
    store::ProjectStore,
    tools::{DawTools, NoteArg, StepRowArg},
};
use rmcp::{
    handler::server::{router::tool::ToolRouter, tool::ToolCallContext, wrapper::Parameters},
    model::*,
    schemars, tool, tool_handler, tool_router,
    service::RequestContext,
    ErrorData as McpError, RoleServer, ServerHandler, ServiceExt,
    transport::stdio,
};
use std::{path::PathBuf, sync::{Arc, Mutex}};

/// Tool failures become `isError` tool results (not protocol errors), so
/// the model always sees the actionable message.
fn reply(r: Result<String, String>) -> Result<CallToolResult, McpError> {
    Ok(match r {
        Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
        Err(e) => CallToolResult::error(vec![ContentBlock::text(e)]),
    })
}

async fn blocking(f: impl FnOnce() -> Result<String, String> + Send + 'static) -> Result<CallToolResult, McpError> {
    reply(blocking_result(f).await)
}

async fn blocking_result<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    let permit = daw_mcp::render_budget::global()
        .try_acquire_sync(daw_mcp::render_budget::BASELINE_WORKER_BYTES)?;
    tokio::task::spawn_blocking(move || { let _permit = permit; f() })
        .await
        .unwrap_or_else(|e| Err(format!("analysis worker failed: {e}")))
}

#[derive(Clone)]
struct DawServer {
    tools: Arc<DawTools>,
    automatic_session: Option<Arc<AutomaticSession>>,
    tool_router: ToolRouter<DawServer>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DocumentBinding {
    socket: PathBuf,
    document_generation: Option<u64>,
    project_directory: Option<PathBuf>,
}

#[derive(Default)]
struct AutomaticSession {
    selected: Mutex<Option<(DocumentBinding, Arc<DawTools>)>>,
}

impl AutomaticSession {
    fn tools(&self, inspect: bool) -> Result<Arc<DawTools>, String> {
        let sockets = daw_io::session::discover()
            .map_err(|error| format!("Could not discover live DAW sessions: {error}"))?;
        let socket = match sockets.as_slice() {
            [socket] => socket,
            [] => return Err("No live DAW session found. Open daw-ai and try again.".into()),
            _ => return Err("Multiple live DAW sessions found. Leave one open or select a socket with --list-sessions and --session.".into()),
        };
        let state = ProjectStore::inspect_socket(socket)?;
        let binding = DocumentBinding {
            socket: socket.clone(),
            document_generation: state.document_generation,
            project_directory: state.project_directory.clone(),
        };
        let mut selected = self.selected.lock().map_err(|_| "Could not lock the live DAW selection")?;
        if let Some((previous, base_tools)) = selected.as_ref() {
            if previous == &binding {
                let request_store = ProjectStore::from_live_inspect(socket.clone(), state, true)?;
                return Ok(Arc::new(base_tools.with_request_store(request_store)));
            }
            if !inspect {
                return Err("The live DAW session changed (open document changed). Call session_state or project_summary to check the open song before editing.".into());
            }
        }
        let base_store = ProjectStore::from_live_inspect(socket.clone(), state.clone(), false)?;
        let base_tools = Arc::new(DawTools::with_store(base_store));
        *selected = Some((binding, base_tools.clone()));
        let request_store = ProjectStore::from_live_inspect(socket.clone(), state, true)?;
        Ok(Arc::new(base_tools.with_request_store(request_store)))
    }
}

// ── Tool argument structs (doc comments become the JSON schema docs) ─────────

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct JobIdArg { id: String }
#[derive(serde::Deserialize, schemars::JsonSchema)]
struct JobStatusArgs {
    id: String,
    /// Optional bounded wait in seconds (0–30) for an active listening job to finish
    /// before returning. Omit or pass 0 to return immediately without waiting.
    wait_seconds: Option<f64>,
}
#[derive(serde::Deserialize, schemars::JsonSchema)]
struct RatingArg { id: String, score: u8, comment: String }
#[derive(serde::Deserialize, schemars::JsonSchema)]
struct CompareArg { a: String, b: String }
#[derive(serde::Deserialize, schemars::JsonSchema)]
struct HistoryArgs {
    /// Offset into render IDs sorted lexicographically (default 0).
    offset: Option<usize>,
    /// Reports per page, 1–100 (default 20).
    limit: Option<usize>,
}

impl DawServer {
    fn render_base(&self) -> Result<std::path::PathBuf, String> {
        if self.tools.store.live_socket.is_some() {
            self.tools.store.inspect_live()?.project_directory.ok_or_else(|| "live session has no project directory".into())
        } else {
            Ok(self.tools.store.path.parent().unwrap_or(std::path::Path::new(".")).to_path_buf())
        }
    }

    fn submit_listening_job(&self, args: ListeningJobArgs) -> Result<(String, PathBuf), String> {
        let ListeningJobArgs {
            render: a,
            dry,
            expected_revision,
            expected_document_generation,
        } = args;
        let (mut project, revision, document_generation, directory) =
            if self.tools.store.live_socket.is_some() {
                let state = self.tools.store.inspect_live()?;
                if let Some(exp_rev) = expected_revision {
                    if state.revision != exp_rev {
                        return Err(format!(
                            "revision_conflict: expected revision {exp_rev}, live session is at revision {}",
                            state.revision
                        ));
                    }
                }
                if let Some(exp_gen) = expected_document_generation {
                    if state.document_generation != Some(exp_gen) {
                        return Err(format!(
                            "document_generation_conflict: expected document_generation {exp_gen}, live session is at {:?}",
                            state.document_generation
                        ));
                    }
                }
                (
                    state.project,
                    Some(state.revision),
                    state.document_generation,
                    state.project_directory.unwrap_or_else(|| PathBuf::from(".")),
                )
            } else {
                if expected_revision.is_some() || expected_document_generation.is_some() {
                    return Err(
                        "expected_revision and expected_document_generation require a live session"
                            .into(),
                    );
                }
                (
                    self.tools.store.load()?,
                    None,
                    None,
                    self.tools
                        .store
                        .path
                        .parent()
                        .unwrap_or(std::path::Path::new("."))
                        .to_path_buf(),
                )
            };
        let source_project_hash =
            daw_core::project::format::project_revision(&project).map_err(|e| e.to_string())?;
        let solo_tracks = a.tracks.clone();
        if let Some(tracks) = a.tracks {
            for id in &tracks {
                if !project.tracks.iter().any(|t| &t.id == id) {
                    return Err(format!("missing track {id}"));
                }
            }
            for track in &mut project.tracks {
                track.muted |= !tracks.contains(&track.id);
            }
        }
        let range = if a.start_bar.is_some() || a.end_bar.is_some() {
            Some((
                a.start_bar.unwrap_or(0),
                a.end_bar.unwrap_or_else(|| project.song_bars()),
            ))
        } else {
            None
        };
        let id = daw_mcp::jobs::manager().submit_with_provenance(
            project,
            source_project_hash,
            solo_tracks,
            revision,
            document_generation,
            directory.clone(),
            self.tools.sf2_path.clone(),
            range,
            dry.unwrap_or(false),
        )?;
        Ok((id, directory))
    }
}


#[derive(serde::Deserialize, schemars::JsonSchema)]
struct InspectContextArgs {
    /// Optional list of track IDs to inspect (preserves project order; unknown IDs are reported in `missing_track_ids`).
    track_ids: Option<Vec<String>>,
    /// Optional start bar (0-based) for filtering clips, tempo points, and bar-scoped comments.
    start_bar: Option<u32>,
    /// Optional end bar (0-based, exclusive).
    end_bar: Option<u32>,
    /// Pagination offset into matching tracks (default 0).
    track_offset: Option<usize>,
    /// Max tracks returned per page, 1–64 (default 8).
    track_limit: Option<usize>,
    /// Pagination offset into matching comments (default 0).
    comment_offset: Option<usize>,
    /// Max comments returned per page, 1–64 (default 12).
    comment_limit: Option<usize>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct EditBatchArgs {
    /// Human/undo label describing this musical intention.
    label: String,
    /// Observed session revision (from `inspect_context` or `session_state`); stale revisions are rejected without auto-rebase.
    expected_revision: u64,
    /// Caller-supplied unique operation ID (idempotency key). Use a fresh ID when committing after a preview.
    operation_id: String,
    /// When true, validate and preview warnings without committing. Default false.
    preview: Option<bool>,
    /// 1–256 typed edits applied atomically as one undo step (`tempo`, `track`, `add_piano_roll`, `set_notes`, `place_clip`, `remove_clip`). Full project replacement is excluded.
    edits: Vec<daw_mcp::tools::BatchEditArg>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct JsonArg {
    /// The full project JSON document.
    json: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct TrackTypeArg {
    /// drum | melodic | audio
    track_type: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct TrackIdArg {
    track_id: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct SetTrackArgs {
    track_id: String,
    /// 0.0..=2.0; 1.0 is unity, 2.0 is approximately +6 dB.
    volume: Option<f32>,
    /// -1.0 (left) ..= 1.0 (right)
    pan: Option<f32>,
    muted: Option<bool>,
    name: Option<String>,
    /// GM program 0-127 (soundfont tracks).
    preset: Option<u8>,
    /// Path to a .sf2 (empty string = project default).
    soundfont: Option<String>,
    /// Constant detune in cents, -200..=200 (0 = 12-TET). Useful for matching
    /// a sample or a sung take that sits between the keys.
    tuning_cents: Option<f32>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct SamplerPadArgs {
    track_id: String,
    /// MIDI pitch that triggers this pad (GM drums: 36 kick, 38 snare, 42 hat).
    pitch: u8,
    /// .wav path, relative to the project file or absolute.
    path: String,
    /// Pad gain 0..=2 (default 1.0).
    gain: Option<f32>,
    /// true: the sample follows the note length (note-off fades it in ~30 ms),
    /// so one long sample covers every duration. false (default): one-shot.
    gate: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ModulatorsArgs {
    track_id: String,
    /// Array of {dest: cutoff|resonance|volume|pan, shape: sine|triangle|saw|square,
    /// rate_hz: 0..100, depth: 0..1, phase?: 0..1}. [] removes all LFOs.
    modulators: serde_json::Value,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct TempoArgs {
    /// Beats per minute, 20-400.
    bpm: f64,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct TimeSignatureArgs {
    /// Beats per bar, 1-16 (e.g. 7 for 7/4).
    numerator: u8,
    /// Beat unit: 2, 4, 8, or 16.
    denominator: u8,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct TempoChangesArgs {
    /// Ordered tempo change points [{tick, bpm, ramp?}]; tick is arrangement ticks, bpm 20-400, ramp=true linearly ramps from previous tempo. Empty clears.
    points: serde_json::Value,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct LegatoArgs {
    pattern_id: String,
    on: bool,
    /// Overlap past next note's onset in ticks (0-240; default 0). Use 8-20 for expressive bowing/wind overlap.
    overlap_ticks: Option<u16>,
    /// Maximum rest gap in ticks that legato will bridge (omit to preserve; e.g. 90 preserves intentional phrasing rests).
    max_gap_ticks: Option<u32>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct SwingArgs {
    /// 0.0 (straight) ..= 1.0 (triplet swing).
    amount: f32,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct StepsArgs {
    pattern_id: String,
    /// One row per drum sound.
    rows: Vec<StepRowArg>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct NotesArgs {
    pattern_id: String,
    /// Replaces the pattern's notes.
    notes: Vec<NoteArg>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct MiniNotationArgs {
    track_id: String,
    /// Mini-notation, e.g. "c3 e3 g3 c4" or "c3 . e3 g3" (. = rest); replaces
    /// the track's first pattern with these notes.
    source: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct PlaceClipArgs {
    track_id: String,
    pattern_id: String,
    /// Bar to place the clip at (0-based).
    bar: u32,
    /// Clip length in bars (pattern loops to fill); omit for natural length.
    len_bars: Option<u32>,
    /// Sub-bar start offset in ticks (120 per quarter note; bar length = project `ticks_per_bar`, e.g. 480 in 4/4, 360 in 3/4). Omit or 0 to start on the bar line.
    offset_ticks: Option<u32>,
    /// Per-clip gain multiplier (0.0..=2.0; default 1.0) for section-level dynamics.
    gain: Option<f32>,
    /// Clip targeting mode: "covering" (legacy default — removes any existing clips covering `bar`, including earlier multi-bar clips) or "exact" (targets exact `(track_id, bar, offset_ticks)` and preserves neighboring clips).
    targeting: Option<daw_mcp::tools::ClipTargeting>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ClipGainArgs {
    track_id: String,
    /// Bar the clip starts in (0-based).
    bar: u32,
    /// Gain multiplier (0.0..=2.0; 1.0 = unity).
    gain: f32,
    /// Sub-bar offset if disambiguating clips within the same bar.
    offset_ticks: Option<u32>,
    /// Clip targeting mode: "covering" (legacy default) or "exact" (requires an exact `(track_id, bar, offset_ticks)` match).
    targeting: Option<daw_mcp::tools::ClipTargeting>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct VolumeAutomationArgs {
    track_id: String,
    /// Ordered breakpoints [{tick, gain}] where tick is arrangement ticks (120 per quarter note; bar length = project `ticks_per_bar`) and gain is 0.0..=2.0 (empty clears).
    points: serde_json::Value,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct PatternCcArgs {
    pattern_id: String,
    /// MIDI CC points [{tick, cc, value}] inside the pattern; cc in {1=mod/vibrato, 11=expression, 64=sustain pedal, 74=brightness}, value 0..=127.
    events: serde_json::Value,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct PatternSwingArgs {
    pattern_id: String,
    /// Optional 8th-note swing 0.0..=1.0 for this pattern (omit or null to clear override).
    swing: Option<f32>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct TrackPitchBendRangeArgs {
    track_id: String,
    /// Pitch bend range in semitones (1..=24, default 2). Applied via GM RPN 0.
    semitones: u8,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct TrackSfzArgs {
    track_id: String,
    /// Path to an `.sfz` instrument file (relative to project/workspace root or absolute).
    path: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct PatternPitchBendsArgs {
    pattern_id: String,
    /// Pitch bend points [{tick, cents}] inside the pattern; cents in -2400.0..=2400.0 relative to track tuning_cents.
    events: serde_json::Value,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct AnalyzeMixArgs {
    /// Optional protagonist track id to compute per-bar 500-6000 Hz Lead-to-Accompaniment Ratio (LAR) and foreground burial warnings.
    lead_track_id: Option<String>,
    /// Optional start bar (0-based). When start_bar or end_bar is set, profiles only that window (warming up from bar 0); omit both to profile the whole song.
    start_bar: Option<u32>,
    /// Optional end bar (exclusive).
    end_bar: Option<u32>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct AnalyzeMelodyArgs {
    /// Track id of the melodic lead to inspect across arranged clips.
    track_id: String,
    /// Optional start bar (0-based).
    start_bar: Option<u32>,
    /// Optional end bar (exclusive).
    end_bar: Option<u32>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ClipOffsetArgs {
    track_id: String,
    /// Source bar the clip currently starts in (0-based).
    bar: u32,
    /// Destination start offset within the bar, in ticks (120 per quarter note; bar length = project `ticks_per_bar`, e.g. 480 in 4/4). Legacy "covering" mode folds whole bars into `bar`; "exact" mode requires `< ticks_per_bar`.
    offset_ticks: u32,
    /// Unambiguous source sub-bar offset in ticks when targeting="exact" (default 0).
    source_offset_ticks: Option<u32>,
    /// Optional destination bar (0-based) when targeting="exact" (defaults to `bar`).
    dest_bar: Option<u32>,
    /// Clip targeting mode: "covering" (legacy default) or "exact" (unambiguous source → destination move without silent overwrites).
    targeting: Option<daw_mcp::tools::ClipTargeting>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ClipAtArgs {
    track_id: String,
    /// Bar (0-based). In legacy "covering" mode removes every clip covering this bar; in "exact" mode targets `(track_id, bar, offset_ticks)`.
    bar: u32,
    /// Sub-bar offset in ticks when targeting="exact" (default 0).
    offset_ticks: Option<u32>,
    /// Clip targeting mode: "covering" (legacy default — removes any clip covering `bar`, including earlier multi-bar clips) or "exact" (removes only the exact `(track_id, bar, offset_ticks)` clip).
    targeting: Option<daw_mcp::tools::ClipTargeting>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ResizeClipArgs {
    track_id: String,
    bar: u32,
    len_bars: u32,
    /// Sub-bar offset in ticks when targeting="exact" (default 0).
    offset_ticks: Option<u32>,
    /// Clip targeting mode: "covering" (legacy default) or "exact" (targets exact `(track_id, bar, offset_ticks)` clip).
    targeting: Option<daw_mcp::tools::ClipTargeting>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct SamplerVariantsArgs {
    track_id: String,
    pitch: u8,
    /// Array of {path,min_velocity,max_velocity,gain?}. Ranges 1..127 must be
    /// disjoint or identical; equal ranges rotate takes. Max 32, [] clears them.
    variants: serde_json::Value,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct EffectsArgs {
    track_id: String,
    /// EffectChain fields to set, e.g. {"reverb": 0.3, "send_delay": 0.2,
    /// "drive": 0.1, "cutoff": 0.8, "eq_low_gain": 3.0}.
    params: serde_json::Value,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ReturnsArgs {
    /// Nested reverb/echo fields; any subset. Includes tone, pre-delay, tempo sync and echo modulation.
    params: serde_json::Value,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct SpatialPresetArgs { preset: String }

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ClapUidArgs { uid: String }

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct FindPatchesArgs {
    /// Words to match in the patch name or category ("" for all).
    query: String,
    /// Category folder, e.g. Basses, Pads, Leads, Percussion, Plucks, FX, Keys, Winds.
    category: Option<String>,
    /// Most results (default 20).
    limit: Option<usize>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct LoadPatchArgs {
    /// Patch path from find_patches.
    patch_path: String,
    /// Existing track to load onto; omit to create a new track for this sound.
    track_id: Option<String>,
    /// Name for a new track (defaults to the patch name), e.g. "Dusty Tom".
    name: Option<String>,
    /// Required to replace a named track's non-Surge instrument.
    replace: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ShapeSoundArgs {
    /// Surge XT slot uid (from load_patch / project_summary).
    uid: String,
    /// Controls to set: names from describe_sound; values are text in the
    /// readout's units ("800 Hz", "120 ms") or a number in the control's range.
    controls: serde_json::Map<String, serde_json::Value>,
}

#[derive(serde::Deserialize, schemars::JsonSchema, Clone, Copy)]
struct AuditionNoteArg {
    /// MIDI pitch (60 = middle C).
    pitch: u8,
    /// 1-127.
    velocity: u8,
    /// Start, ms from the phrase start.
    start_ms: u32,
    /// Length in ms.
    dur_ms: u32,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct AuditionArgs {
    uid: String,
    /// Built-in phrase: hit | note | chord | line (default note), in the song's key.
    kind: Option<String>,
    /// Explicit phrase instead of `kind` (at most 64 notes, 16 s).
    notes: Option<Vec<AuditionNoteArg>>,
    /// Octave of the phrase root (3 = MIDI 48-59; default 4). Lower for bass, higher for leads.
    octave: Option<i8>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct PrintArgs {
    uid: String,
    /// Built-in phrase to print (hit | note | chord | line) when no bar range is given.
    kind: Option<String>,
    /// Explicit phrase to print instead of `kind`.
    notes: Option<Vec<AuditionNoteArg>>,
    /// Print the track's own part from this bar (0-based) instead of a phrase.
    start_bar: Option<u32>,
    /// End bar (exclusive) of that part; default the song end.
    end_bar: Option<u32>,
    /// Bar to place the printed clip at (default start_bar or 0).
    at_bar: Option<u32>,
}

fn phrase_kind(kind: Option<String>) -> Result<Option<daw_core::audition::PhraseKind>, String> {
    kind.map(|k| serde_json::from_value(serde_json::Value::String(k.clone()))
        .map_err(|_| format!("unknown phrase kind '{k}' (hit | note | chord | line)")))
        .transpose()
}

fn audition_notes(notes: Option<Vec<AuditionNoteArg>>) -> Option<Vec<daw_core::audition::AuditionNote>> {
    notes.map(|v| v.into_iter().map(|n| daw_core::audition::AuditionNote {
        pitch: n.pitch, velocity: n.velocity, start_ms: n.start_ms, dur_ms: n.dur_ms,
    }).collect())
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct RevertSoundArgs {
    uid: String,
    /// Version number from sound_history.
    version: usize,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct LoopRegionArgs {
    start_bar: u32,
    /// Exclusive.
    end_bar: u32,
    /// Loop playback inside the region.
    enabled: Option<bool>,
    punch_in: Option<bool>,
    punch_out: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct AddAudioClipArgs {
    track_id: String,
    /// Path to a WAV or MP3 file.
    path: String,
    start_sec: f64,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ReampNamArgs {
    /// Dry mono WAV, relative to the project or absolute.
    input_path: String,
    /// New WAV path, relative to the project or absolute. Must not exist.
    output_path: String,
    /// Optional .nam override. Defaults to the project's saved capture.
    capture_path: Option<String>,
    /// Optional cabinet WAV path or built-in IR ID. Omit for full-rig captures.
    cabinet_ir: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct AudioClipArgs {
    /// Index from project_summary's audio-clips list.
    index: usize,
    move_to_sec: Option<f64>,
    gain: Option<f32>,
    len_sec: Option<f64>,
    /// Play clip backwards when true.
    reversed: Option<bool>,
    /// Squeeze (>1.0, faster) or expand (<1.0, slower), clamped 0.25..=4.0.
    playback_rate: Option<f32>,
    /// Preserve pitch when stretched (true) or tape varispeed (false).
    preserve_pitch: Option<bool>,
    fade_in_sec: Option<f64>,
    fade_out_sec: Option<f64>,
    /// Split clip into two contiguous clips at this timeline second.
    split_at_sec: Option<f64>,
    /// Duplicate clip immediately after its end.
    duplicate: Option<bool>,
    remove: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ClapAddArgs {
    track_id: String,
    /// Plugin id from list_clap_plugins (e.g. "org.surge-synth-team.surge-xt").
    plugin_id: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ClapRemoveArgs {
    track_id: String,
    /// Slot uid (e.g. "c1") from project_summary.
    uid: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ClapParamArgs {
    /// Slot uid (e.g. "c1").
    uid: String,
    param_id: u32,
    value: f64,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct RenderArgs {
    /// First bar (0-based); omit for the song start.
    start_bar: Option<u32>,
    /// End bar (exclusive); omit for the song end.
    end_bar: Option<u32>,
    /// Track ids to solo (all others muted in the render only).
    tracks: Option<Vec<String>>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ListenArgs {
    #[serde(flatten)]
    render: RenderArgs,
    /// When true, return technical measurements without creating a `renders/` directory or writing any WAV file. Defaults to false.
    metrics_only: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct CheckTracksArgs {
    /// Track IDs to check. Omit for every track in project order.
    track_ids: Option<Vec<String>>,
    /// First bar, zero-based. Defaults to 0.
    start_bar: Option<u32>,
    /// Exclusive end bar. Defaults to start_bar + 8. Maximum span is 32 bars.
    end_bar: Option<u32>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ListenTrackArgs {
    track_id: String,
    /// Start bar of the excerpt, zero-based. Defaults to 0.
    start_bar: Option<u32>,
    /// Excerpt duration, 0.25–6 seconds. Defaults to 3.
    duration_seconds: Option<f64>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ListeningJobArgs {
    #[serde(flatten)]
    render: RenderArgs,
    /// Bypass DAW inserts and shared effects in the render snapshot. Instrument
    /// envelopes and plugin-internal effects remain active. Defaults to false.
    dry: Option<bool>,
    /// Optional live session revision to verify before queuing the render.
    expected_revision: Option<u64>,
    /// Optional live document generation to verify before queuing the render.
    expected_document_generation: Option<u64>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ListenSectionArgs {
    #[serde(flatten)]
    job: ListeningJobArgs,
    /// Bounded wait in seconds (0–30) for the durable listening job to finish before returning. Defaults to 15.
    wait_seconds: Option<f64>,
    /// When true (default), attach a short WAV excerpt from the completed render as an MCP audio block (no rerender, no base64 in text). Pass false for text-only clients.
    include_audio: Option<bool>,
    /// Excerpt start offset in seconds from the start of the rendered section. Defaults to 0.
    excerpt_offset_seconds: Option<f64>,
    /// Excerpt duration in seconds (0.25–6). Defaults to 3 (clamped to the rendered length if shorter).
    excerpt_duration_seconds: Option<f64>,
    /// Preserve 2-channel stereo in the returned audio excerpt (true by default) or fold to mono (false).
    stereo: Option<bool>,
}

#[derive(Default, serde::Deserialize, schemars::JsonSchema)]
struct CompositionGuideArgs {
    /// Optional focused section: `overview`, `listening`, `admin`, `melody`, `groove`, `texture`, `sound_design`, `mix_repair`, `sustained_leads`, `performance`, `research`, or `all` (default: full guide).
    #[serde(default)]
    section: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct AuditionExcerptArgs {
    /// Completed listening job ID.
    id: String,
    /// Seconds from the start of the render, including a range render.
    offset_seconds: f64,
    /// Excerpt duration, 0.25–6 seconds.
    duration_seconds: f64,
    /// Optional: set true to return a 2-channel stereo WAV excerpt instead of the default mono fold.
    stereo: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct PrepareAuditionArgs {
    /// First completed listening job ID.
    first: String,
    /// Second completed listening job ID with the same range and settings.
    second: String,
    /// Seconds from the start of both renders.
    offset_seconds: f64,
    /// Equal excerpt duration, 5–30 seconds.
    duration_seconds: f64,
    /// A focused question the listener can answer, without revealing the variants.
    question: String,
    /// Comparison mode: `controlled` (default, enforces matching provenance unless named in `allowed_variable`) or `free` (surfaces mismatches without blocking).
    mode: Option<daw_mcp::audition::ComparisonMode>,
    /// Optional intentional variable allowed to differ in controlled mode (`"dry_wet"`, `"tempo"`, `"selection"`, `"assets"`).
    allowed_variable: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ClipRefArg {
    track_id: String,
    bar: u32,
    #[serde(default)]
    offset_ticks: u32,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct CreateVariationArgs {
    /// Optional explicit variation ID (auto-generated if omitted).
    id: Option<String>,
    /// Short human label (e.g. "More melodic", "More space").
    label: String,
    /// Musical intent or brief for this variation.
    #[serde(default)]
    prompt: String,
    /// Exact target track IDs this draft may edit.
    track_ids: Vec<String>,
    /// Optional exact clip references `(track_id, bar, offset_ticks)` bound to this draft.
    #[serde(default)]
    clip_refs: Vec<ClipRefArg>,
    /// Start bar (0-based, inclusive).
    start_bar: u32,
    /// End bar (0-based, exclusive).
    end_bar: u32,
    /// Tracks guaranteed to remain event-identical to the base project.
    #[serde(default)]
    protected_track_ids: Vec<String>,
    /// Keep target tracks' scheduled events outside `[start_bar, end_bar)` identical (default true).
    preserve_outside_range: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct VariationIdArg {
    /// Variation draft ID returned by `create_variation`.
    id: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct CcPointArg {
    tick: u32,
    cc: u8,
    value: u8,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct PitchBendPointArg {
    tick: u32,
    cents: f32,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
enum PhraseTransformArg {
    /// Replace all notes inside `[start_bar, end_bar)` (0-based ticks relative to `start_bar`).
    ReplaceNotes { notes: Vec<NoteArg> },
    /// Transpose all notes inside the isolated selection by `semitones` (-48..=48).
    Transpose { semitones: i8 },
    /// Thin notes inside the selection to add space (keep every `keep_every`-th note).
    AddSpace {
        keep_every: usize,
        keep_downbeats: Option<bool>,
    },
    /// Scale velocities inside the isolated selection by `factor` (0.1..=2.0).
    ScaleVelocity { factor: f32 },
    /// Replace CC events inside the isolated selection.
    SetCc { cc_events: Vec<CcPointArg> },
    /// Replace pitch bends inside the isolated selection.
    SetPitchBends { pitch_bends: Vec<PitchBendPointArg> },
    /// K6 · Apply an extracted groove template with independent timing and velocity strengths (0.0..=1.0).
    ApplyGroove {
        template: serde_json::Value,
        timing_strength: f32,
        velocity_strength: f32,
    },
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct TransformPhraseArgs {
    /// Variation draft ID returned by `create_variation`.
    variation_id: String,
    /// Target track ID (must be in the variation's `track_ids`).
    track_id: String,
    /// Phrase transformation to apply strictly to the isolated `[start_bar, end_bar)` pattern.
    transform: PhraseTransformArg,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct CompareVariationsArgs {
    /// 1 or 2 variation draft IDs to compare against their shared immutable base.
    variation_ids: Vec<String>,
    /// Extra release/reverb tail bars appended after the selection end (default 1, clamped to song end).
    tail_bars: Option<u32>,
    /// Render dry (bypassing DAW inserts and returns) for all candidates equally. Defaults to false.
    dry: Option<bool>,
    /// Bounded wait per candidate render in seconds (0.5–30, default 15).
    wait_seconds: Option<f64>,
    /// Optional blind listening question when preparing loudness-matched FFmpeg pairs.
    question: Option<String>,
    /// When true and excerpt >= 5s, also prepare loudness-matched blind A/B WAV pairs via FFmpeg. Defaults to false.
    prepare_blind_pair: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct DiffVariationArgs {
    /// Variation draft ID to diff against its immutable base.
    variation_id: String,
    /// When true, hides all identifying differences during blind voting until a choice is recorded. Defaults to false.
    blind: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ApplyRevisionArgs {
    /// Compared variation draft ID to commit as one checked batch or conditional file save.
    variation_id: String,
    /// Required immutable base project hash that was compared.
    expected_base_hash: String,
    /// Required draft project hash that was compared.
    expected_draft_hash: String,
    /// Optional observed live session revision (defaults to the draft's pinned base_revision).
    expected_revision: Option<u64>,
    /// Caller-supplied unique operation ID (idempotency key).
    operation_id: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct RebuildTransformStepArg {
    track_id: String,
    transform: PhraseTransformArg,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct RebuildVariationArgs {
    /// Existing (e.g. stale) variation draft ID to rebase onto the current song.
    variation_id: String,
    /// Optional override transforms to replay on the new base; when omitted, replays the draft's recorded transforms.
    transforms: Option<Vec<RebuildTransformStepArg>>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct SaveVersionArgs {
    /// Optional stable version ID (ASCII letters/digits/`-`/`_`, 1–64 chars). Auto-generated if omitted.
    id: Option<String>,
    /// Human-readable version name (e.g. "Chorus bass take A").
    name: String,
    /// Optional descriptive notes.
    notes: Option<String>,
    /// Optional parent version ID.
    parent_id: Option<String>,
    /// Optional zero-based `[start_bar, end_bar]` source range.
    source_range: Option<[u32; 2]>,
    /// Optional variation draft ID to snapshot instead of the current open song.
    variation_id: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct VersionIdArg {
    /// Stable durable version ID.
    id: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct RestoreVersionArgs {
    /// Stable durable version ID to restore as one checked undoable edit.
    id: String,
    /// Observed current song hash (`project_revision`) before restoring.
    expected_base_hash: String,
    /// Optional observed live session revision.
    expected_revision: Option<u64>,
    /// Caller-supplied unique operation ID (idempotency key).
    operation_id: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct CombineSliceArg {
    /// Source variation draft ID.
    variation_id: String,
    /// Target track ID to extract from this draft.
    track_id: String,
    /// Inclusive zero-based start bar (e.g. 8 for bar 9).
    start_bar: u32,
    /// Exclusive zero-based end bar (e.g. 12 for bars 9–12).
    end_bar: u32,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct CombineVariationsArgs {
    /// Optional ID for the combined third variation draft.
    id: Option<String>,
    /// Human-readable label for the combined take.
    label: String,
    /// Non-overlapping bar slices from compatible source drafts sharing the same base.
    slices: Vec<CombineSliceArg>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ClaimCueArgs {
    /// Unique identifier for the opt-in client bridge claiming Studio Room cues.
    client_id: String,
    /// Return only the claim and revision metadata, omitting the queue.
    #[serde(default)]
    compact: bool,
    /// Optional specific cue ID to claim; omits to claim the oldest queued cue.
    cue_id: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ReturnCueDraftArgs {
    /// Unique reply ID for idempotent duplicate-reply deduplication.
    reply_id: String,
    /// Cue ID being answered.
    cue_id: String,
    /// Client bridge ID that claimed the cue.
    client_id: String,
    /// Actor label recorded in shared history if kept (e.g. "player:bass (ai)").
    actor: String,
    /// Human-readable take label shown in the shared A/B overlay.
    label: String,
    /// Pinned base revision from the claimed cue.
    base_revision: u64,
    /// Pinned base project hash from the claimed cue.
    base_hash: String,
    /// Compact alternative to edits. One compose part for this player and occurrence.
    part: Option<daw_core::composition::Part>,
    /// 1–256 typed edits validated strictly against the cued player, range, and locks.
    #[serde(default)]
    edits: Vec<daw_mcp::tools::BatchEditArg>,
    /// Optional structured diff summary shown in the A/B overlay.
    diff_summary: Option<Vec<String>>,
    /// Optional controlled comparison render ID for this draft.
    compared_render_id: Option<String>,
    /// Optional controlled comparison base render ID.
    compared_base_render_id: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct CancelCueArgs {
    cue_id: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct SectionMarkerArg {
    id: String,
    name: String,
    start_tick: u32,
    end_tick: u32,
    pulse: Option<String>,
    #[serde(default)]
    foreground_track_ids: Vec<String>,
    intended_energy: Option<f32>,
    #[serde(default)]
    transition_notes: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct SetSectionsArgs {
    sections: Vec<SectionMarkerArg>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ChordChangeArg {
    tick: u32,
    symbol: String,
    duration_ticks: Option<u32>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct SetChordsArgs {
    chords: Vec<ChordChangeArg>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct CompareReferenceArgs {
    /// Path to WAV or MP3 reference audio (project-relative or absolute).
    reference_path: String,
    /// Start offset in seconds inside the reference audio (default 0.0).
    reference_offset_sec: Option<f64>,
    /// Inclusive zero-based start bar in the project.
    start_bar: u32,
    /// Exclusive zero-based end bar in the project.
    end_bar: u32,
    /// Optional musical brief to focus the audition question.
    brief: Option<String>,
    /// When true, writes level-matched preview WAV copies under renders/ without touching originals.
    write_previews: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ReviewSectionArgs {
    start_bar: u32,
    end_bar: u32,
    lead_track_id: Option<String>,
    brief: Option<String>,
    /// When false (default), runs fast text-only symbolic/measurement review without rendering audio.
    include_render: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ProtectedPickupArg {
    track_id: String,
    start_tick: u32,
    end_tick: u32,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct CoordinateBandCueArgs {
    id: Option<String>,
    label: String,
    start_bar: u32,
    end_bar: u32,
    #[serde(default)]
    protected_track_ids: Vec<String>,
    protected_pickup: Option<ProtectedPickupArg>,
    proposals: Vec<daw_mcp::ensemble::BandPlayerProposal>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ProducerDecisionArgs {
    id: Option<String>,
    start_bar: u32,
    end_bar: u32,
    #[serde(default)]
    protected_track_ids: Vec<String>,
    decision: daw_mcp::ensemble::ProducerMove,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct MixDecisionArgs {
    id: Option<String>,
    start_bar: u32,
    end_bar: u32,
    proposal: daw_mcp::ensemble::MixDecisionProposal,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct RecordPreferenceArgs {
    choice_id: Option<String>,
    /// Role scope (SR9): e.g. "player:drums", "producer", "engineer".
    role: String,
    passage_bars: [u32; 2],
    question: String,
    render_a_id: String,
    render_b_id: String,
    outcome: daw_mcp::preferences::ChoiceOutcome,
    listener_words: String,
    /// Must be true to persist (defaults to true for this explicit recording tool).
    opt_in: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct EditPreferenceArgs {
    choice_id: String,
    new_summary: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct PromotePreferenceArgs {
    choice_id: String,
    target_scope: daw_mcp::preferences::PreferenceScope,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ForgetPreferenceArgs {
    choice_id: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ExtractGrooveArgs {
    track_id: String,
    start_bar: u32,
    end_bar: u32,
    /// Grid steps per bar (default 16).
    grid_steps_per_bar: Option<u32>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct TranscribeAudioClipArgs {
    audio_track_id: String,
    sample_rate: Option<u32>,
    /// Optional name for a materialized separate MIDI track variation draft.
    materialize_name: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct FollowMidiPassArgs {
    id: Option<String>,
    #[serde(flatten)]
    request: daw_mcp::ensemble::FollowMidiRequest,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct FollowAudioTakeArgs {
    id: Option<String>,
    #[serde(flatten)]
    request: daw_mcp::ensemble::FollowAudioRequest,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct FreezeTrackArgs {
    track_id: String,
    tail_sec: Option<f64>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ThawTrackArgs {
    track_id: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct SetTrackSidechainArgs {
    track_id: String,
    /// Source track ID feeding this track's compressor detector, or null to clear.
    source_track_id: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ScheduleBandEntryArgs {
    id: String,
    client_id: String,
    label: String,
    document_id: String,
    document_generation: u64,
    base_revision: u64,
    transport_generation: u64,
    eligible_boundaries: Vec<u32>,
    #[serde(default)]
    requires_pause: bool,
    payload_hash: String,
    variation_id: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct SetHoldBandArgs {
    hold: bool,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct KeepLastHeardPassArgs {
    operation_id: Option<String>,
}

fn convert_phrase_transform(arg: PhraseTransformArg) -> daw_core::project::phrase::PhraseTransform {
    match arg {
        PhraseTransformArg::ReplaceNotes { notes } => {
            daw_core::project::phrase::PhraseTransform::ReplaceNotes {
                notes: notes
                    .into_iter()
                    .map(|n| daw_core::project::Note {
                        pitch: n.pitch,
                        tick: n.tick,
                        duration: n.duration,
                        vel: n.vel,
                    })
                    .collect(),
            }
        }
        PhraseTransformArg::Transpose { semitones } => {
            daw_core::project::phrase::PhraseTransform::Transpose { semitones }
        }
        PhraseTransformArg::AddSpace {
            keep_every,
            keep_downbeats,
        } => daw_core::project::phrase::PhraseTransform::AddSpace {
            keep_every,
            keep_downbeats: keep_downbeats.unwrap_or(true),
        },
        PhraseTransformArg::ScaleVelocity { factor } => {
            daw_core::project::phrase::PhraseTransform::ScaleVelocity { factor }
        }
        PhraseTransformArg::SetCc { cc_events } => {
            daw_core::project::phrase::PhraseTransform::SetCc {
                cc_events: cc_events
                    .into_iter()
                    .map(|c| daw_core::project::CcPoint {
                        tick: c.tick,
                        cc: c.cc,
                        value: c.value,
                    })
                    .collect(),
            }
        }
        PhraseTransformArg::SetPitchBends { pitch_bends } => {
            daw_core::project::phrase::PhraseTransform::SetPitchBends {
                pitch_bends: pitch_bends
                    .into_iter()
                    .map(|pb| daw_core::project::PitchBendPoint {
                        tick: pb.tick,
                        cents: pb.cents,
                    })
                    .collect(),
            }
        }
        PhraseTransformArg::ApplyGroove {
            template,
            timing_strength,
            velocity_strength,
        } => {
            let parsed: daw_core::project::phrase::GrooveTemplate =
                serde_json::from_value(template).unwrap_or(daw_core::project::phrase::GrooveTemplate {
                    track_id: String::new(),
                    start_bar: 0,
                    end_bar: 1,
                    grid_steps_per_bar: 0,
                    timing_source: daw_core::project::phrase::GrooveTimingSource::AuthoredTicks,
                    playback_swing_active: false,
                    mean_velocity: None,
                    total_events: 0,
                    steps: Vec::new(),
                });
            daw_core::project::phrase::PhraseTransform::ApplyGroove {
                template: parsed,
                timing_strength,
                velocity_strength,
            }
        }
    }
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ListeningFeedbackArgs {
    /// Optional render job IDs whose choices/ratings should be included. When omitted, scopes to the current project's hash and title.
    render_ids: Option<Vec<String>>,
    /// Pagination offset into sorted matching entries (default 0).
    offset: Option<usize>,
    /// Entries per page, 1–100 (default 20).
    limit: Option<usize>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct AuditionChoiceArgs {
    /// ID returned by prepare_audition.
    id: String,
    /// The musician's own A/B preference.
    preference: daw_mcp::audition::Preference,
    /// The musician's own comment, ideally pointing to a specific phrase or sound.
    comment: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct WavPathArgs {
    /// Path to any WAV (e.g. a recorded take).
    path: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct DiffArgs {
    /// Path to another .daw.json to compare against (the "before" version).
    other_path: String,
}

#[tool_router]
impl DawServer {
    fn new(tools: DawTools, automatic: bool) -> Self {
        Self {
            tools: Arc::new(tools),
            automatic_session: automatic.then(|| Arc::new(AutomaticSession::default())),
            tool_router: Self::tool_router(),
        }
    }

    #[tool(description = "Start a bounded background listening job for an immutable project revision. Optionally pin expected_revision and expected_document_generation in live mode before queuing work. Returns job id; wait via job_status(wait_seconds=...) or cancel_job. Artifacts include WAV, project snapshot and provenance report. Does not block live edits.")]
    fn start_listen(&self, Parameters(args): Parameters<ListeningJobArgs>) -> Result<CallToolResult, McpError> {
        reply(self.submit_listening_job(args).map(|(id, _)| id))
    }
    #[tool(description = "Get progress, errors, structured listening measurements and revision-linked artifacts for a listening job. Pass wait_seconds (0–30) to wait boundedly for completion without polling; returns progress plus retry_after_ms on timeout.")]
    async fn job_status(&self, Parameters(a): Parameters<JobStatusArgs>) -> Result<CallToolResult, McpError> {
        let base = self.render_base();
        let id = a.id;
        let wait_seconds = a.wait_seconds;
        let res = tokio::task::spawn_blocking(move || {
            let report = daw_mcp::jobs::manager().status_in_wait(&base?, &id, wait_seconds)?;
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
        })
        .await
        .unwrap_or_else(|e| Err(format!("job_status worker failed: {e}")));
        reply(res)
    }

    #[tool(description = "Start a durable revision-linked listening job (optionally pinned to expected_revision and expected_document_generation), wait up to wait_seconds (default 15, max 30) without blocking live edits, and when complete optionally return a short stereo WAV excerpt from the stored render without rerendering or embedding base64 in text. Pass include_audio=false for text-only clients.")]
    async fn listen_section(&self, Parameters(a): Parameters<ListenSectionArgs>) -> Result<CallToolResult, McpError> {
        let wait_seconds = a.wait_seconds.unwrap_or(15.0);
        if !wait_seconds.is_finite() || !(0.0..=30.0).contains(&wait_seconds) {
            return reply(Err("wait_seconds must be finite and in 0–30".into()));
        }
        let include_audio = a.include_audio.unwrap_or(true);
        let offset = a.excerpt_offset_seconds.unwrap_or(0.0);
        if !offset.is_finite() || offset < 0.0 {
            return reply(Err("excerpt_offset_seconds must be finite and nonnegative".into()));
        }
        if let Some(dur) = a.excerpt_duration_seconds {
            if !dur.is_finite() || !(0.25..=6.0).contains(&dur) {
                return reply(Err("excerpt_duration_seconds must be finite and in 0.25–6".into()));
            }
        }
        let stereo = a.stereo.unwrap_or(true);
        let (job_id, base) = match self.submit_listening_job(a.job) {
            Ok(pair) => pair,
            Err(err) => return reply(Err(err)),
        };
        let requested_duration = a.excerpt_duration_seconds;
        let res = tokio::task::spawn_blocking(move || -> Result<(serde_json::Value, Option<Vec<u8>>), String> {
            let report = daw_mcp::jobs::manager().status_in_wait(&base, &job_id, Some(wait_seconds))?;
            let mut audio_bytes: Option<Vec<u8>> = None;
            let mut excerpt_meta = serde_json::json!({
                "included_audio": false,
                "stereo": stereo,
            });
            if report.state == "completed" && include_audio {
                let wav_duration = report
                    .artifacts
                    .iter()
                    .find(|p| p.file_name().is_some_and(|n| n == "audio.wav"))
                    .and_then(|p| daw_core::audio::wav_duration_sec(p).ok());
                let resolved_dur = match requested_duration {
                    Some(d) => Some(d),
                    None => wav_duration
                        .map(|total| (total - offset).min(3.0))
                        .filter(|&avail| avail >= 0.25),
                };
                if let Some(dur) = resolved_dur {
                    let bytes = daw_mcp::audition::preview_with_channels(&report, offset, dur, stereo)
                        .map_err(|e| e.to_string())?;
                    excerpt_meta = serde_json::json!({
                        "included_audio": true,
                        "offset_seconds": offset,
                        "duration_seconds": dur,
                        "stereo": stereo,
                    });
                    audio_bytes = Some(bytes);
                } else {
                    excerpt_meta = serde_json::json!({
                        "included_audio": false,
                        "stereo": stereo,
                        "reason": "rendered section is shorter than 0.25s from offset",
                    });
                }
            }
            let payload = serde_json::json!({
                "job_id": report.id,
                "state": report.state,
                "progress": report.progress,
                "retry_after_ms": report.retry_after_ms,
                "project_hash": report.project_hash,
                "session_revision": report.session_revision,
                "document_generation": report.document_generation,
                "range": report.range,
                "dry": report.dry,
                "artifacts": report.artifacts,
                "analysis": report.analysis,
                "error": report.error,
                "excerpt": excerpt_meta,
            });
            Ok((payload, audio_bytes))
        })
        .await
        .unwrap_or_else(|e| Err(format!("listen_section worker failed: {e}")));

        match res {
            Ok((payload, Some(bytes))) => {
                let text = match serde_json::to_string_pretty(&payload) {
                    Ok(t) => t,
                    Err(e) => return reply(Err(e.to_string())),
                };
                use base64::Engine;
                let audio = ContentBlock::audio(
                    base64::engine::general_purpose::STANDARD.encode(bytes),
                    "audio/wav",
                );
                Ok(CallToolResult::success(vec![ContentBlock::text(text), audio]))
            }
            Ok((payload, None)) => {
                reply(serde_json::to_string_pretty(&payload).map_err(|e| e.to_string()))
            }
            Err(err) => reply(Err(err)),
        }
    }
    #[tool(description = "Record the musician's own 1–5 rating and comment for a completed listening job. Do not invent ratings on their behalf.")]
    fn rate_render(&self, Parameters(a): Parameters<RatingArg>) -> Result<CallToolResult, McpError> {
        reply(self.render_base().and_then(|base| daw_mcp::jobs::manager().rate_in(&base, &a.id, a.score, &a.comment)).map(|p| p.display().to_string()))
    }
    #[tool(description = "Compare two completed revision-linked renders with matching settings. Returns audio artifact paths and structured diagnostics for A/B listening; metrics do not measure musical quality.")]
    fn compare_renders(&self, Parameters(a): Parameters<CompareArg>) -> Result<CallToolResult, McpError> {
        reply(self.render_base().and_then(|base| daw_mcp::jobs::manager().compare_in(&base, &a.a, &a.b)).and_then(|v| serde_json::to_string_pretty(&v).map_err(|e| e.to_string())))
    }

    #[tool(description = "Return a short WAV from a completed render as MCP audio (mono fold by default; pass stereo=true to preserve stereo channels and inspect phase cancellation). Use an audio-capable client/model to judge the sound; text-only clients should offer the WAV to the musician.")]
    async fn audition_excerpt(&self, Parameters(a): Parameters<AuditionExcerptArgs>) -> Result<CallToolResult, McpError> {
        let base = self.render_base();
        let stereo = a.stereo.unwrap_or(false);
        match blocking_result(move || {
            let report = daw_mcp::jobs::manager().status_in(&base?, &a.id)?;
            let bytes = daw_mcp::audition::preview_with_channels(&report, a.offset_seconds, a.duration_seconds, stereo)
                .map_err(|e| e.to_string())?;
            Ok((report, bytes))
        }).await {
            Ok((report, bytes)) => {
                use base64::Engine;
                let audio = ContentBlock::audio(
                    base64::engine::general_purpose::STANDARD.encode(bytes),
                    "audio/wav",
                );
                let paths = report.artifacts.iter().map(|path| path.display().to_string()).collect::<Vec<_>>().join(", ");
                let kind = if stereo { "Stereo" } else { "Mono" };
                Ok(CallToolResult::success(vec![ContentBlock::text(format!("{kind} excerpt from render {}. Full render artifacts: {paths}", report.id)), audio]))
            }
            Err(error) => reply(Err(error)),
        }
    }

    #[tool(description = "Prepare two stereo WAVs for a listener to compare. Uses the same excerpt from two completed renders, checks provenance (controlled mode by default, or free mode / explicit allowed_variable), matches integrated loudness within 0.5 LU with gain only (<= -2 dBTP) and randomizes A/B without revealing the mapping. Requires FFmpeg.")]
    async fn prepare_audition(&self, Parameters(a): Parameters<PrepareAuditionArgs>) -> Result<CallToolResult, McpError> {
        let base = self.render_base();
        let mode = a.mode.unwrap_or_default();
        let allowed_variable = a.allowed_variable;
        blocking(move || {
            let base = base?;
            let jobs = daw_mcp::jobs::manager();
            let first = jobs.status_in(&base, &a.first)?;
            let second = jobs.status_in(&base, &a.second)?;
            let pair = daw_mcp::audition::prepare_with_options(
                &base,
                first,
                second,
                a.offset_seconds,
                a.duration_seconds,
                a.question,
                mode,
                allowed_variable,
            )
            .map_err(|e| e.to_string())?;
            serde_json::to_string_pretty(&pair).map_err(|e| e.to_string())
        }).await
    }

    #[tool(description = "Create an immutable-base AI Take / variation draft bound to the current song, revision/hash, track/clip targets, bar range [start_bar, end_bar), and protected constraints — without editing the song, saved file, or undo stack.")]
    fn create_variation(&self, Parameters(a): Parameters<CreateVariationArgs>) -> Result<CallToolResult, McpError> {
        let clip_refs = a
            .clip_refs
            .into_iter()
            .map(|c| daw_core::session::ClipRef {
                track_id: c.track_id,
                bar: c.bar,
                offset_ticks: c.offset_ticks,
            })
            .collect();
        reply(self.tools.create_variation(
            a.id,
            a.label,
            a.prompt,
            a.track_ids,
            clip_refs,
            a.start_bar,
            a.end_bar,
            a.protected_track_ids,
            a.preserve_outside_range.unwrap_or(true),
        ))
    }

    #[tool(description = "List active variation drafts with their target tracks, bar ranges, hashes, and whether the open song has changed (stale).")]
    fn list_variations(&self) -> Result<CallToolResult, McpError> {
        reply(self.tools.list_variations())
    }

    #[tool(description = "Discard a variation draft without touching the song, saved file bytes, or undo stack.")]
    fn discard_variation(&self, Parameters(a): Parameters<VariationIdArg>) -> Result<CallToolResult, McpError> {
        reply(self.tools.discard_variation(a.id))
    }

    #[tool(description = "Isolate [start_bar, end_bar) on a variation draft (splitting any looping clip while preserving phase on both sides) and apply a phrase transformation strictly inside the selection. Rejects any edit that would alter protected tracks or scheduled events outside the selection.")]
    fn transform_phrase(&self, Parameters(a): Parameters<TransformPhraseArgs>) -> Result<CallToolResult, McpError> {
        let transform = convert_phrase_transform(a.transform);
        reply(self.tools.transform_phrase(a.variation_id, a.track_id, transform))
    }

    #[tool(description = "Render a controlled comparison of the immutable base plus 1–2 variation drafts with identical warm-up, tail, mix, and asset context, reusing compatible renders within the shared worker budget. Preserves the last valid comparison and flags status='incomplete' if any candidate is missing, cancelled, or fails.")]
    async fn compare_variations(&self, Parameters(a): Parameters<CompareVariationsArgs>) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        let tail_bars = a.tail_bars.unwrap_or(1);
        let dry = a.dry.unwrap_or(false);
        let wait_seconds = a.wait_seconds.unwrap_or(15.0);
        let prepare_blind_pair = a.prepare_blind_pair.unwrap_or(false);
        let res = tokio::task::spawn_blocking(move || {
            tools.compare_variations(
                a.variation_ids,
                tail_bars,
                dry,
                wait_seconds,
                a.question,
                prepare_blind_pair,
            )
        })
        .await
        .unwrap_or_else(|e| Err(format!("compare_variations worker failed: {e}")));
        reply(res)
    }

    #[tool(description = "Show structured musical differences (exact bar+tick positions and before/after values for notes, controllers, bends, and automation) between a variation draft and its immutable base. Pass blind=true during blind voting to withhold identifying differences.")]
    fn diff_variation(&self, Parameters(a): Parameters<DiffVariationArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.diff_variation(a.variation_id, a.blind.unwrap_or(false)))
    }

    #[tool(description = "Accept one compared variation draft as a single checked batch (live, one shared undo step) or conditional atomic file save (offline). Requires the compared base_hash and draft_hash plus an operation_id. Rejects stale songs even if only another track changed, showing the conflict and keeping the draft available for rebuild_variation + re-compare.")]
    fn apply_revision(&self, Parameters(a): Parameters<ApplyRevisionArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.apply_revision(
            a.variation_id,
            a.expected_base_hash,
            a.expected_draft_hash,
            a.expected_revision,
            a.operation_id,
        ))
    }

    #[tool(description = "Rebuild an existing (e.g. stale) variation draft against the current open song, replaying its transforms while preserving intervening edits on other tracks and clearing comparison state so a fresh compare_variations is required before apply_revision.")]
    fn rebuild_variation(&self, Parameters(a): Parameters<RebuildVariationArgs>) -> Result<CallToolResult, McpError> {
        let override_steps = a.transforms.map(|steps| {
            steps
                .into_iter()
                .map(|s| (s.track_id, convert_phrase_transform(s.transform)))
                .collect()
        });
        reply(self.tools.rebuild_variation(a.variation_id, override_steps))
    }

    #[tool(description = "Persist a durable named version (stable ID, parent, source range, recoverable project and relative asset hashes) published atomically under versions/<id> only after fsync. Snapshots the current song or an optional variation_id.")]
    fn save_version(&self, Parameters(a): Parameters<SaveVersionArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.save_version(
            a.id,
            a.name,
            a.notes.unwrap_or_default(),
            a.parent_id,
            a.source_range,
            a.variation_id,
        ))
    }

    #[tool(description = "List published durable named versions in the current project directory, ignoring interrupted staging directories and reporting missing parents or malformed entries without hiding valid versions.")]
    fn list_versions(&self) -> Result<CallToolResult, McpError> {
        reply(self.tools.list_versions())
    }

    #[tool(description = "Open a durable named version read-only for preview (manifest, missing/changed assets, missing-parent warnings, and semantic diff vs the current song) without mutating the open song.")]
    fn preview_version(&self, Parameters(a): Parameters<VersionIdArg>) -> Result<CallToolResult, McpError> {
        reply(self.tools.preview_version(a.id))
    }

    #[tool(description = "Restore a durable named version as ONE checked undoable edit (requiring expected_base_hash and operation_id). Preserves the current song untouched on any load, integrity, or revision error.")]
    fn restore_version(&self, Parameters(a): Parameters<RestoreVersionArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.restore_version(
            a.id,
            a.expected_base_hash,
            a.expected_revision,
            a.operation_id,
        ))
    }

    #[tool(description = "Combine non-overlapping bar slices from two or more compatible variation drafts (e.g. bars 8..12 from take A and 12..16 from take B) into a third variation draft recording both sources while keeping both source drafts open and preserving sustained notes at joins.")]
    fn combine_variations(&self, Parameters(a): Parameters<CombineVariationsArgs>) -> Result<CallToolResult, McpError> {
        let slices = a
            .slices
            .into_iter()
            .map(|s| daw_core::project::phrase::CombineSlice {
                variation_id: s.variation_id,
                track_id: s.track_id,
                start_bar: s.start_bar,
                end_bar: s.end_bar,
            })
            .collect();
        reply(self.tools.combine_variations(a.id, a.label, slices))
    }

    #[tool(description = "Opt-in Studio Room client bridge: claim the next queued cue from the connected live DAW session and register client connectivity. Live mode only.")]
    fn claim_cue(&self, Parameters(a): Parameters<ClaimCueArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.claim_cue_with_options(a.client_id, a.cue_id, a.compact))
    }

    #[tool(description = "Opt-in Studio Room client bridge: return validated typed edits as an isolated A/B draft for a claimed cue without mutating the live song. Enforces pinned base, target track, range, locks, pattern reuse, and duplicate reply deduplication. Live mode only.")]
    fn return_cue_draft(&self, Parameters(a): Parameters<ReturnCueDraftArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.return_cue_draft_with_part(
            a.part,
            a.reply_id,
            a.cue_id,
            a.client_id,
            a.actor,
            a.label,
            a.base_revision,
            a.base_hash,
            a.edits,
            a.diff_summary.unwrap_or_default(),
            a.compared_render_id,
            a.compared_base_render_id,
        ))
    }

    #[tool(description = "List queued, claimed, auditioning, kept, and applied Studio Room cues plus shared history from the connected live DAW session. Live mode only.")]
    fn list_cues(&self) -> Result<CallToolResult, McpError> {
        reply(self.tools.list_cues())
    }

    #[tool(description = "Cancel a pending Studio Room cue in the connected live DAW session. Live mode only.")]
    fn cancel_cue(&self, Parameters(a): Parameters<CancelCueArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.cancel_cue(a.cue_id))
    }

    #[tool(description = "Set named section markers (start_tick, end_tick, pulse, foreground_track_ids, intended_energy, transition_notes) as a checked edit without altering scheduled musical events.")]
    fn set_sections(&self, Parameters(a): Parameters<SetSectionsArgs>) -> Result<CallToolResult, McpError> {
        let sections = a
            .sections
            .into_iter()
            .map(|s| daw_core::project::SectionMarker {
                id: s.id,
                name: s.name,
                start_tick: s.start_tick,
                end_tick: s.end_tick,
                pulse: s.pulse,
                foreground_track_ids: s.foreground_track_ids,
                intended_energy: s.intended_energy,
                transition_notes: s.transition_notes,
            })
            .collect();
        reply(self.tools.set_sections(sections))
    }

    #[tool(description = "Set timeline chord changes (tick, symbol, optional duration_ticks) as a checked edit without altering scheduled musical events.")]
    fn set_chords(&self, Parameters(a): Parameters<SetChordsArgs>) -> Result<CallToolResult, McpError> {
        let chords = a
            .chords
            .into_iter()
            .map(|c| daw_core::project::ChordChange {
                tick: c.tick,
                symbol: c.symbol,
                duration_ticks: c.duration_ticks,
            })
            .collect();
        reply(self.tools.set_chords(chords))
    }

    #[tool(description = "Align a WAV/MP3 reference audio excerpt to a project bar range at matched loudness (preview copies only; source and export untouched) and compare dynamics, stereo width, 7-band spectrum, and measured audio onsets separately from written notes with one brief-specific audition question and zero automatic edits.")]
    async fn compare_to_reference(&self, Parameters(a): Parameters<CompareReferenceArgs>) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        blocking(move || {
            tools.compare_to_reference(
                a.reference_path,
                a.reference_offset_sec.unwrap_or(0.0),
                a.start_bar,
                a.end_bar,
                a.brief,
                a.write_previews.unwrap_or(false),
            )
        })
        .await
    }

    #[tool(description = "Review a musical section using scoped evidence (sections, active chord, comments, melody evidence, and optional rendered mix evidence). Defaults to text-only measurements (include_render=false), leaves listener_judgment null, asks one brief-specific audition question, and makes zero automatic edits.")]
    async fn review_section(&self, Parameters(a): Parameters<ReviewSectionArgs>) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        blocking(move || {
            tools.review_section(
                a.start_bar,
                a.end_bar,
                a.lead_track_id,
                a.brief,
                a.include_render.unwrap_or(false),
            )
        })
        .await
    }

    #[tool(description = "Coordinate a multi-player band cue from one inspect_context snapshot, resolving player dependencies (e.g. bass following proposed drums), rejecting cycles, conflicts, and protected-pickup changes, and combining answers into one isolated variation draft.")]
    fn coordinate_band_cue(&self, Parameters(a): Parameters<CoordinateBandCueArgs>) -> Result<CallToolResult, McpError> {
        let pickup = a.protected_pickup.map(|p| (p.track_id, p.start_tick, p.end_tick));
        reply(self.tools.coordinate_band_cue(
            a.id,
            a.label,
            a.start_bar,
            a.end_bar,
            a.protected_track_ids,
            pickup,
            a.proposals,
        ))
    }

    #[tool(description = "Propose ONE reversible producer decision (entrance, rest, accent, handoff, or leave_alone) on an isolated variation draft alongside the unchanged alternative, preserving automation and protected recordings, with one neutral listening question.")]
    fn propose_producer_decision(&self, Parameters(a): Parameters<ProducerDecisionArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.propose_producer_decision(
            a.id,
            a.start_bar,
            a.end_bar,
            a.protected_track_ids,
            a.decision,
        ))
    }

    #[tool(description = "Propose ONE engineering mix adjustment (gain, pan, room/delay send) on the kept arrangement, rejecting superseded arrangement hashes, guaranteeing identical notes, comparing rendered levels/peaks/width/mono cancellation, and returning a neutral listening question.")]
    async fn propose_mix_decision(&self, Parameters(a): Parameters<MixDecisionArgs>) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        blocking(move || tools.propose_mix_decision(a.id, a.start_bar, a.end_bar, a.proposal)).await
    }

    #[tool(description = "Record one explicit opt-in listener preference choice (A, B, tie, neither, or no_response) tied to song, role, passage, question, both render IDs, and the listener's exact words. Resolves blind labels only after the response and never infers a preference from tie/neither/no_response.")]
    fn record_preference_choice(&self, Parameters(a): Parameters<RecordPreferenceArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.record_preference_choice(
            a.choice_id,
            a.role,
            a.passage_bars,
            a.question,
            a.render_a_id,
            a.render_b_id,
            a.outcome,
            a.listener_words,
            a.opt_in.unwrap_or(true),
        ))
    }

    #[tool(description = "Inspect stored project-local and private preferences with visible source evidence and missing-render warnings.")]
    fn inspect_preferences(&self) -> Result<CallToolResult, McpError> {
        reply(self.tools.inspect_preferences())
    }

    #[tool(description = "Edit a stored preference summary text (persisted across restarts).")]
    fn edit_preference(&self, Parameters(a): Parameters<EditPreferenceArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.edit_preference(a.choice_id, a.new_summary))
    }

    #[tool(description = "Explicitly promote a project-only preference to a private Style or Personal profile (kept outside shared song files).")]
    fn promote_preference(&self, Parameters(a): Parameters<PromotePreferenceArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.promote_preference(a.choice_id, a.target_scope))
    }

    #[tool(description = "Permanently forget a stored preference across project and private profiles, invalidating derived entries so reopening can never relearn it.")]
    fn forget_preference(&self, Parameters(a): Parameters<ForgetPreferenceArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.forget_preference(a.choice_id))
    }

    #[tool(description = "Retrieve bounded, relevant explicit musical preferences filtered by project, style, role, and musical question. Resolves conflicts strictly in order: current_brief > project > style > personal, honors opt_out, and isolates roles.")]
    fn get_preferences(&self, Parameters(a): Parameters<daw_mcp::preferences::PreferenceQuery>) -> Result<CallToolResult, McpError> {
        reply(self.tools.get_preferences(a))
    }

    #[tool(description = "Extract per-step signed timing offsets (ticks & ms), relative velocity accents, observation support counts, and timing source from a MIDI track range. Returns null for unobserved steps.")]
    fn extract_groove(&self, Parameters(a): Parameters<ExtractGrooveArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.extract_groove(a.track_id, a.start_bar, a.end_bar, a.grid_steps_per_bar.unwrap_or(16)))
    }

    #[tool(description = "Transcribe an isolated monophonic audio clip offline into editable MIDI notes with per-note confidence and uncertain regions, optionally materializing a separate MIDI variation draft while preserving the source audio recording.")]
    async fn transcribe_audio_clip(&self, Parameters(a): Parameters<TranscribeAudioClipArgs>) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        blocking(move || tools.transcribe_audio_clip(a.audio_track_id, a.sample_rate, a.materialize_name)).await
    }

    #[tool(description = "Follow a recorded MIDI performance as a protected guide (kick accents, bass following kick, groove transfer, or melodic answer) with independent timing and velocity strengths without altering the guide.")]
    fn follow_midi_pass(&self, Parameters(a): Parameters<FollowMidiPassArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.follow_midi_pass(a.id, a.request))
    }

    #[tool(description = "Follow a finalized recorded guitar or acoustic piano audio take with attack + optional monophonic pitch analysis, downbeat/pickup/pulse/octave controls, automatic rhythm-only fallback when pitch is unreliable, and preserved tempo & source recording hash.")]
    async fn follow_audio_take(&self, Parameters(a): Parameters<FollowAudioTakeArgs>) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        blocking(move || tools.follow_audio_take(a.id, a.request)).await
    }

    #[tool(description = "Checked track freeze (L2/L3): renders the track pre-fader / post-insert with tails and fingerprints, publishes atomically, retains all editable source state, and bypasses inserts once while keeping fader, pan, and sends live.")]
    async fn freeze_track(&self, Parameters(a): Parameters<FreezeTrackArgs>) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        blocking(move || tools.freeze_track(a.track_id, a.tail_sec)).await
    }

    #[tool(description = "Thaw a frozen track (L3), restoring live editable instrument and insert processing cleanly.")]
    fn thaw_track(&self, Parameters(a): Parameters<ThawTrackArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.thaw_track(a.track_id))
    }

    #[tool(description = "Route or clear a track's sidechain compressor key source (L5), validating source existence and rejecting cycles.")]
    fn set_track_sidechain(&self, Parameters(a): Parameters<SetTrackSidechainArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_track_sidechain(a.track_id, a.source_track_id))
    }

    #[tool(description = "Schedule a prepared band response for future eligible phrase boundaries (L1/SR12), bound to document generation, base revision, and transport generation. Never falls back to a file write on disconnect.")]
    fn schedule_band_entry(&self, Parameters(a): Parameters<ScheduleBandEntryArgs>) -> Result<CallToolResult, McpError> {
        let prop = daw_core::sequencer::engine::ScheduledProposal {
            id: a.id,
            client_id: a.client_id,
            label: a.label,
            document_id: a.document_id,
            document_generation: a.document_generation,
            base_revision: a.base_revision,
            transport_generation: a.transport_generation,
            eligible_boundaries: a.eligible_boundaries,
            requires_pause: a.requires_pause,
            payload_hash: a.payload_hash,
            variation_id: a.variation_id,
        };
        reply(self.tools.schedule_band_entry(prop))
    }

    #[tool(description = "Toggle Studio Room Hold Band mode (SR12) to suspend future scheduled band entries without stopping playback.")]
    fn set_hold_band(&self, Parameters(a): Parameters<SetHoldBandArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_hold_band(a.hold))
    }

    #[tool(description = "Commit the exact scheduled band pass last heard by the musician (SR12 Keep last pass) as one checked undoable edit.")]
    fn keep_last_heard_pass(&self, Parameters(a): Parameters<KeepLastHeardPassArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.keep_last_heard_pass(a.operation_id))
    }

    #[tool(description = "List paginated musician choices (choice-*.json) and ratings (rating-*.json) scoped strictly to the current project or explicit render_ids, isolating multiple songs that share a directory and reporting malformed files without hiding valid entries.")]
    fn listening_feedback(&self, Parameters(a): Parameters<ListeningFeedbackArgs>) -> Result<CallToolResult, McpError> {
        let res = (|| -> Result<String, String> {
            let base = self.render_base()?;
            let project = self.tools.store.load()?;
            let proj_hash = daw_core::project::format::project_revision(&project).map_err(|e| e.to_string())?;
            let render_ids = a.render_ids.unwrap_or_default();
            let (hash_scope, name_scope) = if render_ids.is_empty() {
                (Some(proj_hash.as_str()), Some(project.project.name.as_str()))
            } else {
                (Some(proj_hash.as_str()), None)
            };
            let val = daw_mcp::audition::list_feedback(
                &base,
                hash_scope,
                name_scope,
                &render_ids,
                a.offset.unwrap_or(0),
                a.limit.unwrap_or(20),
            )
            .map_err(|e| e.to_string())?;
            serde_json::to_string_pretty(&val).map_err(|e| e.to_string())
        })();
        reply(res)
    }

    #[tool(description = "Record the musician's explicit A/B choice and words, and reveal which render was assigned to A and B. Call only after the listener responds. Keep the feedback tied to that listening question.")]
    fn record_audition_choice(&self, Parameters(a): Parameters<AuditionChoiceArgs>) -> Result<CallToolResult, McpError> {
        reply(self.render_base().and_then(|base| {
            let choice = daw_mcp::audition::record_choice(&base, &a.id, a.preference, a.comment.as_deref().unwrap_or_default()).map_err(|e| e.to_string())?;
            serde_json::to_string_pretty(&choice).map_err(|e| e.to_string())
        }))
    }

    #[tool(description = "Read the daw-ai composition and collaboration playbook, or pass `section` (`melody`, `groove`, `texture`, `sound_design`, `mix_repair`, `admin`, `listening`, `overview`, `sustained_leads`, `performance`, `research`) to retrieve one short task recipe.")]
    fn composition_guide(&self, Parameters(a): Parameters<CompositionGuideArgs>) -> Result<CallToolResult, McpError> {
        reply(daw_mcp::tools::composition_guide_section(a.section.as_deref()))
    }
    #[tool(description = "List durable listening reports in the current project directory, including earlier MCP runs. Paginated by lexicographically sorted render ID; returns malformed-entry errors without hiding valid reports. A saved running job owned by another process is unavailable, not claimed failed.")]
    fn render_history(&self, Parameters(a): Parameters<HistoryArgs>) -> Result<CallToolResult, McpError> {
        reply(self.render_base().and_then(|base| daw_mcp::jobs::manager().history(&base, a.offset.unwrap_or(0), a.limit.unwrap_or(20)))
            .and_then(|v| serde_json::to_string_pretty(&v).map_err(|e| e.to_string())))
    }
    #[tool(description = "Cooperatively cancel a background listening job.")]
    fn cancel_job(&self, Parameters(a): Parameters<JobIdArg>) -> Result<CallToolResult, McpError> {
        reply(daw_mcp::jobs::manager().cancel(&a.id))
    }

    #[tool(description = "Inspect the connected live session, including revision, transport, engine application state and errors. Offline mode returns an error.")]
    fn session_state(&self) -> Result<CallToolResult, McpError> {
        reply(self.tools.store.inspect_live_and_bind().and_then(|s| serde_json::to_string_pretty(&s).map_err(|e| e.to_string())))
    }

    #[tool(description = "LIVE MODE: inspect live transport, current bar, safe future horizon bars, armed recording phase, live guitar BPM clock lock, tracks, and recorded audio clips in one call. Live mode only.")]
    fn jam_status(&self) -> Result<CallToolResult, McpError> {
        reply(self.tools.jam_status())
    }

    #[tool(description = "LIVE MODE: apply drum/bass/keys/mix/tempo edits silently onto future bars while playback keeps rolling without glitching. Pass `prompt` (what the musician asked in chat) so it displays in `daw-ai`'s Live Log bar. Omit `bars` to target the safe future horizon automatically. Live mode only.")]
    fn jam_horizon_edit(&self, Parameters(a): Parameters<daw_mcp::jam::JamHorizonEditArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.jam_horizon_edit(a))
    }

    #[tool(description = "LIVE MODE: save a checkpoint and start live recording on an audio track with optional backing band parts dropped in simultaneously on beat 1 (auto-locks to the armed guitar's live downbeat clock when locked). Live mode only.")]
    fn jam_record_start(&self, Parameters(a): Parameters<daw_mcp::jam::JamRecordStartArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.jam_record_start(a))
    }

    #[tool(description = "LIVE MODE: stop active recording, commit the recorded WAV clip to `audio_clips`, save a checkpoint, flush `.daw.json`, and return the new clip metadata ready for `follow_audio_take`, `extract_groove`, or MP3 export. Live mode only.")]
    fn jam_record_stop(&self, Parameters(a): Parameters<daw_mcp::jam::JamRecordStopArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.jam_record_stop(a))
    }

    #[tool(description = "LIVE MODE: display a short chat prompt or status note directly in `daw-ai`'s Live Log bar. Live mode only.")]
    fn jam_log(&self, Parameters(a): Parameters<daw_mcp::jam::JamLogArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.jam_log(a))
    }

    #[tool(description = "Compose editable piano rolls in one call. Use display bars [1,8], parts with track IDs and rhythm or mini, | separates repeating bars. Empty space by default, replace:true per occupied part. Live needs expected_revision and operation_id. Preview with a separate ID.")]
    fn compose(&self, Parameters(a): Parameters<daw_mcp::compose::ComposeArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.compose(a))
    }

    #[tool(description = "Apply 1–256 typed live edits (`tempo`, `track`, `add_piano_roll`, `set_notes`, `place_clip`, `remove_clip`) atomically as one shared undo step without escaped JSON. Requires observed `expected_revision` and `operation_id`. Supports `preview: true` before committing with a separate `operation_id`. Returns changed IDs, pattern-reuse/overlap warnings, engine status, and next action. Rejects stale revisions without auto-rebase. Live mode only.")]
    fn edit_batch(&self, Parameters(a): Parameters<EditBatchArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.edit_batch(
            a.label,
            a.expected_revision,
            a.operation_id,
            a.preview.unwrap_or(false),
            a.edits,
        ))
    }

    #[tool(description = "Apply a version 1 session request encoded as JSON: operation_id, expected_revision, and command. Commands: inspect, preview (label + edits; validates without committing), batch (label + edits; one undo), undo, redo, play, pause, stop, seek (tick). Edits: add_piano_roll (track_id, pattern_id, name, bars, notes), set_notes (pattern_id, notes), place_clip (exact: track_id, pattern_id, bar, optional offset_ticks/len_bars/gain), remove_clip (exact: track_id, bar, optional offset_ticks), resize_clip (exact: track_id, bar, optional offset_ticks, len_bars), set_clip_gain (exact: track_id, bar, optional offset_ticks, gain), move_clip_offset (exact: track_id, source_bar, optional source_offset_ticks, dest_bar, optional dest_offset_ticks), tempo, track, remove_track, replace. Notes use pitch, tick, duration, vel. Bars are zero-based. Pause before edits that load audio resources. Refresh session_state after revision_conflict. Live mode only.")]
    fn session_command(&self, Parameters(a): Parameters<JsonArg>) -> Result<CallToolResult, McpError> {
        let result = serde_json::from_str::<daw_core::session::Request>(&a.json)
            .map_err(|e| format!("invalid session request: {e}"))
            .and_then(|mut req| {
                let is_inspect = matches!(
                    req.command,
                    daw_core::session::Command::Inspect | daw_core::session::Command::InspectScope
                );
                if !is_inspect && req.expected_document_generation.is_none() {
                    req.expected_document_generation = self.tools.store.bound_document_generation();
                }
                let r = self.tools.store.live_request(req)?;
                if is_inspect && r.error.is_none() {
                    self.tools.store.bind_document_generation(r.document_generation);
                }
                Ok(r)
            })
            .and_then(|r| {
                let text = serde_json::to_string_pretty(&r).map_err(|e| e.to_string())?;
                if r.error.is_some() { Err(text) } else { Ok(text) }
            });
        reply(result)
    }

    #[tool(description = "Compact structured orientation in one call: mode, document, revision/hash, applied revision, loading/errors, playhead, meter, ticks per bar, tempo points in range, loop, scoped tracks/clips, pattern reuse, musical comments, and pagination cursors without raw plugin blobs. Supports track/range filtering and paging.")]
    fn inspect_context(&self, Parameters(a): Parameters<InspectContextArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.inspect_context(daw_mcp::context::ContextFilter {
            track_ids: a.track_ids,
            start_bar: a.start_bar,
            end_bar: a.end_bar,
            track_offset: a.track_offset.unwrap_or(0),
            track_limit: a.track_limit.unwrap_or(0),
            comment_offset: a.comment_offset.unwrap_or(0),
            comment_limit: a.comment_limit.unwrap_or(0),
        }))
    }

    #[tool(description = "Compact project overview: tracks, track comments, patterns, arrangement, clips, loop region, returns. Call this first.")]
    fn project_summary(&self) -> Result<CallToolResult, McpError> {
        reply(self.tools.project_summary())
    }

    #[tool(description = "The full project as JSON (the open .daw.json format).")]
    fn get_project(&self) -> Result<CallToolResult, McpError> {
        reply(self.tools.get_project())
    }

    #[tool(description = "Replace the whole project with the given JSON (validated before saving). Escape hatch when no granular tool fits.")]
    fn set_project(&self, Parameters(a): Parameters<JsonArg>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_project(a.json))
    }

    #[tool(description = "Add a track (drum | melodic | audio). Returns its id.")]
    fn add_track(&self, Parameters(a): Parameters<TrackTypeArg>) -> Result<CallToolResult, McpError> {
        reply(self.tools.add_track(a.track_type))
    }

    #[tool(description = "Remove a track by id.")]
    fn remove_track(&self, Parameters(a): Parameters<TrackIdArg>) -> Result<CallToolResult, McpError> {
        reply(self.tools.remove_track(a.track_id))
    }

    #[tool(description = "Update track properties: volume, pan, mute, name, GM preset, soundfont path, tuning_cents. All optional.")]
    fn set_track(&self, Parameters(a): Parameters<SetTrackArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_track(a.track_id, a.volume, a.pan, a.muted, a.name, a.preset, a.soundfont, a.tuning_cents))
    }

    #[tool(description = "Set the tempo in BPM (20-400).")]
    fn set_tempo(&self, Parameters(a): Parameters<TempoArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_tempo(a.bpm))
    }

    #[tool(description = "Set the project time signature (numerator 1-16, denominator 2|4|8|16, e.g. 7/4).")]
    fn set_time_signature(&self, Parameters(a): Parameters<TimeSignatureArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_time_signature(a.numerator, a.denominator))
    }

    #[tool(description = "Set arrangement tempo changes [{tick, bpm, ramp?}] (empty clears).")]
    fn set_tempo_changes(&self, Parameters(a): Parameters<TempoChangesArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_tempo_changes(a.points))
    }

    #[tool(description = "Set swing 0.0-1.0 (offbeat 8th-note delay).")]
    fn set_swing(&self, Parameters(a): Parameters<SwingArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_swing(a.amount))
    }

    #[tool(description = "Set or clear a per-pattern 8th-note swing override (0.0-1.0, or null to clear) on a step or piano-roll pattern.")]
    fn set_pattern_swing(&self, Parameters(a): Parameters<PatternSwingArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_pattern_swing(a.pattern_id, a.swing))
    }

    #[tool(description = "Set pitch-bend sensitivity in semitones (1..=24, default 2) on a track via GM RPN 0.")]
    fn set_track_pitch_bend_range(&self, Parameters(a): Parameters<TrackPitchBendRangeArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_track_pitch_bend_range(a.track_id, a.semitones))
    }

    #[tool(description = "Assign a multi-sampled `.sfz` instrument file to a track.")]
    fn set_track_sfz(&self, Parameters(a): Parameters<TrackSfzArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_track_sfz(a.track_id, a.path))
    }

    #[tool(description = "Set note-timing humanization 0.0-1.0 (looseness; ~32nd jitter at full) for a less mechanical feel.")]
    fn set_timing(&self, Parameters(a): Parameters<SwingArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_timing(a.amount))
    }

    #[tool(description = "Toggle legato on a piano-roll pattern, with optional overlap_ticks (0..=240) and max_gap_ticks (rest threshold beyond which legato does not bridge).")]
    fn set_legato(&self, Parameters(a): Parameters<LegatoArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_legato(a.pattern_id, a.on, a.overlap_ticks, a.max_gap_ticks))
    }

    #[tool(description = "Set MIDI CC events [{tick, cc, value}] on a piano-roll pattern (cc: 1=vibrato/mod, 11=expression, 64=sustain pedal, 74=brightness; value 0..=127).")]
    fn set_pattern_cc(&self, Parameters(a): Parameters<PatternCcArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_pattern_cc(a.pattern_id, a.events))
    }

    #[tool(description = "Set pitch bend events [{tick, cents}] on a piano-roll pattern (cents -2400..=2400 relative to track tuning_cents) for horn scoops, falls, and expressive bends.")]
    fn set_pattern_pitch_bends(&self, Parameters(a): Parameters<PatternPitchBendsArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_pattern_pitch_bends(a.pattern_id, a.events))
    }

    #[tool(description = "Set volume automation points [{tick, gain}] on a track (absolute arrangement ticks, 120 per quarter note; a bar is the project's ticks_per_bar, 480 in 4/4; gain 0.0..=2.0). Gain follows a smooth curve between points. Empty clears automation.")]
    fn set_volume_automation(&self, Parameters(a): Parameters<VolumeAutomationArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_volume_automation(a.track_id, a.points))
    }

    #[tool(description = "Add a new pattern to a track. Returns its id.")]
    fn add_pattern(&self, Parameters(a): Parameters<TrackIdArg>) -> Result<CallToolResult, McpError> {
        reply(self.tools.add_pattern(a.track_id))
    }

    #[tool(description = "Replace a step pattern's rows. Each row: pitch + a step string like 'x...x...x...x...' ('x' hit, '.' rest, '1'-'9' velocity).")]
    fn set_steps(&self, Parameters(a): Parameters<StepsArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_steps(a.pattern_id, a.rows))
    }

    #[tool(description = "Replace a piano-roll pattern's notes (120 ticks per quarter note; a bar is the project's ticks_per_bar, 480 in 4/4, 360 in 3/4).")]
    fn set_notes(&self, Parameters(a): Parameters<NotesArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_notes(a.pattern_id, a.notes))
    }

    #[tool(description = "Write a melody with mini-notation (e.g. 'c3 e3 g3 c4', '.' = rest) onto a track's first pattern. The natural way to compose melodies.")]
    fn apply_mini_notation(&self, Parameters(a): Parameters<MiniNotationArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.apply_mini_notation(a.track_id, a.source))
    }

    #[tool(description = "Place a pattern clip on the arrangement timeline at a bar (optionally stretched to len_bars, sub-bar offset_ticks, and clip gain 0.0..=2.0). WARNING: default targeting=\"covering\" (legacy) clears any existing clips covering `bar`, including earlier multi-bar clips. Prefer targeting=\"exact\" to preserve neighboring clips and receive overlap/shadow warnings.")]
    fn place_clip(&self, Parameters(a): Parameters<PlaceClipArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.place_clip(a.track_id, a.pattern_id, a.bar, a.len_bars, a.offset_ticks, a.gain, a.targeting))
    }

    #[tool(description = "Set per-clip gain multiplier (0.0..=2.0) on a placed clip for section-level dynamics and foreground spotlighting. Pass targeting=\"exact\" with offset_ticks to target an exact clip key.")]
    fn set_clip_gain(&self, Parameters(a): Parameters<ClipGainArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_clip_gain(a.track_id, a.bar, a.gain, a.offset_ticks, a.targeting))
    }

    #[tool(description = "Nudge or move a clip's sub-bar start offset in ticks (120 = one quarter note; must stay below the project's ticks_per_bar, 480 in 4/4). Pass targeting=\"exact\" with source_offset_ticks and optional dest_bar for an unambiguous move without silent overwrites.")]
    fn set_clip_offset(&self, Parameters(a): Parameters<ClipOffsetArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_clip_offset(a.track_id, a.bar, a.offset_ticks, a.source_offset_ticks, a.dest_bar, a.targeting))
    }

    #[tool(description = "Remove a clip on a track. WARNING: default targeting=\"covering\" (legacy) removes every clip covering `bar`, including earlier multi-bar clips. Prefer targeting=\"exact\" with optional offset_ticks to remove only the clip at `(track_id, bar, offset_ticks)`.")]
    fn remove_clip(&self, Parameters(a): Parameters<ClipAtArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.remove_clip(a.track_id, a.bar, a.offset_ticks, a.targeting))
    }

    #[tool(description = "Resize a clip at a bar to len_bars (the pattern loops to fill). Pass targeting=\"exact\" with optional offset_ticks to target an exact clip key and receive overlap/shadow warnings.")]
    fn resize_clip(&self, Parameters(a): Parameters<ResizeClipArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.resize_clip(a.track_id, a.bar, a.len_bars, a.offset_ticks, a.targeting))
    }

    #[tool(description = "Set sampler velocity layers and round-robin alternate takes for an existing pad. Variants: [{path,min_velocity,max_velocity,gain?}]. Distinct ranges choose soft/hard sounds; identical ranges rotate deterministically. Uncovered velocities use the base sample. [] clears takes. Changes are validated and use shared live undo.")]
    fn set_sampler_variants(&self, Parameters(a): Parameters<SamplerVariantsArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_sampler_variants(a.track_id, a.pitch, a.variants))
    }

    #[tool(description = "Create or replace a sampler pad: map a .wav to a MIDI pitch on a drum or melodic track (a track without a sampler becomes one, replacing its SoundFont instrument). gate=true makes the sample follow note lengths — use it for 808s, pads and chops written with set_notes; leave it false for one-shot drums. Then add velocity layers with set_sampler_variants.")]
    fn set_sampler_pad(&self, Parameters(a): Parameters<SamplerPadArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_sampler_pad(a.track_id, a.pitch, a.path, a.gain, a.gate))
    }

    #[tool(description = "Replace a track's LFO modulators (movement over time). dest cutoff sweeps the track's low-pass around effects.cutoff on every track type; volume (tremolo) and pan (auto-pan) oscillate around the track's fader/pan. depth is the swing (0..1) either side of that base value; rate_hz 0.1 is a slow ~10 s breath, 4-8 a wobble. [] removes them.")]
    fn set_modulators(&self, Parameters(a): Parameters<ModulatorsArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_modulators(a.track_id, a.modulators))
    }

    #[tool(description = "Set effect-chain fields on a track: reverb (send), send_delay, chorus, cutoff, resonance, lfo_depth, delay_*, drive, eq_*, comp_*.")]
    fn set_effects(&self, Parameters(a): Parameters<EffectsArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_effects(a.track_id, a.params))
    }

    #[tool(description = "Configure shared spatial returns. Reverb: room_size, damping, width, predelay_ms (0–250), low_cut_hz, high_cut_hz, gain, muted. Echo: time_ms (1–12000), sync (null for free, or sixteenth/eighth/eighth_dotted/eighth_triplet/quarter/quarter_dotted/half/whole), mode (ping_pong/stereo), feedback, low_cut_hz, high_cut_hz, width, modulation_ms (0–20), modulation_hz (0.05–8), gain, muted. Synced echoes follow project tempo. Track reverb/send_delay set send amounts; bus edits affect all sending tracks.")]
    fn set_returns(&self, Parameters(a): Parameters<ReturnsArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_returns(a.params))
    }

    #[tool(description = "Apply a shared space/echo preset: small_room, wide_hall, dark_space, tape_echo, ping_pong, slapback. Preserves bus gain and mute; affects all tracks sending to that bus. Undoable in a live session.")]
    fn apply_spatial_preset(&self, Parameters(a): Parameters<SpatialPresetArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.apply_spatial_preset(a.preset))
    }

    #[tool(description = "Set the loop/punch region (bars; end exclusive) and its toggles.")]
    fn set_loop_region(&self, Parameters(a): Parameters<LoopRegionArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_loop_region(a.start_bar, a.end_bar, a.enabled, a.punch_in, a.punch_out))
    }

    #[tool(description = "Add a WAV or MP3 file as an audio clip on a track at start_sec.")]
    fn add_audio_clip(&self, Parameters(a): Parameters<AddAudioClipArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.add_audio_clip(a.track_id, a.path, a.start_sec))
    }

    #[tool(description = "Print a dry mono WAV through Neural Amp Modeler into a new WAV with the same sample rate and duration. Defaults to the project's capture and accepts an optional cabinet IR. Requires a daw-mcp build with the nam feature.")]
    async fn reamp_nam(&self, Parameters(a): Parameters<ReampNamArgs>) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        blocking(move || tools.reamp_nam(a.input_path, a.output_path, a.capture_path, a.cabinet_ir)).await
    }

    #[tool(description = "Move, crop, gain, reverse, squeeze/expand (playback_rate + preserve_pitch), fade, split, duplicate, or remove an audio clip by index (see project_summary).")]
    fn audio_clip(&self, Parameters(a): Parameters<AudioClipArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.audio_clip(
            a.index,
            a.move_to_sec,
            a.gain,
            a.len_sec,
            a.reversed,
            a.playback_rate,
            a.preserve_pitch,
            a.fade_in_sec,
            a.fade_out_sec,
            a.split_at_sec,
            a.duplicate,
            a.remove,
        ))
    }

    #[tool(description = "List installed CLAP and imported Flow Music plugins, including whether each is an instrument or effect.")]
    fn list_clap_plugins(&self) -> Result<CallToolResult, McpError> {
        reply(self.tools.list_clap_plugins())
    }

    #[tool(description = "Refresh this MCP process's catalog after installing a CLAP plugin or importing a Flow Music .fmx file.")]
    async fn rescan_clap_plugins(&self) -> Result<CallToolResult, McpError> {
        let tools=self.tools.clone(); blocking(move ||tools.rescan_clap_plugins()).await
    }

    #[tool(description = "Inspect a CLAP slot's parameter ids, bounds, defaults, integer/read-only flags and saved overrides. Loads a separate instance on a worker; does not change the project or read live automation/internal edits. Use these ids before set_clap_param.")]
    async fn get_clap_params(&self, Parameters(a): Parameters<ClapUidArgs>) -> Result<CallToolResult, McpError> {
        let tools=self.tools.clone(); blocking(move ||tools.get_clap_params(a.uid)).await
    }

    #[tool(description = "SOUND DESIGN 1/5: search Surge XT's free patches by name/category to find a starting point for a described sound (\"deep tom\" → Percussion, \"dusty pad\" → Pads).")]
    async fn find_patches(&self, Parameters(a): Parameters<FindPatchesArgs>) -> Result<CallToolResult, McpError> {
        let tools=self.tools.clone(); blocking(move ||tools.find_patches(a.query,a.category,a.limit)).await
    }

    #[tool(description = "SOUND DESIGN 2/5: load a Surge XT patch onto its own new track (named after the sound), or onto a named track (replace=true needed if it plays something other than Surge XT). Live mode: heard in the GUI at once.")]
    async fn load_patch(&self, Parameters(a): Parameters<LoadPatchArgs>) -> Result<CallToolResult, McpError> {
        let tools=self.tools.clone(); blocking(move ||tools.load_patch(a.patch_path,a.track_id,a.name,a.replace)).await
    }

    #[tool(description = "SOUND DESIGN 3/5: the sound's musical controls (oscillators, filter, envelopes, LFO, drive, voice) with current values in readable units and a hint for each.")]
    async fn describe_sound(&self, Parameters(a): Parameters<ClapUidArgs>) -> Result<CallToolResult, McpError> {
        let tools=self.tools.clone(); blocking(move ||tools.describe_sound(a.uid)).await
    }

    #[tool(description = "SOUND DESIGN 4/5: set musical controls, e.g. {\"filter_cutoff\": \"600 Hz\", \"amp_decay\": \"180 ms\", \"drive\": 0.3}. All are checked before anything is saved. Live mode: heard in the GUI at once.")]
    async fn shape_sound(&self, Parameters(a): Parameters<ShapeSoundArgs>) -> Result<CallToolResult, McpError> {
        let tools=self.tools.clone(); blocking(move ||tools.shape_sound(a.uid,a.controls)).await
    }

    #[tool(description = "SOUND DESIGN 5/5: play a short phrase on the sound in the song's key — in the open GUI in live mode — and report its measured traits (pitch vs intended note, attack, decay, sustain, brightness, noisiness) plus a WAV path. The musician listens and judges; use the numbers to steer the next shape_sound.")]
    async fn audition_sound(&self, Parameters(a): Parameters<AuditionArgs>) -> Result<CallToolResult, McpError> {
        let kind = match phrase_kind(a.kind) { Ok(k) => k, Err(e) => return reply(Err(e)) };
        let tools=self.tools.clone(); blocking(move ||tools.audition_sound(a.uid, kind, audition_notes(a.notes), a.octave)).await
    }

    #[tool(description = "Print a designed sound to audio: render a phrase (or the track's part over bars) to a WAV beside the project and place it as a clip on a new audio track \"<name> (print)\" — to keep the sound raw.")]
    async fn print_sound(&self, Parameters(a): Parameters<PrintArgs>) -> Result<CallToolResult, McpError> {
        let kind = match phrase_kind(a.kind) { Ok(k) => k, Err(e) => return reply(Err(e)) };
        let tools=self.tools.clone(); blocking(move ||tools.print_sound(a.uid, audition_notes(a.notes), kind, a.start_bar, a.end_bar, a.at_bar)).await
    }

    #[tool(description = "List the versions of a designed sound made in this session (load, each shape, reverts).")]
    fn sound_history(&self, Parameters(a): Parameters<ClapUidArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.sound_history(a.uid))
    }

    #[tool(description = "Return a designed sound to an earlier version from sound_history.")]
    fn revert_sound(&self, Parameters(a): Parameters<RevertSoundArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.revert_sound(a.uid, a.version))
    }

    #[tool(description = "Append a CLAP or imported Flow Music effect to an audio or instrument track's insert chain. Use the plugin ID from list_clap_plugins.")]
    fn add_clap_fx(&self, Parameters(a): Parameters<ClapAddArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.add_clap_fx(a.track_id, a.plugin_id))
    }

    #[tool(description = "Make a CLAP plugin the track's instrument.")]
    fn set_clap_instrument(&self, Parameters(a): Parameters<ClapAddArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_clap_instrument(a.track_id, a.plugin_id))
    }

    #[tool(description = "Remove a CLAP effect slot by uid.")]
    fn remove_clap_fx(&self, Parameters(a): Parameters<ClapRemoveArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.remove_clap_fx(a.track_id, a.uid))
    }

    #[tool(description = "Set a CLAP plugin parameter (param ids are plugin-specific).")]
    fn set_clap_param(&self, Parameters(a): Parameters<ClapParamArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.set_clap_param(a.uid, a.param_id, a.value))
    }

    #[tool(description = "Auto-balance: solo-render each track, measure loudness over its active bars, and set volumes so every track matches the median. Run after composing/arranging; then `listen` to confirm.")]
    async fn auto_balance(&self) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        blocking(move || tools.auto_balance()).await
    }

    #[tool(description = "ANALYZE MIX: solo-render each track over its active bars, report spectral placement and overlapping masking pairs, and optionally compute per-bar 500-6000 Hz Lead-to-Accompaniment Ratio (LAR) for lead_track_id.")]
    async fn analyze_mix(&self, Parameters(a): Parameters<AnalyzeMixArgs>) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        blocking(move || tools.analyze_mix(a.lead_track_id, a.start_bar, a.end_bar)).await
    }

    #[tool(description = "ANALYZE MELODY: audit a track's arranged melody for pitch contour, rhythmic diversity, breathing rests, motivic recurrence, and accompaniment range overlaps before or after orchestrating.")]
    fn analyze_melody(&self, Parameters(a): Parameters<AnalyzeMelodyArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.analyze_melody(a.track_id, a.start_bar, a.end_bar))
    }

    #[tool(description = "ANALYZE ARRANGEMENT: report the song's density (tracks active per bar) and dynamic arc as sparklines, and flag flat/static textures or a missing intro build. Use to check the piece has shape — a build, variation, sections — not just a constant wall of sound.")]
    async fn analyze_arrangement(&self) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        blocking(move || tools.analyze_arrangement()).await
    }

    #[tool(description = "Summarize piano-roll note placement against the 16th grid and report swing, humanize, and timing settings. Use compare_groove to check how two sources line up in the arrangement.")]
    fn analyze_groove(&self) -> Result<CallToolResult, McpError> {
        reply(self.tools.analyze_groove())
    }

    #[tool(description = "Compare two selected sources' scheduled note onsets over 1–32 arrangement bars. Optional MIDI pitch filters isolate hits such as kick. Reports exact matches, signed offsets from nearby reference hits, and counts per bar. Use start_listen with dry=true to investigate audible attacks and echoes.")]
    async fn compare_groove(
        &self,
        Parameters(args): Parameters<daw_mcp::groove_compare::GrooveCompareArgs>,
    ) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        blocking(move || {
            let project = tools.store.load()?;
            let report = daw_mcp::groove_compare::compare(&project, args).map_err(|e| e.to_string())?;
            serde_json::to_string(&report).map_err(|e| e.to_string())
        }).await
    }

    #[tool(description = "DIFF PROJECT: describe the musical changes from another .daw.json (the 'before') to the current project — added/removed tracks, volume/instrument/effect edits, note-count changes, arrangement moves. Semantic, not a JSON line-diff. Pass other_path (e.g. a git-stashed copy) to review what an edit changed.")]
    fn diff_project(&self, Parameters(a): Parameters<DiffArgs>) -> Result<CallToolResult, McpError> {
        reply(self.tools.diff_project(a.other_path))
    }

    #[tool(description = "SNAPSHOT: render the project and save an analyzed fingerprint (peak/RMS/clipping/spectral balance + track & note counts) as a CI baseline beside the project. Run when the mix is in a good state.")]
    async fn snapshot(&self) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        blocking(move || tools.snapshot()).await
    }

    #[tool(description = "CHECK: re-render and report regressions vs the saved snapshot — FAIL on new clipping, WARN on peak jumps / band drift / lost tracks or notes, INFO on loudness moves. 'Does this song still pass?' Run after edits.")]
    async fn check(&self) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        blocking(move || tools.check()).await
    }

    #[tool(description = "Check tracks one by one over the same arrangement range. Reports saved mute state, isolated post-master peak and RMS, stereo correlation, spectrum, per-bar clip occupancy, quiet bars, adjacent audible level changes, and track-specific render errors. Bars are zero-based.")]
    async fn check_tracks(&self, Parameters(a): Parameters<CheckTracksArgs>) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        blocking(move || tools.check_tracks(a.track_ids, a.start_bar, a.end_bar)).await
    }

    #[tool(description = "Audition one track as a short stereo WAV and get measurements for the same excerpt. Uses the saved automation, effects, and sends. Can audition a muted track without changing its saved mute or the live transport.")]
    async fn listen_track(&self, Parameters(a): Parameters<ListenTrackArgs>) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        match blocking_result(move || tools.listen_track(a.track_id, a.start_bar, a.duration_seconds)).await {
            Ok((report, wav)) => {
                use base64::Engine;
                let audio = ContentBlock::audio(base64::engine::general_purpose::STANDARD.encode(wav), "audio/wav");
                Ok(CallToolResult::success(vec![ContentBlock::text(report), audio]))
            }
            Err(error) => reply(Err(error)),
        }
    }

    #[tool(description = "Render a bar range and return numerical technical measurements: peak/RMS dBFS, clipping, per-bar loudness, stereo width/correlation, and mono-fold + stereo spectral balance. tracks=[…] solos a subset. Pass metrics_only=true to compute cached measurements without writing a WAV file. Treat as measurements (not musical preference); for audio use a completed start_listen job and audition_excerpt (stereo=true for stereo).")]
    async fn listen(&self, Parameters(a): Parameters<ListenArgs>) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        let metrics_only = a.metrics_only.unwrap_or(false);
        blocking(move || {
            tools.listen_with_options(
                a.render.start_bar,
                a.render.end_bar,
                a.render.tracks,
                metrics_only,
            )
        })
        .await
    }

    #[tool(description = "Render a bar range to a WAV for the human to audition. Returns the path.")]
    async fn render(&self, Parameters(a): Parameters<RenderArgs>) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        blocking(move || tools.render(a.start_bar, a.end_bar, a.tracks)).await
    }

    #[tool(description = "Run the numeric listening analysis on any WAV file (e.g. a recorded take).")]
    async fn analyze_wav(&self, Parameters(a): Parameters<WavPathArgs>) -> Result<CallToolResult, McpError> {
        let tools = self.tools.clone();
        blocking(move || tools.analyze_wav(a.path)).await
    }
}

#[tool_handler]
impl ServerHandler for DawServer {
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let bound;
        let server = if let Some(automatic) = &self.automatic_session {
            let automatic = automatic.clone();
            let inspect = matches!(
                request.name.as_ref(),
                "session_state" | "project_summary" | "get_project" | "inspect_context" | "jam_status"
            );
            let resolved = tokio::task::spawn_blocking(move || automatic.tools(inspect))
                .await
                .map_err(|error| format!("Live DAW discovery failed: {error}"))
                .and_then(|result| result);
            let tools = match resolved {
                Ok(tools) => tools,
                Err(error) => return reply(Err(error)).map(Into::into),
            };
            // Pin all reads and writes in this call to the same socket.
            bound = Self {
                tools,
                automatic_session: None,
                tool_router: self.tool_router.clone(),
            };
            &bound
        } else {
            self
        };
        self.tool_router.call(ToolCallContext::new(server, request, context)).await
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::from_build_env())
            .with_instructions(
                "daw-ai project server. Read the current song, comments and revision (`inspect_context` or `project_summary`; in live mode `inspect_context` or `session_state`). \
                 Preserve what the musician asked to keep. For administrative edits (tempo, rename, mute, clip trim), edit directly without composition exercises. \
                 Prefer `compose` for related musical parts. For Studio Room use `claim_cue` with compact:true and `return_cue_draft` with part. Wait for the musician to Keep. Write native edits directly, avoid intermediate composition scripts. For creative work, choose one musical question and read a focused section of `composition_guide` (`melody`, `groove`, `texture`, `sound_design`, `mix_repair`, `listening`). \
                 Use `edit_batch` (a checked batch) for related live edits; reinspect a conflict. Check engine status (`applied_revision`) before claiming playback. \
                 Use scheduled notes for timing, rendered stereo for sound, `listen` for technical measurements, and listener feedback for preference. \
                 If audio did not reach you, say what the measurements show and offer the clip. Record only the listener's actual response."
                    .to_string(),
            )
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let first = args.next().ok_or_else(|| anyhow::anyhow!("usage: daw-mcp <project> | --live | --list-sessions | --session <socket>"))?;
    if first == "--list-sessions" {
        println!("{}", serde_json::to_string_pretty(&daw_io::session::discover()?)?);
        return Ok(());
    }
    let server = match first.as_str() {
        "--live" => DawServer::new(DawTools::new("live.daw.json".into()), true),
        "--session" => {
            let socket = args.next().ok_or_else(|| anyhow::anyhow!("--session needs a socket path"))?;
            let store = ProjectStore::live(socket.into()).map_err(anyhow::Error::msg)?;
            DawServer::new(DawTools::with_store(store), false)
        }
        _ => DawServer::new(
            DawTools::new(daw_core::project::format::absolute(std::path::Path::new(&first))?),
            false,
        ),
    };
    let service = server.serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}
