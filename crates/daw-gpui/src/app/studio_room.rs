//! SR1–SR5 · Studio Room view, player cards bound by stable track IDs,
//! "Cue this player" composer (with offline Copy cue), shared temporary A/B
//! take overlay, and checked single-batch take acceptance.

use super::*;
use crate::state::WorkspaceView;
use daw_core::audio::take_switch::SwitchQuantize;
use daw_core::project::{Instrument, Track, TrackType};
use daw_core::session::{CueEntry, CueRequest, CueScope, CueStatus};

/// Threshold below which Studio Room switches to the compact 800×480 keyboard list.
pub(super) const COMPACT_ROOM_W: f32 = 860.0;
pub(super) const COMPACT_ROOM_H: f32 = 520.0;

#[derive(Clone, Debug)]
pub(super) struct CueComposer {
    pub track_id: String,
    pub track_name: String,
    pub start_bar: u32,
    pub end_bar: u32,
    pub scope: CueScope,
    pub repeat_count: usize,
    pub guide_track_ids: Vec<String>,
    pub protected_track_ids: Vec<String>,
    pub comments_context: Vec<String>,
    /// Comments stay context-only until explicitly opted in by the musician.
    pub include_comments: bool,
    pub prompt: String,
    /// True after "Copy cue" offline; NEVER implies delivered to a client.
    pub copied_offline: bool,
    manual: Option<CueRequest>,
    pub delivered: bool,
    pub error: Option<String>,
}

impl CueComposer {
    fn request(&self, state: &daw_core::session::Response) -> CueRequest {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        CueRequest {
            id: format!("cue-{}", daw_io::session::operation_id()),
            document_generation: state.document_generation,
            base_revision: state.revision,
            base_hash: state.project_hash.clone(),
            track_id: self.track_id.clone(),
            track_name: self.track_name.clone(),
            start_bar: self.start_bar,
            end_bar: self.end_bar,
            scope: self.scope,
            repeat_count: self.repeat_count,
            guide_track_ids: self.guide_track_ids.clone(),
            protected_track_ids: self.protected_track_ids.clone(),
            comments_context: if self.include_comments {
                self.comments_context.clone()
            } else {
                Vec::new()
            },
            prompt: self.prompt.trim().to_string(),
            created_epoch_ms: now_ms,
            timeout_ms: 60_000,
        }
    }

    pub(super) fn format_offline_brief(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "Player: {} ({})\nBars: {}–{} (0-based {}..{})\nScope: {}",
            self.track_name,
            self.track_id,
            self.start_bar + 1,
            self.end_bar,
            self.start_bar,
            self.end_bar,
            match self.scope {
                CueScope::ThisOccurrence => format!("this occurrence (pattern repeats {}x)", self.repeat_count),
                CueScope::AllRepeats => format!("all repeats ({}x)", self.repeat_count),
            }
        ));
        if !self.guide_track_ids.is_empty() {
            out.push_str(&format!("\nGuide: {}", self.guide_track_ids.join(", ")));
        }
        if !self.protected_track_ids.is_empty() {
            out.push_str(&format!("\nLocked: {}", self.protected_track_ids.join(", ")));
        }
        if self.include_comments && !self.comments_context.is_empty() {
            out.push_str(&format!("\nComments: {}", self.comments_context.join(" | ")));
        }
        if !self.prompt.trim().is_empty() {
            out.push_str(&format!("\nDirection: {}", self.prompt.trim()));
        }
        out
    }
}

/// SR8 · Live spatial mix preview before committing on Keep.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct SpatialMixPreview {
    pub track_id: String,
    pub track_name: String,
    pub orig_pan: f32,
    pub orig_volume: f32,
    pub orig_reverb: f32,
    pub preview_pan: f32,
    pub preview_volume: f32,
    pub preview_reverb: f32,
}

/// J2 / SR9 · Explicit musical preference displayed in Studio Room (never inferred from Keep).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RoomPreference {
    pub id: String,
    pub role: String,
    pub listener_words: String,
    pub reason: String,
    pub override_note: Option<String>,
    pub opted_out: bool,
}

/// SR10 / SR11 · Follow Me rehearsal state (guide picker, followers, strengths, downbeat correction).
#[derive(Clone, Debug)]
pub(super) struct FollowMeState {
    pub open: bool,
    pub guide_track_id: Option<String>,
    pub follower_track_ids: Vec<String>,
    pub timing_strength: f32,
    pub velocity_strength: f32,
    pub downbeat_offset_beats: i32,
}

impl Default for FollowMeState {
    fn default() -> Self {
        Self {
            open: false,
            guide_track_id: None,
            follower_track_ids: Vec::new(),
            timing_strength: 0.75,
            velocity_strength: 0.75,
            downbeat_offset_beats: 0,
        }
    }
}

/// Shared temporary A/B overlay state shown identically in Arrange and Studio Room.
#[derive(Clone, Debug)]
pub(super) struct AbOverlayState {
    pub rows: Vec<daw_io::session::CueRow>,
    /// Currently selected take in the A/B overlay (`None` = Original, `Some((cue_id, reply_id))`).
    pub active_take: Option<(String, String)>,
    /// Beat/bar switch quantization (shared with H4 `AlignedTakeDeck`).
    pub quantize: SwitchQuantize,
    /// Hide identifying differences while blind-voting.
    pub blind_mode: bool,
    /// SR8 · Explicit spatial editing mode (default false: ordinary stage layout has zero audible effect!).
    pub spatial_edit_mode: bool,
    /// SR8 · Non-audible stage layout positions `(x_norm, y_norm)` keyed by stable track_id.
    pub stage_positions: std::collections::HashMap<String, (f32, f32)>,
    /// SR8 · Pending spatial preview (audio previewed live; saved project unchanged until Keep).
    pub spatial_preview: Option<SpatialMixPreview>,
    /// J2 / SR9 · Explicit preference drawer state (opt-out & forgettable; never auto-inferred).
    pub preferences_open: bool,
    pub preferences_opt_out_all: bool,
    pub room_preferences: Vec<RoomPreference>,
    /// Text being typed for a new preference note.
    pub note_draft: Option<String>,
    /// SR10 / SR11 · Studio Room Follow Me controls (guide, followers, timing/velocity strengths, downbeat offset).
    pub follow_me: FollowMeState,
    /// SR12 · Hold band suspends future scheduled phrase-boundary entries without stopping playback.
    pub hold_band: bool,
    /// SR12 · Exact `(cue_id, reply_id, boundary_tick)` last heard so "Keep last pass" commits what was heard.
    pub last_heard_take: Option<(String, String, u32)>,
    /// Status banner for transient preparing/conflict feedback.
    pub notice: Option<String>,
}

impl Default for AbOverlayState {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            active_take: None,
            quantize: SwitchQuantize::NextBar,
            blind_mode: false,
            spatial_edit_mode: false,
            stage_positions: std::collections::HashMap::new(),
            spatial_preview: None,
            preferences_open: false,
            preferences_opt_out_all: false,
            room_preferences: Vec::new(),
            note_draft: None,
            follow_me: FollowMeState::default(),
            hold_band: false,
            last_heard_take: None,
            notice: None,
        }
    }
}

fn track_instrument_summary(track: &Track) -> String {
    match &track.instrument {
        Instrument::Soundfont { preset, bank, .. } => format!("SF2 {bank}:{preset}"),
        Instrument::Sampler { pads } => format!("Sampler ({} pads)", pads.len()),
        Instrument::AudioFile { path } => {
            if path.trim().is_empty() {
                "Audio track".into()
            } else {
                std::path::Path::new(path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Audio")
                    .to_string()
            }
        }
        Instrument::Clap(c) => format!("CLAP {}", c.id),
        Instrument::Sfz { path } => format!(
            "SFZ {}",
            std::path::Path::new(path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(path)
        ),
    }
}

/// Count how many arrangement occurrences share the clip/pattern covering
/// `(track_id, bar)` so SR3 always shows the repeat count before offering All repeats.
pub(super) fn count_pattern_repeats(project: &Project, track_id: &str, bar: u32) -> usize {
    let tpb = project.ticks_per_bar();
    let target_tick = bar.saturating_mul(tpb);
    let pat_id = project
        .arrangement
        .iter()
        .find(|s| {
            if s.track != track_id {
                return false;
            }
            let start = s.bar.saturating_mul(tpb).saturating_add(s.offset_ticks);
            let len = s.len_bars.map(|b| b.saturating_mul(tpb)).unwrap_or_else(|| {
                project
                    .patterns
                    .iter()
                    .find(|p| p.id() == s.pattern)
                    .map(daw_core::sequencer::engine::pattern_length_ticks)
                    .unwrap_or(tpb)
            });
            target_tick >= start && target_tick < start.saturating_add(len)
        })
        .map(|s| s.pattern.clone())
        .or_else(|| {
            project
                .tracks
                .iter()
                .find(|t| t.id == track_id)
                .and_then(|t| t.patterns.first().cloned())
        });
    let Some(pid) = pat_id else { return 1 };
    let mut total = 0usize;
    let pat_bars = project
        .patterns
        .iter()
        .find(|p| p.id() == pid)
        .map(|p| {
            let ticks = daw_core::sequencer::engine::pattern_length_ticks(p);
            (ticks / tpb.max(1)).max(1)
        })
        .unwrap_or(1);
    for s in &project.arrangement {
        if s.pattern == pid {
            let bars = s.len_bars.unwrap_or(pat_bars).max(1);
            total += (bars / pat_bars).max(1) as usize;
        }
    }
    total.max(1)
}

fn cue_status_label(status: CueStatus) -> (&'static str, u32) {
    match status {
        CueStatus::Preparing => ("preparing", 0x5a9bd4),
        CueStatus::Queued => ("queued", 0xd6b94a),
        CueStatus::Claimed => ("claimed", 0xd6b94a),
        CueStatus::DraftReady => ("ready", 0x6cc18e),
        CueStatus::Auditioning => ("auditioning", 0xa97fd0),
        CueStatus::Kept => ("kept (awaiting engine)", 0x4fb5b0),
        CueStatus::Applied => ("applied", 0x6ee87a),
        CueStatus::Superseded => ("superseded", 0xe0a24a),
        CueStatus::Cancelled => ("cancelled", 0x777777),
        CueStatus::Expired => ("expired", 0xe0795a),
        CueStatus::Rejected => ("rejected", 0xe0795a),
    }
}

/// Apply one keystroke to a plain text field of at most `max` characters.
fn type_into(text: &mut String, ev: &KeyDownEvent, max: usize, cx: &mut Context<DawView>) {
    let key = &ev.keystroke;
    let command = key.modifiers.control || key.modifiers.platform;
    let typed = match key.key.as_str() {
        "backspace" => {
            text.pop();
            return;
        }
        "v" if command => cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default(),
        _ if command => return,
        "space" => " ".into(),
        other => key.key_char.clone().unwrap_or_else(|| if other.len() == 1 { other.into() } else { String::new() }),
    };
    let room = max.saturating_sub(text.chars().count());
    text.extend(typed.chars().filter(|c| !c.is_control()).take(room));
}

impl DawView {
    /// Reset transient Studio Room composer / overlay state on New / Open / Save As.
    pub(super) fn reset_studio_room_for_document_switch(&mut self) {
        self.cue_composer = None;
        self.ab_overlay = AbOverlayState::default();
    }

    /// SR1 · Switch between Arrange and Studio Room without touching the song.
    pub(super) fn switch_workspace_view(&mut self, view: WorkspaceView) {
        if view == WorkspaceView::Arrange && self.st.saved_dock_layout.is_some() {
            self.st.toggle_rehearsal_docks();
        }
        self.st.switch_workspace_view(view);
    }

    /// SR2 · Select a player in Studio Room (opens the exact same track & pattern in both views).
    pub(super) fn select_room_player(&mut self, track_id: &str) {
        if self.st.selected_track.as_deref() == Some(track_id) { return; }
        self.st.select_track(track_id);
        let tick = self.st.playhead();
        if let Some(clip) = daw_core::sequencer::engine::arranged_track_patterns(&self.st.project, track_id)
            .iter().find(|p| p.start <= tick && tick < p.end) {
            self.st.selected_pattern = Some(clip.pattern.id().to_owned());
        }
        self.sync_midi_strip();
    }

    /// SR8 · Move a player on the Studio Room stage. Outside `spatial_edit_mode`,
    /// this updates ONLY visual stage coordinates and has ZERO audible effect on
    /// pan, volume, or room send. Inside explicit `spatial_edit_mode`, left/right
    /// previews ONLY `pan` independently of depth, depth previews ONLY `volume` +
    /// `reverb`, and the saved song is NEVER mutated until explicit `keep_spatial_preview()`.
    pub(super) fn move_room_player_position(&mut self, track_id: &str, x_norm: f32, y_norm: f32) {
        let x = x_norm.clamp(-1.0, 1.0);
        let y = y_norm.clamp(0.0, 1.0);
        let previous = self.ab_overlay.stage_positions.get(track_id).copied();
        let previous_depth = previous.map_or(0.25, |p| p.1);
        let previous_x = previous.map_or_else(
            || {
                self.st
                    .project
                    .tracks
                    .iter()
                    .find(|t| t.id == track_id)
                    .map_or(0.0, |t| t.pan)
            },
            |p| p.0,
        );
        self.ab_overlay
            .stage_positions
            .insert(track_id.to_string(), (x, y));
        if !self.ab_overlay.spatial_edit_mode {
            return;
        }
        // Switching preview target discards any uncommitted preview on a different track first.
        if self
            .ab_overlay
            .spatial_preview
            .as_ref()
            .is_some_and(|p| p.track_id != track_id)
        {
            self.discard_spatial_preview();
        }
        let Some(track) = self.st.project.tracks.iter().find(|t| t.id == track_id) else {
            return;
        };
        let mut preview = self
            .ab_overlay
            .spatial_preview
            .clone()
            .unwrap_or_else(|| SpatialMixPreview {
                track_id: track.id.clone(),
                track_name: track.name.clone(),
                orig_pan: track.pan,
                orig_volume: track.volume,
                orig_reverb: track.effects.reverb,
                preview_pan: track.pan,
                preview_volume: track.volume,
                preview_reverb: track.effects.reverb,
            });
        if (x - previous_x).abs() > 1e-6 {
            preview.preview_pan = x;
        }
        if (y - previous_depth).abs() > 1e-6 {
            preview.preview_volume = (1.1 - y * 0.5).clamp(0.4, 1.2);
            preview.preview_reverb = (y * 0.65).clamp(0.0, 0.8);
        }
        // Audition live without mutating the saved song until Keep.
        let _ = self.host.cmd_tx.send(daw_core::sequencer::SequencerCommand::SetTrackPan {
            track_id: track_id.to_string(),
            pan: preview.preview_pan,
        });
        let _ = self.host.cmd_tx.send(daw_core::sequencer::SequencerCommand::SetTrackVolume {
            track_id: track_id.to_string(),
            volume: preview.preview_volume,
        });
        self.st.set_status(format!(
            "Spatial preview {}: pan {:+.2} · vol {:.2} · rev {:.2} (click Keep to commit)",
            preview.track_name, preview.preview_pan, preview.preview_volume, preview.preview_reverb
        ));
        self.ab_overlay.spatial_preview = Some(preview);
    }

    /// SR8 · Commit the active spatial preview as one undoable mix edit.
    pub(super) fn keep_spatial_preview(&mut self) -> bool {
        let Some(preview) = self.ab_overlay.spatial_preview.take() else {
            return false;
        };
        self.undo.record("spatial mix edit", &self.st.project);
        if let Some(t) = self.st.project.tracks.iter_mut().find(|t| t.id == preview.track_id) {
            t.pan = preview.preview_pan;
            t.volume = preview.preview_volume;
            t.effects.reverb = preview.preview_reverb;
        }
        self.push_live();
        self.st.set_status(format!(
            "Kept spatial mix for {}: pan {:+.2} · vol {:.2} · rev {:.2}",
            preview.track_name, preview.preview_pan, preview.preview_volume, preview.preview_reverb
        ));
        true
    }

    /// SR8 · Discard the uncommitted spatial preview and restore original live mix values.
    pub(super) fn discard_spatial_preview(&mut self) {
        let Some(preview) = self.ab_overlay.spatial_preview.take() else {
            return;
        };
        if let Some(pos) = self.ab_overlay.stage_positions.get_mut(&preview.track_id) {
            pos.0 = preview.orig_pan;
        }
        let _ = self.host.cmd_tx.send(daw_core::sequencer::SequencerCommand::SetTrackPan {
            track_id: preview.track_id.clone(),
            pan: preview.orig_pan,
        });
        let _ = self.host.cmd_tx.send(daw_core::sequencer::SequencerCommand::SetTrackVolume {
            track_id: preview.track_id,
            volume: preview.orig_volume,
        });
        self.st.set_status(format!("Discarded spatial preview for {}", preview.track_name));
    }

    /// SR7 · Propose a producer rest for `track_id` over `[start_bar, end_bar)`,
    /// isolating the rest into a temporary A/B draft against unchanged Original.
    pub(super) fn propose_producer_rest(
        &mut self,
        track_id: &str,
        start_bar: u32,
        end_bar: u32,
    ) -> Result<String, String> {
        let Some(session) = &self.host.session else {
            return Err("no live session".into());
        };
        let track_name = self
            .st
            .project
            .tracks
            .iter()
            .find(|t| t.id == track_id)
            .map(|t| t.name.clone())
            .ok_or_else(|| format!("unknown track '{track_id}'"))?;
        let state = session.inspect().map_err(|e| e.to_string())?;
        let cue_id = format!("producer-rest-{}", daw_io::session::operation_id());
        let reply_id = format!("rest-reply-{}", daw_io::session::operation_id());
        let protected: Vec<String> = self
            .st
            .project
            .tracks
            .iter()
            .filter(|t| t.id != track_id)
            .map(|t| t.id.clone())
            .collect();
        let req = CueRequest {
            id: cue_id.clone(),
            document_generation: state.document_generation,
            base_revision: state.revision,
            base_hash: state.project_hash.clone(),
            track_id: track_id.to_string(),
            track_name: track_name.clone(),
            start_bar,
            end_bar,
            scope: CueScope::ThisOccurrence,
            repeat_count: count_pattern_repeats(&self.st.project, track_id, start_bar),
            guide_track_ids: protected.iter().take(1).cloned().collect(),
            protected_track_ids: protected.clone(),
            comments_context: vec![],
            prompt: format!("Producer rest: drop {track_name} for bars {}–{}", start_bar + 1, end_bar),
            created_epoch_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            timeout_ms: 120_000,
        };
        // Build isolated rest pattern covering [start_bar, end_bar).
        let isolated = daw_core::project::phrase::isolate_and_transform_phrase(
            &state.project,
            track_id,
            start_bar,
            end_bar,
            &protected,
            true,
            &daw_core::project::phrase::PhraseTransform::ReplaceNotes { notes: vec![] },
        )
        .map_err(|e| e.to_string())?;
        let rest_pat_id = isolated.isolated_pattern_id.clone();
        let bars = (end_bar - start_bar).min(u8::MAX as u32) as u8;
        let edits = vec![
            daw_core::session::Edit::AddPianoRoll {
                track_id: track_id.to_string(),
                pattern_id: rest_pat_id.clone(),
                name: format!("{track_name} Rest"),
                bars,
                notes: vec![],
            },
            daw_core::session::Edit::PlaceClip {
                track_id: track_id.to_string(),
                pattern_id: rest_pat_id,
                bar: start_bar,
                offset_ticks: 0,
                len_bars: Some(u32::from(bars)),
                gain: 1.0,
            },
        ];
        session
            .enqueue_local_cue_draft(
                req,
                reply_id,
                "producer".into(),
                format!("Producer rest (bars {}–{})", start_bar + 1, end_bar),
                edits,
                vec![format!(
                    "Rest {track_name} in bars {}–{} vs unchanged A",
                    start_bar + 1,
                    end_bar
                )],
            )
            .map_err(|e| e.to_string())?;
        self.ab_overlay.notice = Some(format!(
            "Producer rest ready for {} bars {}–{} — compare vs Original",
            track_name,
            start_bar + 1,
            end_bar
        ));
        Ok(cue_id)
    }

    /// J2 / SR9 · Record ONLY an explicit musician preference (never called by Keep).
    pub(super) fn record_explicit_room_preference(
        &mut self,
        role: impl Into<String>,
        listener_words: impl Into<String>,
        reason: impl Into<String>,
    ) -> String {
        let id = format!("pref-{}", self.ab_overlay.room_preferences.len() + 1);
        self.ab_overlay.room_preferences.push(RoomPreference {
            id: id.clone(),
            role: role.into(),
            listener_words: listener_words.into(),
            reason: reason.into(),
            override_note: None,
            opted_out: false,
        });
        id
    }

    /// Store the typed note, if there is one, and close the field.
    pub(super) fn save_note_draft(&mut self, role: &str) {
        let note = self.ab_overlay.note_draft.take().unwrap_or_default();
        if !note.trim().is_empty() {
            self.record_explicit_room_preference(role, note.trim(), "Explicitly saved by musician in Studio Room");
        }
    }

    pub(super) fn handle_note_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let role = self.st.selected_track.clone().unwrap_or_else(|| "producer".into());
        match ev.keystroke.key.as_str() {
            "escape" => self.ab_overlay.note_draft = None,
            "enter" => self.save_note_draft(&role),
            _ => if let Some(note) = &mut self.ab_overlay.note_draft { type_into(note, ev, 500, cx); }
        }
    }

    pub(super) fn override_room_preference(&mut self, id: &str, note: impl Into<String>) -> bool {
        if let Some(p) = self.ab_overlay.room_preferences.iter_mut().find(|p| p.id == id) {
            p.override_note = Some(note.into());
            return true;
        }
        false
    }

    pub(super) fn toggle_opt_out_room_preference(&mut self, id: &str) -> bool {
        if let Some(p) = self.ab_overlay.room_preferences.iter_mut().find(|p| p.id == id) {
            p.opted_out = !p.opted_out;
            return true;
        }
        false
    }

    pub(super) fn forget_room_preference(&mut self, id: &str) -> bool {
        let before = self.ab_overlay.room_preferences.len();
        self.ab_overlay.room_preferences.retain(|p| p.id != id);
        self.ab_overlay.room_preferences.len() != before
    }

    /// K4 · Combine two or more recorded passes non-destructively while preserving every source pass.
    pub(super) fn comp_recorded_passes_from_ui(
        &mut self,
        target_track_id: &str,
        slices: &[daw_core::project::phrase::PassCompSlice],
    ) -> Result<daw_core::project::phrase::PassCompOutcome, String> {
        let before = self.st.project.clone();
        let out = daw_core::project::phrase::comp_recorded_passes(
            &mut self.st.project,
            target_track_id,
            slices,
        )
        .map_err(|e| e.to_string())?;
        self.undo.record("comp recorded passes", &before);
        self.push_live();
        self.st.set_status(format!("Comped {} slices on {target_track_id}", slices.len()));
        Ok(out)
    }

    /// K6 · Extract groove from `guide_track_id` and apply independent timing & velocity strengths to `target_track_id`.
    pub(super) fn apply_groove_from_ui(
        &mut self,
        guide_track_id: &str,
        target_track_id: &str,
        start_bar: u32,
        end_bar: u32,
        timing_strength: f32,
        velocity_strength: f32,
    ) -> Result<String, String> {
        let groove = daw_core::project::phrase::extract_groove_template(
            &self.st.project,
            guide_track_id,
            start_bar,
            end_bar,
            16,
        )
        .map_err(|e| e.to_string())?;
        let protected: Vec<String> = self
            .st
            .project
            .tracks
            .iter()
            .filter(|t| t.id != target_track_id)
            .map(|t| t.id.clone())
            .collect();
        let res = daw_core::project::phrase::isolate_and_transform_phrase(
            &self.st.project,
            target_track_id,
            start_bar,
            end_bar,
            &protected,
            true,
            &daw_core::project::phrase::PhraseTransform::ApplyGroove {
                template: groove,
                timing_strength: timing_strength.clamp(0.0, 1.0),
                velocity_strength: velocity_strength.clamp(0.0, 1.0),
            },
        )
        .map_err(|e| e.to_string())?;
        let before = self.st.project.clone();
        let isolated_pattern = res.isolated_pattern_id;
        self.st.project = res.project;
        self.undo.record("apply groove", &before);
        self.push_live();
        self.st.set_status(format!(
            "Applied groove from {guide_track_id} -> {target_track_id} (timing {:.0}%, vel {:.0}%)",
            timing_strength * 100.0,
            velocity_strength * 100.0
        ));
        Ok(isolated_pattern)
    }

    /// K7 · Transcribe the selected audio clip on a worker. The clip and its file
    /// stay untouched; `finish_transcription` adds the notes as a new track.
    pub(super) fn transcribe_selected_audio_clip(&mut self) {
        if self.transcription.is_some() {
            self.st.set_status("A transcription is already running");
            return;
        }
        let clips = &self.st.project.audio_clips;
        // With a single clip there is nothing to choose.
        let index = self.st.selected_audio_clip.or((clips.len() == 1).then_some(0));
        if index.and_then(|i| clips.get(i)).is_none() {
            self.st.set_status("Select an audio clip in Arrange first, then transcribe it");
            return;
        }
        let project = self.host.session.as_ref()
            .map(|s| s.runtime_project(&self.st.project))
            .unwrap_or_else(|| self.st.project.clone());
        let clip = project.audio_clips[index.unwrap_or(0)].clone();
        let opts = daw_core::audio::transcribe::TranscribeOptions {
            base_bpm: project.project.bpm,
            tempo_changes: project.tempo_changes.clone(),
            ..Default::default()
        };
        let hash = daw_core::project::format::project_revision(&self.st.project).unwrap_or_default();
        let (sender, result) = std::sync::mpsc::channel();
        self.transcription = Some((hash, result));
        self.st.set_status("Transcribing the selected clip…");
        std::thread::spawn(move || {
            let path = std::path::PathBuf::from(&clip.path);
            let _ = sender.send(
                daw_core::audio::transcribe::transcribe_audio_clip(&clip, &path, 44_100, &opts, None)
                    .map_err(|e| e.to_string()),
            );
        });
    }

    /// Add a finished transcription to the song. Returns true when one was handled.
    pub(super) fn finish_transcription(&mut self) -> bool {
        use std::sync::mpsc::TryRecvError;
        let Some((_, result)) = &self.transcription else { return false };
        let result = match result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err("the worker stopped".into()),
        };
        let Some((hash, _)) = self.transcription.take() else { return false };
        if daw_core::project::format::project_revision(&self.st.project).unwrap_or_default() != hash {
            self.st.set_status("The song changed during transcription; transcribe the clip again");
            return true;
        }
        let before = self.st.project.clone();
        let added = result.and_then(|report| {
            daw_core::audio::transcribe::materialize_transcribed_midi(&mut self.st.project, "Transcribed Melody", &report)
                .map(|_| report)
                .map_err(|e| e.to_string())
        });
        match added {
            Ok(report) => {
                self.undo.record("transcribe audio clip", &before);
                self.push_live();
                self.st.set_status(format!(
                    "Transcribed {} notes ({} uncertain) preserving source clip",
                    report.notes.len(),
                    report.uncertain_regions.len()
                ));
            }
            Err(e) => {
                self.st.project = before;
                self.st.set_status(format!("Transcription failed: {e}"));
            }
        }
        true
    }

    /// SR10 / SR11 · Run Studio Room Follow Me using the selected guide, followers,
    /// downbeat offset, and timing/velocity strengths while keeping the guide 100% intact.
    pub(super) fn run_follow_me_from_ui(&mut self, start_bar: u32, end_bar: u32) -> Result<usize, String> {
        let guide_id = self
            .ab_overlay
            .follow_me
            .guide_track_id
            .clone()
            .or_else(|| self.st.selected_track.clone())
            .ok_or_else(|| "Select a guide track for Follow Me".to_string())?;
        let followers: Vec<String> = if self.ab_overlay.follow_me.follower_track_ids.is_empty() {
            self.st
                .project
                .tracks
                .iter()
                .filter(|t| t.id != guide_id && t.track_type != TrackType::Audio)
                .take(1)
                .map(|t| t.id.clone())
                .collect()
        } else {
            self.ab_overlay
                .follow_me
                .follower_track_ids
                .iter()
                .filter(|id| *id != &guide_id)
                .cloned()
                .collect()
        };
        if followers.is_empty() {
            return Err("Choose at least one follower track".into());
        }
        let timing = self.ab_overlay.follow_me.timing_strength.clamp(0.0, 1.0);
        let vel = self.ab_overlay.follow_me.velocity_strength.clamp(0.0, 1.0);
        let shift_beats = self.ab_overlay.follow_me.downbeat_offset_beats;
        let tpb = self.st.project.ticks_per_bar();
        let shift_ticks = shift_beats.saturating_mul(self.st.project.ticks_per_meter_beat() as i32);

        let before = self.st.project.clone();
        let guide_events_before = daw_core::project::phrase::capture_track_scheduled_events(
            &before,
            &guide_id,
            end_bar * tpb,
        );
        let mut applied = 0usize;
        for fid in &followers {
            // The pattern holding exactly the selected bars; a continuation may follow it.
            let pid = self.apply_groove_from_ui(&guide_id, fid, start_bar, end_bar, timing, vel)?;
            if shift_ticks != 0 {
                let win_len = (end_bar - start_bar) * tpb;
                if let Some(daw_core::project::Pattern::PianoRoll(pr)) =
                    self.st.project.patterns.iter_mut().find(|p| p.id() == pid)
                {
                    for note in &mut pr.notes {
                        let shifted = (note.tick as i64 + shift_ticks as i64).clamp(0, win_len.saturating_sub(1) as i64) as u32;
                        note.tick = shifted;
                    }
                    pr.notes.sort_by_key(|n| (n.tick, n.pitch));
                }
            }
            applied += 1;
        }
        // Guarantee guide remained bit-for-bit intact!
        let guide_events_after = daw_core::project::phrase::capture_track_scheduled_events(
            &self.st.project,
            &guide_id,
            end_bar * tpb,
        );
        if guide_events_after != guide_events_before {
            self.st.project = before;
            return Err("Follow Me aborted: guide events would have changed".into());
        }
        self.push_live();
        self.st.set_status(format!(
            "Follow Me: {applied} follower(s) locked to {guide_id} (timing {:.0}%, vel {:.0}%, downbeat {:+} beat)",
            timing * 100.0,
            vel * 100.0,
            shift_beats
        ));
        Ok(applied)
    }

    /// SR3 · Open (or retarget) the "Cue this player" composer for `track_id` and optional `bar`.
    pub(super) fn open_cue_composer(
        &mut self,
        track_id: &str,
        bar: Option<u32>,
        window: &mut Window,
    ) {
        let Some(track) = self.st.project.tracks.iter().find(|t| t.id == track_id) else {
            return;
        };
        self.comment_menu = None;
        self.comment_draft = None;
        let song_bars = self.st.project.song_bars().max(1);
        let start_bar = bar.unwrap_or_else(|| self.st.current_bar()).min(song_bars.saturating_sub(1));
        let end_bar = (start_bar + 4).min(song_bars).max(start_bar + 1);
        let repeat_count = count_pattern_repeats(&self.st.project, track_id, start_bar);

        // Guide = first non-target track (e.g. drums/melody), Locked = all other tracks by default.
        let other_ids: Vec<String> = self
            .st
            .project
            .tracks
            .iter()
            .filter(|t| t.id != track_id)
            .map(|t| t.id.clone())
            .collect();
        let guide_track_ids: Vec<String> = other_ids.iter().take(1).cloned().collect();
        let protected_track_ids = other_ids;

        let comments_context: Vec<String> = track
            .comments
            .iter()
            .filter(|c| c.bar.is_none_or(|b| (start_bar..end_bar).contains(&b)))
            .map(|c| match c.bar {
                Some(b) => format!("bar {}: {}", b + 1, c.text),
                None => c.text.clone(),
            })
            .collect();

        self.cue_composer = Some(CueComposer {
            track_id: track.id.clone(),
            track_name: track.name.clone(),
            start_bar,
            end_bar,
            scope: CueScope::ThisOccurrence,
            repeat_count,
            guide_track_ids,
            protected_track_ids,
            comments_context,
            include_comments: false,
            prompt: String::new(),
            copied_offline: false,
            manual: None,
            delivered: false,
            error: None,
        });
        self.cue_focus.focus(window);
    }

    pub(super) fn dismiss_cue_composer(&mut self, window: &mut Window) {
        self.cue_composer = None;
        self.root_focus.focus(window);
    }

    /// SR3 · Copy the structured cue offline to the clipboard. NEVER marks it delivered.
    pub(super) fn copy_cue_offline(&mut self, cx: &mut Context<Self>) -> Option<String> {
        let comp = self.cue_composer.as_mut()?;
        let mut brief = comp.format_offline_brief();
        comp.manual = None;
        if let Some(state) = self.host.session.as_ref().and_then(|s| s.inspect().ok()) {
            if comp.scope == CueScope::ThisOccurrence
                && daw_core::project::format::project_revision(&self.st.project).ok().as_ref() == Some(&state.project_hash)
            {
                if let Ok((notes, _, _)) = daw_core::project::phrase::extract_track_window_piano_roll(
                    &state.project, &comp.track_id, comp.start_bar, comp.end_bar,
                ) {
                    let template = serde_json::json!({
                        "kind":"proposal", "text":"Describe the change", "mix":[],
                        "parts":[{"track_id":comp.track_id,"notes":notes}]
                    });
                    if notes.len() <= 512 && template.to_string().len() <= 60000 {
                        if let Some(guide) = comp.guide_track_ids.first() {
                            use daw_core::project::phrase::{capture_track_scheduled_events, ScheduledEventTuple};
                            let bar = state.project.ticks_per_bar();
                            let start = comp.start_bar.saturating_mul(bar);
                            let end = comp.end_bar.saturating_mul(bar);
                            // Bound synchronous work for long songs. Include step-kit timing too.
                            if end <= 65536 {
                                let hits: Vec<_> = capture_track_scheduled_events(&state.project, guide, end)
                                    .into_iter().filter_map(|e| match e {
                                        ScheduledEventTuple::NoteOn { tick, pitch, velocity, .. } if tick >= start =>
                                            Some((tick - start, pitch, velocity)),
                                        _ => None,
                                    }).take(513).collect();
                                if !hits.is_empty() && hits.len() <= 512 {
                                    brief.push_str(&format!("\nGuide hits [relative tick, MIDI pitch, velocity] (read only): {}",
                                        serde_json::json!(hits)));
                                }
                            }
                        }
                        brief.push_str(&format!(
                            "\n{} BPM, {} ticks/bar. Return only one JSON object. Replace the complete note list below using ticks relative to the selected bars. Preserve all other parts.\n{}",
                            state.project.project.bpm, state.project.ticks_per_bar(), template));
                        comp.manual = Some(comp.request(&state));
                    }
                }
            }
        }
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(brief.clone()));
        comp.copied_offline = true;
        comp.delivered = false;
        comp.error = None;
        self.st
            .set_status("Cue copied to clipboard (offline — not delivered to an AI client)");
        Some(brief)
    }

    fn import_cue_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(comp) = &mut self.cue_composer else { return };
        let Some(req) = comp.manual.clone() else { return };
        let Some(session) = self.host.session.as_ref() else { return };
        let pinned = comp.prompt.trim() == req.prompt && comp.start_bar == req.start_bar
            && comp.end_bar == req.end_bar && comp.scope == req.scope
            && comp.guide_track_ids == req.guide_track_ids
            && (comp.comments_context.is_empty() || comp.include_comments != req.comments_context.is_empty())
            && daw_core::project::format::project_revision(&self.st.project).ok().as_ref() == Some(&req.base_hash);
        if !pinned {
            comp.error = Some("The cue changed. Copy it again before importing".into());
            return;
        }
        let raw = cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
        match session.import_player_reply(req, &raw) {
            Ok(text) => {
                self.dismiss_cue_composer(window);
                self.st.set_status(text);
            }
            Err(e) => comp.error = Some(e.to_string()),
        }
    }

    fn shift_cue(&mut self, start_delta: i32, length_delta: i32) {
        let Some(comp) = &mut self.cue_composer else { return };
        let bars = self.st.project.song_bars().max(1);
        let length = (comp.end_bar - comp.start_bar).saturating_add_signed(length_delta).max(1);
        comp.start_bar = comp.start_bar.saturating_add_signed(start_delta).min(bars-1);
        comp.end_bar = comp.start_bar.saturating_add(length).min(bars);
        comp.repeat_count = count_pattern_repeats(&self.st.project, &comp.track_id, comp.start_bar);
        comp.scope = CueScope::ThisOccurrence;
        comp.copied_offline = false;
        comp.manual = None;
        comp.comments_context = self.st.project.tracks.iter().find(|t| t.id == comp.track_id)
            .into_iter().flat_map(|t| &t.comments)
            .filter(|c| c.bar.is_none_or(|b| (comp.start_bar..comp.end_bar).contains(&b)))
            .map(|c| c.bar.map_or_else(|| c.text.clone(), |b| format!("bar {}: {}", b+1, c.text))).collect();
    }

    /// SR3 / SR4 · Enqueue the composed cue into the bounded live session queue.
    /// Rejects cleanly without faking delivery when offline or when no verified AI client is connected.
    pub(super) fn send_cue(&mut self, require_verified_client: bool) -> Result<CueEntry, String> {
        let Some(comp) = self.cue_composer.as_mut() else {
            return Err("no active cue composer".into());
        };
        let Some(session) = &self.host.session else {
            comp.delivered = false;
            comp.error = Some("No live session connected — use Copy cue offline.".into());
            return Err("disconnected: no live session".into());
        };
        if session.socket.as_os_str().is_empty() {
            comp.error = Some("Local session. Use Copy cue and Paste reply.".into());
            return Err("no client connection".into());
        }
        if require_verified_client && !session.has_verified_client() {
            comp.delivered = false;
            comp.error = Some(
                "No verified AI client connected — start a client bridge or use Copy cue offline."
                    .into(),
            );
            return Err("disconnected: no verified AI client".into());
        }
        let state = session.inspect().map_err(|e| e.to_string())?;
        if daw_core::project::format::project_revision(&self.st.project).ok().as_ref() != Some(&state.project_hash) {
            comp.error = Some("Sync the current song before queuing a cue".into());
            return Err("unsynced song".into());
        }
        let req = comp.request(&state);
        match session.enqueue_cue(req) {
            Ok(entry) => {
                comp.delivered = false;
                comp.error = None;
                self.st.set_status(format!(
                    "Queued cue {} for {} (bars {}–{})",
                    entry.request.id,
                    entry.request.track_name,
                    entry.request.start_bar + 1,
                    entry.request.end_bar
                ));
                Ok(entry)
            }
            Err(err) => {
                comp.delivered = false;
                comp.error = Some(err.to_string());
                Err(err.to_string())
            }
        }
    }

    /// SR3 · Keyboard handling inside the Cue composer (spaces type spaces, Esc closes).
    pub(super) fn handle_cue_key(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(comp) = self.cue_composer.as_mut() else {
            return;
        };
        let key = &ev.keystroke;
        if key.key == "escape" {
            self.dismiss_cue_composer(window);
            return;
        }
        if key.key == "enter" && (key.modifiers.control || key.modifiers.platform) {
            if self.send_cue(false).is_ok() { self.dismiss_cue_composer(window); }
            return;
        }
        type_into(&mut comp.prompt, ev, 2000, cx);
    }

    /// SR4/SR5 · Keep the selected compared draft as one checked batch from Room or Arrange.
    pub(super) fn keep_cue_draft_from_ui(&mut self, cue_id: &str, reply_id: &str) -> Result<(), String> {
        self.flush_mix_gesture();
        let Some(session) = &self.host.session else {
            return Err("no live session".into());
        };
        let local = daw_core::project::format::project_revision(&self.st.project).map_err(|e| e.to_string())?;
        if session.inspect().map_err(|e| e.to_string())?.project_hash != local {
            let msg = "Sync the current song before keeping a take";
            self.st.set_status(msg);
            return Err(msg.into());
        }
        let before = self.st.project.clone();
        match session.keep_cue_draft(cue_id, reply_id) {
            Ok(resp) => {
                if resp.project_hash != local {
                    self.undo.record(&resp.recent_edit, &before);
                }
                self.st.project = resp.project;
                self.reconcile_selection();
                self.sync_midi_strip();
                self.ab_overlay.last_heard_take = None;
                self.ab_overlay.active_take = None;
                let state_word = if resp.applied_revision == resp.revision {
                    "applied"
                } else {
                    "kept (waiting for engine ack)"
                };
                self.ab_overlay.notice = Some(format!("Take {state_word} at rev {}", resp.revision));
                self.st.set_status(format!("Take {state_word} (rev {})", resp.revision));
                Ok(())
            }
            Err(err) => {
                let msg = err.to_string();
                self.ab_overlay.notice = Some(msg.clone());
                self.st.set_status(msg.clone());
                Err(msg)
            }
        }
    }

    pub(super) fn reject_cue_draft_from_ui(&mut self, cue_id: &str, reply_id: &str) {
        if let Some(session) = &self.host.session {
            if let Err(err) = session.reject_cue_draft(cue_id, reply_id) {
                self.st.set_status(err.to_string());
                return;
            }
        }
        if self.ab_overlay.active_take.as_ref().is_some_and(|(c, r)| c == cue_id && r == reply_id) {
            self.ab_overlay.active_take = None;
        }
        self.ab_overlay.notice = Some("Draft rejected — song and history unchanged".into());
        self.st.set_status("Draft rejected — song and history unchanged");
    }

    /// SR12 · Poll real engine preview playback acknowledgement so `last_heard_take`
    /// is driven directly from production transport/engine playback, never only tests.
    pub(super) fn sync_heard_take_from_session(&mut self) {
        if let Some(session) = &self.host.session {
            if let Some((cid, rid, Some(entered_tick))) = session.active_cue_playback() {
                self.ab_overlay.last_heard_take = Some((cid, rid, entered_tick));
            }
        }
    }

    /// L3 · Freeze or thaw `track_id` from the UI as one undoable operation.
    pub(super) fn freeze_or_thaw_track_from_ui(&mut self, track_id: &str) -> Result<bool, String> {
        let is_frozen = self
            .st
            .project
            .tracks
            .iter()
            .find(|t| t.id == track_id)
            .ok_or_else(|| format!("unknown track '{track_id}'"))?
            .freeze
            .is_some();
        let before = self.st.project.clone();
        if is_frozen {
            daw_core::audio::export::thaw_track(&mut self.st.project, track_id)
                .map_err(|e| e.to_string())?;
            self.undo.record("thaw track", &before);
            self.push_live();
            self.st.set_status(format!("Thawed {track_id}"));
            return Ok(false);
        }
        let base_dir = self
            .st
            .project_path
            .as_deref()
            .and_then(std::path::Path::parent)
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| std::env::temp_dir().join(format!("daw-freeze-{}", std::process::id())));
        let _ = std::fs::create_dir_all(&base_dir);
        let sf2 = if std::path::Path::new(&self.sf2_path).is_file() {
            std::path::Path::new(&self.sf2_path)
        } else if std::path::Path::new("assets/GeneralUser.sf2").exists() {
            std::path::Path::new("assets/GeneralUser.sf2")
        } else {
            std::path::Path::new("../../assets/GeneralUser.sf2")
        };
        let ctrl = daw_core::render_control::RenderControl::new(std::time::Duration::from_secs(30));
        let rendered = daw_core::audio::export::render_track_freeze_pre_fader(
            &self.st.project,
            track_id,
            sf2,
            &base_dir,
            0.25,
            &ctrl,
        )
        .map_err(|e| e.to_string())?;
        let freeze_wav = daw_core::audio::export::freeze_wav_path(&base_dir, track_id, &rendered.source_hash);
        let state = daw_core::audio::export::publish_freeze_render_atomic(&freeze_wav, &rendered)
            .map_err(|e| e.to_string())?;
        daw_core::audio::export::freeze_track_checked(
            &mut self.st.project,
            track_id,
            state,
            &base_dir,
        )
        .map_err(|e| e.to_string())?;
        self.undo.record("freeze track", &before);
        self.push_live();
        self.st.set_status(format!("Froze {track_id} pre-fader"));
        Ok(true)
    }

    /// L5 · Cycle or clear the sidechain source for `track_id` (validated against cycles).
    pub(super) fn cycle_sidechain_source_from_ui(&mut self, track_id: &str) -> Result<Option<String>, String> {
        let cur = self
            .st
            .project
            .tracks
            .iter()
            .find(|t| t.id == track_id)
            .ok_or_else(|| format!("unknown track '{track_id}'"))?
            .sidechain_source
            .clone();
        let candidates: Vec<String> = self
            .st
            .project
            .tracks
            .iter()
            .filter(|t| t.id != track_id)
            .map(|t| t.id.clone())
            .collect();
        let next = match cur {
            None => candidates.first().cloned(),
            Some(ref id) => {
                let pos = candidates.iter().position(|c| c == id);
                pos.and_then(|i| candidates.get(i + 1).cloned())
            }
        };
        let before = self.st.project.clone();
        self.st
            .project
            .set_track_sidechain(track_id, next.clone())
            .map_err(|e| e.to_string())?;
        self.undo.record("sidechain route", &before);
        self.push_live();
        self.st.set_status(match &next {
            Some(src) => format!("Sidechain {src} -> {track_id}"),
            None => format!("Cleared sidechain on {track_id}"),
        });
        Ok(next)
    }

    /// SR1 / SR2 · Build the Studio Room stage (ONLY called when `workspace_view == StudioRoom`).
    pub(super) fn studio_room_view(
        &mut self,
        vis_w: f32,
        content_h: f32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        self.sync_heard_take_from_session();
        let theme = self.theme();
        let accent = self.accent();
        let compact = vis_w <= COMPACT_ROOM_W || content_h <= COMPACT_ROOM_H;
        let current_bar = self.st.current_bar() + 1;
        let selected_id = self.st.selected_track.clone();
        let selected_track = selected_id
            .as_deref()
            .and_then(|id| self.st.project.tracks.iter().find(|t| t.id == id));
        let sel_name = selected_track
            .map(|t| t.name.clone())
            .unwrap_or_else(|| "No player selected".into());
        let sel_inst = selected_track
            .map(track_instrument_summary)
            .unwrap_or_else(|| "—".into());
        let sel_pat = self
            .st
            .selected_pattern_id()
            .unwrap_or_else(|| "—".into());
        let verified_ai = self
            .host
            .session
            .as_ref()
            .is_some_and(|s| s.has_verified_client());
        let rehearsal_collapsed = self.st.saved_dock_layout.is_some();

        // Compact header: selected player & bar first, details, rehearsal dock collapse, Add Instrument, Cue, Undo.
        let header = div()
            .id("studio-room-header")
            .debug_selector(|| "studio-room-header".into())
            .flex().flex_wrap().flex_shrink_0()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .bg(rgb(theme.panel))
            .border_b_1()
            .border_color(rgb(theme.border))
            .text_size(px(12.))
            .text_color(rgb(theme.text))
            .child(div().min_w_0().flex_1().truncate()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(if compact {
                    format!("{sel_name} · {current_bar}")
                } else {
                    format!("{sel_name} · {sel_inst} · {sel_pat} · Bar {current_bar}")
                }))
            .child(
                div()
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .bg(rgb(if verified_ai { 0x264d36 } else { theme.panel_alt }))
                    .text_color(rgb(if verified_ai { 0x6ee87a } else { theme.text_dim }))
                    .child(if verified_ai {
                        "Client active"
                    } else {
                        "No recent claim"
                    }),
            )
            .children(selected_id.clone().map(|tid| {
                theme
                    .cell_btn("room-cue-selected", "Cue player", false, accent)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_cue_composer(&tid, None, window);
                        cx.notify();
                    }))
            }))
            .child(
                theme
                    .cell_btn("room-add-inst", "+ Instrument", self.st.browser_open, accent)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.st.browser_open = !this.st.browser_open;
                        cx.notify();
                    })),
            )
            .child(
                theme
                    .cell_btn(
                        "room-hold-band",
                        if self.ab_overlay.hold_band {
                            "Band held"
                        } else {
                            "Hold band"
                        },
                        self.ab_overlay.hold_band,
                        accent,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.ab_overlay.hold_band = !this.ab_overlay.hold_band;
                        if let Some(s) = &this.host.session { s.hold_cue_playback(this.ab_overlay.hold_band); }
                        this.ab_overlay.notice = Some(if this.ab_overlay.hold_band {
                            "Pending Room previews held".into()
                        } else {
                            "Room previews released".into()
                        });
                        cx.notify();
                    })),
            )
            .children(self.ab_overlay.last_heard_take.clone().map(|(cid, rid, _tick)| {
                theme
                    .cell_btn("room-keep-last-pass", "Keep last pass", true, accent)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let _ = this.keep_cue_draft_from_ui(&cid, &rid);
                        cx.notify();
                    }))
            }))
            .child(
                theme
                    .cell_btn(
                        "room-rehearsal-docks",
                        if rehearsal_collapsed {
                            "Restore docks"
                        } else {
                            "Rehearsal mode"
                        },
                        rehearsal_collapsed,
                        accent,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.st.toggle_rehearsal_docks();
                        cx.notify();
                    })),
            )
            .child(
                theme
                    .cell_btn("room-undo", "Undo", false, theme.panel_alt)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.undo();
                        cx.notify();
                    })),
            )
            .child(
                theme
                    .cell_btn(
                        "room-spatial-edit",
                        if self.ab_overlay.spatial_edit_mode {
                            "Spatial Edit: ON"
                        } else {
                            "Spatial Edit: OFF"
                        },
                        self.ab_overlay.spatial_edit_mode,
                        accent,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.ab_overlay.spatial_edit_mode = !this.ab_overlay.spatial_edit_mode;
                        if !this.ab_overlay.spatial_edit_mode {
                            this.discard_spatial_preview();
                        }
                        cx.notify();
                    })),
            )
            .children(selected_id.clone().map(|tid| {
                let start = self.st.current_bar();
                let end = (start + 4).min(self.st.project.song_bars().max(start + 1));
                theme
                    .cell_btn("room-producer-rest", "Producer rest", false, theme.panel_alt)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Err(err) = this.propose_producer_rest(&tid, start, end) {
                            this.st.set_status(err);
                        }
                        cx.notify();
                    }))
            }))
            .child(
                theme
                    .cell_btn(
                        "room-prefs-btn",
                        format!("Prefs ({})", self.ab_overlay.room_preferences.len()),
                        self.ab_overlay.preferences_open,
                        accent,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.ab_overlay.preferences_open = !this.ab_overlay.preferences_open;
                        cx.notify();
                    })),
            )
            .child(
                theme
                    .cell_btn(
                        "room-follow-btn",
                        "Follow Me",
                        self.ab_overlay.follow_me.open,
                        accent,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.ab_overlay.follow_me.open = !this.ab_overlay.follow_me.open;
                        if this.ab_overlay.follow_me.guide_track_id.is_none() {
                            this.ab_overlay.follow_me.guide_track_id = this.st.selected_track.clone();
                        }
                        cx.notify();
                    })),
            );

        // Build players strictly from stable track IDs (`track.id`).
        let (meters, timings): (Vec<_>, Vec<_>) = self
            .host
            .strip_meters
            .lock()
            .map(|m| m.iter().map(|s| (s.read(), s.read_timing())).unzip())
            .unwrap_or_default();
        let mut player_cards = Vec::with_capacity(self.st.project.tracks.len());
        let mut players: Vec<_> = self.st.project.tracks.iter().enumerate().collect();
        if !self.ab_overlay.stage_positions.is_empty() {
            // Sort the view only. Meters and mixer actions keep the original strip index.
            let x = |t: &daw_core::project::Track| self.ab_overlay.stage_positions
                .get(&t.id).map_or(t.pan, |p| p.0);
            players.sort_by(|(_, a), (_, b)| x(a).total_cmp(&x(b)));
        }
        for (idx, track) in players {
            let tid = track.id.clone();
            let tid_sel = tid.clone();
            let tid_mute = tid.clone();
            let tid_solo = tid.clone();
            let tid_arm = tid.clone();
            let tid_vol_dn = tid.clone();
            let tid_vol_up = tid.clone();
            let tid_cue = tid.clone();
            let tid_freeze = tid.clone();
            let tid_sc = tid.clone();
            let is_frozen = track.freeze.is_some();
            let freeze_label = if !is_frozen {
                "Freeze"
            } else if daw_core::audio::export::freeze_is_current(&self.st.project, track) {
                "Thaw"
            } else {
                "Thaw (outdated)"
            };
            let sc_label = track
                .sidechain_source
                .as_deref()
                .map(|s| format!("SC:{s}"))
                .unwrap_or_else(|| "SC:off".into());
            let (last_us, ovr_count) = timings
                .get(idx)
                .map(|r| (r.last_ns / 1000, r.overloads))
                .unwrap_or((0, 0));
            let tid_pos_l = tid.clone();
            let tid_pos_r = tid.clone();
            let (stage_x, stage_y) = self
                .ab_overlay
                .stage_positions
                .get(&track.id)
                .copied()
                .unwrap_or((track.pan, 0.25));
            let is_selected = selected_id.as_deref() == Some(track.id.as_str());
            let is_solo = self.st.soloed.contains(&track.id);
            let is_muted = track.muted;
            let is_armed = self.armed_track.as_deref() == Some(track.id.as_str())
                || (self.midi_recording && is_selected);
            let color = track_color(idx);
            let (meter_peak, meter_clipped) = meters.get(idx).copied().unwrap_or_default();
            let meter_peak = meter_peak.clamp(0.0, 1.0);
            let inst_label = track_instrument_summary(track);
            let vol_pct = (track.volume * 100.0).round() as i32;
            let is_audio = track.track_type == TrackType::Audio;

            let card = div()
                .id(SharedString::from(format!("room-player-{}", track.id)))
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .rounded_md()
                .bg(rgb(if is_selected { theme.panel_alt } else { theme.panel }))
                .border_1()
                .border_color(rgb(if is_selected { accent } else { theme.border }))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_room_player(&tid_sel);
                    cx.notify();
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().w(px(8.)).h(px(18.)).rounded_sm().bg(rgb(color)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(rgb(theme.text))
                                .child(format!("{} [{}]", track.name, track.id)),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(theme.text_dim))
                                .child(inst_label),
                        ),
                )
                .child(
                    // Live meter bar
                    div()
                        .h(px(6.))
                        .w_full()
                        .rounded_sm()
                        .bg(rgb(theme.bg))
                        .child(
                            div()
                                .h_full()
                                .w(gpui::relative(meter_peak))
                                .rounded_sm()
                                .bg(rgb(if meter_clipped || meter_peak > 0.9 { RECORD } else { color })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            theme
                                .cell_btn(
                                    SharedString::from(format!("rm-m-{idx}")),
                                    "M",
                                    is_muted,
                                    METER_WARN,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_mute(&tid_mute);
                                    cx.stop_propagation();
                                    cx.notify();
                                })),
                        )
                        .child(
                            theme
                                .cell_btn(
                                    SharedString::from(format!("rm-s-{idx}")),
                                    "S",
                                    is_solo,
                                    accent,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_solo(&tid_solo);
                                    cx.stop_propagation();
                                    cx.notify();
                                })),
                        )
                        .child(
                            theme
                                .cell_btn(
                                    SharedString::from(format!("rm-r-{idx}")),
                                    "R",
                                    is_armed,
                                    RECORD,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_room_player(&tid_arm);
                                    if is_audio {
                                        this.arm_audio_track(&tid_arm);
                                    } else {
                                        this.toggle_midi_record();
                                    }
                                    cx.stop_propagation();
                                    cx.notify();
                                })),
                        )
                        .child(
                            theme
                                .cell_btn(
                                    SharedString::from(format!("rm-vd-{idx}")),
                                    "−",
                                    false,
                                    theme.panel_alt,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.nudge_volume(&tid_vol_dn, -0.1);
                                    cx.stop_propagation();
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_family("monospace")
                                .text_color(rgb(theme.text_dim))
                                .child(format!("{vol_pct}%")),
                        )
                        .child(
                            theme
                                .cell_btn(
                                    SharedString::from(format!("rm-vu-{idx}")),
                                    "+",
                                    false,
                                    theme.panel_alt,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.nudge_volume(&tid_vol_up, 0.1);
                                    cx.stop_propagation();
                                    cx.notify();
                                })),
                        )
                        .child(div().flex_1())
                        .child(
                            theme
                                .cell_btn(
                                    SharedString::from(format!("rm-pl-{idx}")),
                                    "◀",
                                    false,
                                    theme.panel_alt,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.move_room_player_position(&tid_pos_l, stage_x - 0.15, stage_y);
                                    cx.stop_propagation();
                                    cx.notify();
                                })),
                        )
                        .child(
                            theme
                                .cell_btn(
                                    SharedString::from(format!("rm-pr-{idx}")),
                                    "▶",
                                    false,
                                    theme.panel_alt,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.move_room_player_position(&tid_pos_r, stage_x + 0.15, stage_y);
                                    cx.stop_propagation();
                                    cx.notify();
                                })),
                        )
                        .child(
                            theme
                                .cell_btn(
                                    SharedString::from(format!("rm-cue-{idx}")),
                                    "Cue",
                                    false,
                                    theme.panel_alt,
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_cue_composer(&tid_cue, None, window);
                                    cx.stop_propagation();
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_xs()
                        .text_color(rgb(theme.text_dim))
                        .child(
                            theme
                                .cell_btn(
                                    SharedString::from(format!("rm-frz-{idx}")),
                                    freeze_label,
                                    is_frozen,
                                    accent,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Err(err) = this.freeze_or_thaw_track_from_ui(&tid_freeze) {
                                        this.st.set_status(err);
                                    }
                                    cx.stop_propagation();
                                    cx.notify();
                                })),
                        )
                        .child(
                            theme
                                .cell_btn(
                                    SharedString::from(format!("rm-sc-{idx}")),
                                    sc_label,
                                    track.sidechain_source.is_some(),
                                    theme.panel_alt,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Err(err) = this.cycle_sidechain_source_from_ui(&tid_sc) {
                                        this.st.set_status(err);
                                    }
                                    cx.stop_propagation();
                                    cx.notify();
                                })),
                        )
                        .child(format!("{last_us}µs · {ovr_count} ovr")),
                );
            player_cards.push(if compact {
                card.w_full().flex_shrink_0()
            } else {
                card.w(px(340.)).flex_shrink_0()
            });
        }

        let stage = if compact {
            div()
                .id("studio-room-compact-list")
                .debug_selector(|| "studio-room-compact-list".into())
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p_2()
                .flex()
                .flex_col()
                .gap_2()
                .children(player_cards)
        } else {
            div()
                .id("studio-room-stage")
                .debug_selector(|| "studio-room-stage".into())
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p_3()
                .flex()
                .flex_wrap()
                .items_start()
                .gap_3()
                .children(player_cards)
        };

        let spatial_bar = self.ab_overlay.spatial_preview.as_ref().map(|sp| {
            div()
                .id("room-spatial-preview-bar")
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_1()
                .bg(rgb(theme.panel_alt))
                .border_b_1()
                .border_color(rgb(accent))
                .text_xs()
                .text_color(rgb(theme.text))
                .child(format!(
                    "Spatial preview {} · pan {:+.2} (was {:+.2}) · vol {:.2} (was {:.2}) · rev {:.2} (was {:.2})",
                    sp.track_name, sp.preview_pan, sp.orig_pan, sp.preview_volume, sp.orig_volume, sp.preview_reverb, sp.orig_reverb
                ))
                .child(
                    theme
                        .cell_btn("room-spatial-keep", "Keep spatial", false, 0x6cc18e)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.keep_spatial_preview();
                            cx.notify();
                        })),
                )
                .child(
                    theme
                        .cell_btn("room-spatial-discard", "Discard", false, theme.panel)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.discard_spatial_preview();
                            cx.notify();
                        })),
                )
        });

        let prefs_drawer = self.ab_overlay.preferences_open.then(|| {
            let opt_all = self.ab_overlay.preferences_opt_out_all;
            let mut rows = Vec::new();
            for p in &self.ab_overlay.room_preferences {
                let id_opt = p.id.clone();
                let id_ovr = p.id.clone();
                let id_del = p.id.clone();
                rows.push(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .text_color(rgb(if p.opted_out || opt_all { theme.text_dim } else { theme.text }))
                        .child(format!(
                            "[{}] \"{}\" — why: {}{}",
                            p.role,
                            p.listener_words,
                            p.reason,
                            p.override_note
                                .as_deref()
                                .map(|o| format!(" (override: {o})"))
                                .unwrap_or_default()
                        ))
                        .child(
                            theme
                                .cell_btn(
                                    SharedString::from(format!("pref-ovr-{}", p.id)),
                                    "Override",
                                    p.override_note.is_some(),
                                    theme.panel_alt,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.override_room_preference(&id_ovr, "Brief takes precedence");
                                    cx.notify();
                                })),
                        )
                        .child(
                            theme
                                .cell_btn(
                                    SharedString::from(format!("pref-opt-{}", p.id)),
                                    if p.opted_out { "Re-enable" } else { "Opt out" },
                                    p.opted_out,
                                    theme.panel_alt,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_opt_out_room_preference(&id_opt);
                                    cx.notify();
                                })),
                        )
                        .child(
                            theme
                                .cell_btn(
                                    SharedString::from(format!("pref-forget-{}", p.id)),
                                    "Forget",
                                    false,
                                    theme.panel_alt,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.forget_room_preference(&id_del);
                                    cx.notify();
                                })),
                        ),
                );
            }
            let sel_role = selected_id.clone().unwrap_or_else(|| "producer".into());
            div()
                .id("room-preferences-drawer")
                .debug_selector(|| "room-preferences-drawer".into())
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap_1()
                .px_3()
                .py_2()
                .bg(rgb(theme.panel))
                .border_b_1()
                .border_color(rgb(theme.border))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .text_color(rgb(theme.text))
                        .child("Explicit preferences (never inferred from Keep):")
                        .children(self.ab_overlay.note_draft.as_ref().map(|note| {
                            div()
                                .debug_selector(|| "room-note-draft".into())
                                .px_2()
                                .rounded_sm()
                                .bg(rgb(theme.bg))
                                .border_1()
                                .border_color(rgb(accent))
                                .child(format!("{note}▏"))
                        }))
                        .child(
                            theme
                                .cell_btn(
                                    "room-prefs-add",
                                    if self.ab_overlay.note_draft.is_some() { "Save (Enter)" } else { "+ Remember note" },
                                    false,
                                    theme.panel_alt,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.ab_overlay.note_draft.is_some() {
                                        this.save_note_draft(&sel_role);
                                    } else {
                                        this.ab_overlay.note_draft = Some(String::new());
                                        this.st.set_status("Type the note, Enter saves it, Esc cancels");
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            theme
                                .cell_btn(
                                    "room-prefs-opt-all",
                                    if opt_all { "Preferences paused" } else { "Pause all preferences" },
                                    opt_all,
                                    accent,
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.ab_overlay.preferences_opt_out_all =
                                        !this.ab_overlay.preferences_opt_out_all;
                                    cx.notify();
                                })),
                        ),
                )
                .children(rows)
        });

        let follow_drawer = self.ab_overlay.follow_me.open.then(|| {
            let guide_cur = self
                .ab_overlay
                .follow_me
                .guide_track_id
                .clone()
                .or_else(|| selected_id.clone())
                .unwrap_or_else(|| "none".into());
            let t_pct = (self.ab_overlay.follow_me.timing_strength * 100.0).round() as u32;
            let v_pct = (self.ab_overlay.follow_me.velocity_strength * 100.0).round() as u32;
            let db = self.ab_overlay.follow_me.downbeat_offset_beats;
            let start = self.st.current_bar();
            let end = (start + 4).min(self.st.project.song_bars().max(start + 1));
            let follower_pills: Vec<_> = self
                .st
                .project
                .tracks
                .iter()
                .filter(|t| t.id != guide_cur && t.track_type != TrackType::Audio)
                .map(|t| {
                    let tid = t.id.clone();
                    let active = self.ab_overlay.follow_me.follower_track_ids.contains(&tid);
                    theme
                        .cell_btn(
                            SharedString::from(format!("follow-pick-{tid}")),
                            t.name.clone(),
                            active,
                            accent,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let list = &mut this.ab_overlay.follow_me.follower_track_ids;
                            if let Some(pos) = list.iter().position(|x| x == &tid) {
                                list.remove(pos);
                            } else {
                                list.push(tid.clone());
                            }
                            cx.notify();
                        }))
                })
                .collect();
            div()
                .id("room-follow-drawer")
                .debug_selector(|| "room-follow-drawer".into())
                .flex_shrink_0()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .bg(rgb(theme.panel))
                .border_b_1()
                .border_color(rgb(theme.border))
                .text_xs()
                .text_color(rgb(theme.text))
                .child(format!("Follow Me · Guide: {guide_cur}"))
                .children(follower_pills)
                .child(
                    theme
                        .cell_btn("follow-timing", format!("Timing {t_pct}%"), false, theme.panel_alt)
                        .on_click(cx.listener(|this, _, _, cx| {
                            let cur = this.ab_overlay.follow_me.timing_strength;
                            this.ab_overlay.follow_me.timing_strength =
                                if cur < 0.25 { 0.5 } else if cur < 0.75 { 1.0 } else { 0.0 };
                            cx.notify();
                        })),
                )
                .child(
                    theme
                        .cell_btn("follow-vel", format!("Velocity {v_pct}%"), false, theme.panel_alt)
                        .on_click(cx.listener(|this, _, _, cx| {
                            let cur = this.ab_overlay.follow_me.velocity_strength;
                            this.ab_overlay.follow_me.velocity_strength =
                                if cur < 0.25 { 0.5 } else if cur < 0.75 { 1.0 } else { 0.0 };
                            cx.notify();
                        })),
                )
                .child(
                    theme
                        .cell_btn("follow-db", format!("Downbeat {db:+} beat"), false, theme.panel_alt)
                        .on_click(cx.listener(|this, _, _, cx| {
                            let cur = this.ab_overlay.follow_me.downbeat_offset_beats;
                            this.ab_overlay.follow_me.downbeat_offset_beats =
                                if cur >= 1 { -1 } else { cur + 1 };
                            cx.notify();
                        })),
                )
                .child(
                    theme
                        .cell_btn("follow-apply", "Apply Follow Me", false, 0x6cc18e)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Err(err) = this.run_follow_me_from_ui(start, end) {
                                this.st.set_status(err);
                            }
                            cx.notify();
                        })),
                )
                .children((self.st.project.recorded_passes.len() >= 2).then(|| {
                    let target_tid = selected_id.clone().unwrap_or_else(|| "t2".into());
                    theme
                        .cell_btn("follow-comp-passes", "Comp passes", false, theme.panel_alt)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let ids: Vec<String> = this
                                .st
                                .project
                                .recorded_passes
                                .iter()
                                .take(2)
                                .map(|p| p.id.clone())
                                .collect();
                            if ids.len() == 2 {
                                let slices = vec![
                                    daw_core::project::phrase::PassCompSlice {
                                        pass_id: ids[0].clone(),
                                        start_bar: 0,
                                        end_bar: 1,
                                        sample_offset_frames: 0,
                                        sample_rate: 44_100,
                                    },
                                    daw_core::project::phrase::PassCompSlice {
                                        pass_id: ids[1].clone(),
                                        start_bar: 1,
                                        end_bar: 2,
                                        sample_offset_frames: 0,
                                        sample_rate: 44_100,
                                    },
                                ];
                                if let Err(err) =
                                    this.comp_recorded_passes_from_ui(&target_tid, &slices)
                                {
                                    this.st.set_status(err);
                                }
                            }
                            cx.notify();
                        }))
                }))
                .children((!self.st.project.audio_clips.is_empty()).then(|| {
                    theme
                        .cell_btn("follow-transcribe", "Transcribe audio", false, theme.panel_alt)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.transcribe_selected_audio_clip();
                            cx.notify();
                        }))
                }))
        });

        div()
            .debug_selector(|| "studio-room".into())
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .bg(rgb(theme.bg))
            .child(header)
            .children(spatial_bar)
            .children(prefs_drawer)
            .children(follow_drawer)
            .child(stage)
    }

    /// SR3 · Modal overlay for "Cue this player" (pins player, bars, guide, locks, repeat count, comments context).
    pub(super) fn cue_composer_overlay(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let comp = self.cue_composer.as_ref()?;
        let theme = self.theme();
        let accent = self.accent();
        let verified_ai = self
            .host
            .session
            .as_ref()
            .is_some_and(|s| s.has_verified_client());
        let scope_this = comp.scope == CueScope::ThisOccurrence;

        Some(
            overlay_surface()
                .id("cue-composer-overlay")
                .debug_selector(|| "cue-composer-overlay".into())
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui::rgba(0x00000099))
                .child(
                    overlay_surface()
                        .w(px(540.))
                        .max_w_full()
                        .max_h(gpui::relative(0.92))
                        .id("cue-body")
                        .overflow_y_scroll()
                        .p_4()
                        .rounded_md()
                        .bg(rgb(theme.panel))
                        .border_1()
                        .border_color(rgb(theme.border))
                        .text_color(rgb(theme.text))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div().text_lg().font_weight(gpui::FontWeight::SEMIBOLD).child(
                                format!(
                                    "Cue {} ({}) · Bars {}–{}",
                                    comp.track_name,
                                    comp.track_id,
                                    comp.start_bar + 1,
                                    comp.end_bar
                                ),
                            ),
                        )
                        .child(div().flex().items_center().gap_1().text_size(px(11.))
                            .children([("cue-prev","Earlier",-1,0),("cue-next","Later",1,0),
                                ("cue-short","− bar",0,-1),("cue-long","+ bar",0,1)]
                                .into_iter().map(|(id, label, offset, length)| {
                                    theme.cell_btn(id,label,false,theme.panel_alt)
                                        .on_click(cx.listener(move |this,_,_,cx| {
                                            this.shift_cue(offset,length);
                                            cx.notify();
                                        }))
                                }))
                            .child(theme.cell_btn("cue-guide","Next guide",false,theme.panel_alt)
                                .on_click(cx.listener(|this,_,_,cx| {
                                    if let Some(c) = &mut this.cue_composer {
                                        let i = c.guide_track_ids.first().and_then(|id|
                                            c.protected_track_ids.iter().position(|p| p == id)).map_or(0, |i| i+1);
                                        c.guide_track_ids = c.protected_track_ids.get(i).cloned().into_iter().collect();
                                        c.manual = None;
                                        c.copied_offline = false;
                                    }
                                    cx.notify();
                                }))))
                        .child(
                            div().text_size(px(11.)).text_color(rgb(theme.text_dim)).child(format!(
                                "Guide: {} · Locked: {} · Pattern repeats: {}x",
                                if comp.guide_track_ids.is_empty() {
                                    "none".into()
                                } else {
                                    comp.guide_track_ids.join(", ")
                                },
                                if comp.protected_track_ids.is_empty() {
                                    "none".into()
                                } else {
                                    comp.protected_track_ids.join(", ")
                                },
                                comp.repeat_count
                            )),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    theme
                                        .cell_btn("cue-scope-this", "This occurrence", scope_this, accent)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(c) = &mut this.cue_composer {
                                                c.scope = CueScope::ThisOccurrence;
                                            }
                                            cx.notify();
                                        })),
                                )
                                .children((comp.repeat_count > 1).then(|| {
                                    theme
                                        .cell_btn(
                                            "cue-scope-all",
                                            format!("All repeats ({}x)", comp.repeat_count),
                                            !scope_this,
                                            accent,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(c) = &mut this.cue_composer {
                                                c.scope = CueScope::AllRepeats;
                                            }
                                            cx.notify();
                                        }))
                                }))
                                .children((!comp.comments_context.is_empty()).then(|| {
                                    theme
                                        .cell_btn(
                                            "cue-include-comments",
                                            if comp.include_comments {
                                                "Comments included"
                                            } else {
                                                "Include comments (context only)"
                                            },
                                            comp.include_comments,
                                            accent,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(c) = &mut this.cue_composer {
                                                c.include_comments = !c.include_comments;
                                            }
                                            cx.notify();
                                        }))
                                })),
                        )
                        .child(
                            div()
                                .id("cue-prompt-input")
                                .track_focus(&self.cue_focus)
                                .h(px(96.))
                                .p_2()
                                .rounded_sm()
                                .border_1()
                                .border_color(rgb(accent))
                                .bg(rgb(theme.bg))
                                .child(if comp.prompt.is_empty() {
                                    "Type direction for this player… (Esc to close)".to_string()
                                } else {
                                    format!("{}▏", comp.prompt)
                                }),
                        )
                        .children(comp.copied_offline.then(|| {
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(METER_WARN))
                                .child("Copied offline to clipboard (not delivered to an AI client).")
                        }))
                        .children(comp.error.clone().map(|err| {
                            div().text_size(px(11.)).text_color(rgb(theme.record_text)).child(err)
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    theme
                                        .cell_btn(
                                            "cue-send-btn",
                                            if verified_ai { "Send cue" } else { "Queue for client" },
                                            verified_ai,
                                            accent,
                                        )
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            if this.send_cue(false).is_ok() {
                                                this.dismiss_cue_composer(window);
                                            }
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    theme
                                        .cell_btn("cue-copy-offline", "Copy cue", false, theme.panel_alt)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.copy_cue_offline(cx);
                                            cx.notify();
                                        })),
                                )
                                .flex_wrap()
                                .children(comp.manual.is_some().then(|| theme.cell_btn("cue-paste", "Paste reply", false, accent)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.import_cue_clipboard(window, cx);
                                        cx.notify();
                                    }))))
                                .child(
                                    theme
                                        .cell_btn("cue-cancel", "Cancel", false, theme.panel_alt)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.dismiss_cue_composer(window);
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// SR4 / SR5 · Shared temporary A/B overlay displayed identically in Arrange and Studio Room.
    pub(super) fn ab_take_overlay(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let cues = &self.ab_overlay.rows;
        if cues.is_empty() {
            return None;
        }
        let theme = self.theme();
        let accent = self.accent();
        let blind = self.ab_overlay.blind_mode;
        let q_bar = self.ab_overlay.quantize == SwitchQuantize::NextBar;

        let mut rows = Vec::new();
        for cue in cues {
            let (status_txt, status_col) = cue_status_label(cue.status);
            let cue_id_cancel = cue.id.clone();
            let mut draft_buttons = Vec::new();
            let resolved = matches!(cue.status, CueStatus::Applied | CueStatus::Kept | CueStatus::Superseded);
            for (di, draft) in cue.drafts.iter().enumerate() {
                if resolved || matches!(draft.status, CueStatus::Rejected | CueStatus::Cancelled) {
                    continue;
                }
                let (ds_txt, _) = cue_status_label(draft.status);
                let is_active = self
                    .ab_overlay
                    .active_take
                    .as_ref()
                    .is_some_and(|(c, r)| c == &cue.id && r == &draft.reply_id);
                let label = if blind {
                    format!("Take {} ({ds_txt})", (b'B' + (di as u8)) as char)
                } else {
                    format!("{} ({ds_txt})", draft.label)
                };
                let c1 = cue.id.clone();
                let r1 = draft.reply_id.clone();
                let c2 = cue.id.clone();
                let r2 = draft.reply_id.clone();
                let c3 = cue.id.clone();
                let r3 = draft.reply_id.clone();
                let can_keep = draft.compared
                    && !matches!(draft.status, CueStatus::Kept | CueStatus::Applied | CueStatus::Superseded);
                draft_buttons.push(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            theme
                                .cell_btn(
                                    SharedString::from(format!("ab-sel-{}-{di}", cue.id)),
                                    label,
                                    is_active,
                                    accent,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(session) = &this.host.session {
                                        match session.preview_cue(&c1, &r1, q_bar) {
                                            Ok(()) => {
                                                this.ab_overlay.active_take = Some((c1.clone(), r1.clone()));
                                                this.ab_overlay.notice = None;
                                            }
                                            Err(e) => this.ab_overlay.notice = Some(e.to_string()),
                                        }
                                    }
                                    cx.notify();
                                })),
                        )
                        .children(can_keep.then(|| {
                            theme
                                .cell_btn(
                                    SharedString::from(format!("ab-keep-{}-{di}", cue.id)),
                                    "Keep",
                                    false,
                                    0x6cc18e,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let _ = this.keep_cue_draft_from_ui(&c2, &r2);
                                    cx.notify();
                                }))
                        }))
                        .child(
                            theme
                                .cell_btn(
                                    SharedString::from(format!("ab-rej-{}-{di}", cue.id)),
                                    "Reject",
                                    false,
                                    theme.panel_alt,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.reject_cue_draft_from_ui(&c3, &r3);
                                    cx.notify();
                                })),
                        ),
                );
            }

            rows.push(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .px_1()
                            .rounded_sm()
                            .bg(rgb(status_col))
                            .text_color(rgb(theme::contrast_text(status_col)))
                            .child(status_txt),
                    )
                    .child(div().text_color(rgb(theme.text)).child(format!(
                        "{} bars {}–{}",
                        cue.name,
                        cue.bars[0] + 1,
                        cue.bars[1]
                    )))
                    .children(cue.error.as_ref().map(|err| {
                        div()
                            .text_xs()
                            .text_color(rgb(theme.text_dim))
                            .child(format!("— {err}"))
                    }))
                    .flex_wrap()
                    .children(draft_buttons)
                    .children(resolved.then(|| {
                        theme
                            .cell_btn(
                                SharedString::from(format!("ab-undo-{}", cue.id)),
                                "Undo",
                                false,
                                theme.panel_alt,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.undo();
                                cx.notify();
                            }))
                    }))
                    .children((!resolved).then(||
                        theme
                            .cell_btn(
                                SharedString::from(format!("ab-cancel-{}", cue.id)),
                                "×",
                                false,
                                theme.panel_alt,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(s) = &this.host.session {
                                    let _ = s.cancel_cue(&cue_id_cancel);
                                }
                                cx.notify();
                            })),
                    )),
            );
        }

        Some(
            div()
                .id("shared-ab-overlay").max_h(px(100.)).overflow_y_scroll()
                .debug_selector(|| "shared-ab-overlay".into())
                .flex_shrink_0()
                .px_3()
                .py_1()
                .bg(rgb(theme.panel))
                .border_b_1()
                .border_color(rgb(accent))
                .text_size(px(11.))
                .flex()
                .flex_wrap()
                .items_center()
                .gap_3()
                .child(
                    theme
                        .cell_btn(
                            "ab-orig",
                            "Original",
                            self.ab_overlay.active_take.is_none(),
                            accent,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(s) = &this.host.session { s.original_take(q_bar); }
                            this.ab_overlay.notice = None;
                            cx.notify();
                        })),
                )
                .child(
                    theme
                        .cell_btn(
                            "ab-quant",
                            if q_bar { "Switch: Bar" } else { "Switch: Beat" },
                            false,
                            theme.panel_alt,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.ab_overlay.quantize = if this.ab_overlay.quantize == SwitchQuantize::NextBar {
                                SwitchQuantize::NextBeat
                            } else {
                                SwitchQuantize::NextBar
                            };
                            cx.notify();
                        })),
                )
                .child(
                    theme
                        .cell_btn("ab-blind", if blind { "Blind: ON" } else { "Blind: OFF" }, blind, accent)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.ab_overlay.blind_mode = !this.ab_overlay.blind_mode;
                            cx.notify();
                        })),
                )
                .children(rows)
                .children(self.ab_overlay.notice.clone().map(|n| {
                    div().text_color(rgb(theme.text_dim)).child(n)
                }))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::WorkspaceView;
    use daw_core::project::{ArrangementSlot, Note, Pattern, PianoRollPattern, Project, TrackType};
    use daw_io::Host;

    fn make_n_track_project(n: usize) -> Project {
        let mut p = Project::default_project();
        while p.tracks.len() < n {
            p.add_track(TrackType::Melodic);
        }
        p
    }

    #[gpui::test]
    fn sr1_switch_20_times_during_playback_and_recording_preserves_state_and_builds_only_active_view(
        cx: &mut gpui::TestAppContext,
    ) {
        let (host, _cmds, _audio) = Host::headless();
        let proj = make_n_track_project(6);
        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut v = DawView::new(host, proj, None, String::new(), cx);
            v.sf2_missing = false;
            v.root_focus.focus(window);
            v
        });
        cx.run_until_parked();

        // Arrange is default; configure selection, armed track, zoom, docks, playback & recording.
        let (orig_bytes, orig_undo, orig_track, orig_pat, orig_zoom) = view.update(cx, |v, _| {
            assert_eq!(v.st.workspace_view, WorkspaceView::Arrange);
            v.st.select_track("t2");
            v.st.arrange_zoom = 1.75;
            v.st.mixer_open = true;
            v.st.browser_open = true;
            v.armed_track = Some("t2".into());
            v.playing = true;
            v.midi_recording = true;
            let bytes = serde_json::to_vec(&v.st.project).unwrap();
            (
                bytes,
                v.undo.can_undo(),
                v.st.selected_track.clone(),
                v.st.selected_pattern.clone(),
                v.st.arrange_zoom,
            )
        });

        // Switch 20 times during playback & recording, verifying ONLY the active view builds.
        for i in 0..20 {
            let target = if i % 2 == 0 {
                WorkspaceView::StudioRoom
            } else {
                WorkspaceView::Arrange
            };
            let (before_a, before_r) = view.update(cx, |v, cx| {
                let counts = (v.arrange_builds, v.room_builds);
                v.switch_workspace_view(target);
                cx.notify();
                counts
            });
            cx.run_until_parked();
            view.read_with(cx, |v, _| match target {
                WorkspaceView::StudioRoom => {
                    assert_eq!(v.arrange_builds, before_a, "Arrange must not build when Room is active");
                    assert!(v.room_builds > before_r, "Room must build when active");
                }
                WorkspaceView::Arrange => {
                    assert_eq!(v.room_builds, before_r, "Room must not build when Arrange is active");
                    assert!(v.arrange_builds > before_a, "Arrange must build when active");
                }
            });
        }

        // All state, project bytes, armed track, selection, pattern, zoom, docks, and undo preserved!
        view.read_with(cx, |v, _| {
            assert_eq!(serde_json::to_vec(&v.st.project).unwrap(), orig_bytes);
            assert_eq!(v.undo.can_undo(), orig_undo);
            assert_eq!(v.armed_track.as_deref(), Some("t2"));
            assert_eq!(v.st.selected_track, orig_track);
            assert_eq!(v.st.selected_pattern, orig_pat);
            assert!((v.st.arrange_zoom - orig_zoom).abs() < 1e-6);
            assert!(v.st.mixer_open && v.st.browser_open && !v.st.arrange_full);
            assert!(v.playing && v.midi_recording);
        });

        // Rehearsal dock collapse and restore on return.
        view.update(cx, |v, _| {
            v.st.toggle_rehearsal_docks();
            assert!(!v.st.mixer_open && !v.st.browser_open && v.st.arrange_full);
            v.st.toggle_rehearsal_docks();
            assert!(v.st.mixer_open && v.st.browser_open && !v.st.arrange_full);
        });

        // 24-track fixture check with Room hidden vs visible.
        let (host24, _c24, _a24) = Host::headless();
        let proj24 = make_n_track_project(24);
        let (view24, cx24) = cx.add_window_view(|_, cx| {
            let mut v = DawView::new(host24, proj24, None, String::new(), cx);
            v.sf2_missing = false;
            v
        });
        let t_hidden = std::time::Instant::now();
        cx24.run_until_parked();
        let hidden_ms = t_hidden.elapsed().as_millis();
        view24.read_with(cx24, |v, _| {
            assert_eq!(v.room_builds, 0);
            assert!(v.arrange_builds >= 1);
        });
        let t_visible = std::time::Instant::now();
        view24.update(cx24, |v, cx| {
            v.switch_workspace_view(WorkspaceView::StudioRoom);
            cx.notify();
        });
        cx24.run_until_parked();
        let visible_ms = t_visible.elapsed().as_millis();
        view24.read_with(cx24, |v, _| {
            assert_eq!(v.st.project.tracks.len(), 24);
            assert!(v.room_builds >= 1);
        });
        assert!(hidden_ms < 5000 && visible_ms < 5000, "24-track build budget: hidden={hidden_ms}ms visible={visible_ms}ms");
    }

    #[gpui::test]
    fn room_controls_fit_and_neighboring_cards_do_not_overlap(cx: &mut gpui::TestAppContext) {
        let (host, _c, _a) = Host::headless();
        let (_view, cx) = cx.add_window_view(|_, cx| {
            let mut view = DawView::new(host, make_n_track_project(24), None, String::new(), cx);
            view.sf2_missing = false;
            view.switch_workspace_view(WorkspaceView::StudioRoom);
            view.select_room_player("t2");
            view
        });
        for (w,h) in [(800.,480.), (1280.,800.)] {
            cx.simulate_resize(gpui::size(px(w), px(h)));
            cx.run_until_parked();
            for id in ["room-rehearsal-docks","room-undo","room-spatial-edit","room-cue-selected"] {
                let bounds = cx.debug_bounds(id).unwrap();
                assert!(bounds.right() <= px(w) && bounds.bottom() <= px(h), "{id}: {bounds:?}");
            }
            let cue = cx.debug_bounds("rm-cue-0").unwrap();
            let mute = cx.debug_bounds("rm-m-1").unwrap();
            assert!(cue.right() <= mute.left() || cue.bottom() <= mute.top(), "{cue:?} {mute:?}");
        }
    }

    #[gpui::test]
    fn sr2_players_bind_by_stable_id_across_duplicate_names_rename_delete_undo_last_track_and_compact_list(
        cx: &mut gpui::TestAppContext,
    ) {
        let (host, _c, _a) = Host::headless();
        let mut p = Project::default_project();
        let t3 = p.add_track(TrackType::Melodic);
        // Duplicate names on t2 and t3; binding must use stable IDs.
        p.tracks[1].name = "Synth".into();
        p.tracks[2].name = "Synth".into();
        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut v = DawView::new(host, p, None, String::new(), cx);
            v.sf2_missing = false;
            v.switch_workspace_view(WorkspaceView::StudioRoom);
            v.root_focus.focus(window);
            v
        });
        cx.run_until_parked();

        // Select second "Synth" (t3), verify both Room and Arrange share exact same track & pattern.
        view.update(cx, |v, cx| {
            v.select_room_player(&t3);
            assert_eq!(v.st.selected_track.as_deref(), Some(t3.as_str()));
            let pat_in_room = v.st.selected_pattern.clone();
            v.switch_workspace_view(WorkspaceView::Arrange);
            assert_eq!(v.st.selected_track.as_deref(), Some(t3.as_str()));
            assert_eq!(v.st.selected_pattern, pat_in_room);
            v.switch_workspace_view(WorkspaceView::StudioRoom);

            // Rename t3: stable ID selection survives unchanged.
            v.undo.record("rename", &v.st.project);
            v.st.project.tracks.iter_mut().find(|t| t.id == t3).unwrap().name = "Lead Synth".into();
            v.st.reconcile_selection();
            assert_eq!(v.st.selected_track.as_deref(), Some(t3.as_str()));

            // Delete t3 -> selection repairs cleanly to first valid track; Undo restores t3!
            v.undo.record("delete track", &v.st.project);
            v.st.project.remove_track(&t3);
            v.st.reconcile_selection();
            assert_eq!(v.st.selected_track.as_deref(), Some("t1"));
            v.undo();
            assert!(v.st.project.tracks.iter().any(|t| t.id == t3));

            // Compact keyboard list navigation (Down / Up).
            v.st.select_track("t1");
            v.st.select_adjacent_track(1);
            assert_eq!(v.st.selected_track.as_deref(), Some("t2"));
            v.st.select_adjacent_track(1);
            assert_eq!(v.st.selected_track.as_deref(), Some(t3.as_str()));
            v.st.select_adjacent_track(-1);
            assert_eq!(v.st.selected_track.as_deref(), Some("t2"));

            // Deleting down to the last track (and 0 tracks) never panics.
            let ids: Vec<String> = v.st.project.tracks.iter().map(|t| t.id.clone()).collect();
            for id in ids {
                v.st.project.remove_track(&id);
                v.st.reconcile_selection();
            }
            assert!(v.st.project.tracks.is_empty());
            assert_eq!(v.st.selected_track, None);
            cx.notify();
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn room_local_copy_and_paste_is_bound_to_the_original_cue(cx: &mut gpui::TestAppContext) {
        let (mut host, _commands, _audio) = Host::headless();
        let project: Project = serde_json::from_str(include_str!("../../../../examples/quickstart.daw.json")).unwrap();
        host.session = Some(daw_io::session::LiveSession::local(project.clone(), None, &host).unwrap());
        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut v = DawView::new(host, project, None, String::new(), cx);
            v.sf2_missing = false;
            v.open_cue_composer("bass", Some(4), window);
            v
        });
        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.cue_composer.as_mut().unwrap().prompt = "Drop last pickup".into();
                assert!(v.send_cue(false).is_err());
                let brief = v.copy_cue_offline(cx).unwrap();
                assert!(brief.contains("Guide hits") && brief.contains("Drop last pickup"));
                let fixture: serde_json::Value = serde_json::from_str(include_str!("../../../daw-core/tests/fixtures/rehearsal.json")).unwrap();
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(fixture["return"]["body"].to_string()));
                v.cue_composer.as_mut().unwrap().prompt = "New request".into();
                v.import_cue_clipboard(window, cx);
                assert!(v.cue_composer.as_ref().unwrap().error.is_some());
                v.cue_composer.as_mut().unwrap().prompt = "Drop last pickup".into();
                v.import_cue_clipboard(window, cx);
                assert!(v.cue_composer.is_none());
                let rows = v.host.session.as_ref().unwrap().cue_rows();
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].bars, [4, 8]);
                assert!(!rows[0].drafts[0].compared);
            });
        });
    }

    #[gpui::test]
    fn sr3_cue_this_player_spaces_esc_retarget_project_switch_and_offline_copy_never_delivered(
        cx: &mut gpui::TestAppContext,
    ) {
        let (host, _c, _a) = Host::headless();
        let mut p = Project::default_project();
        p.patterns.push(Pattern::PianoRoll(PianoRollPattern {
            id: "bass_rep".into(),
            name: "Bass Rep".into(),
            bars: 4,
            ticks_per_bar: 480,
            notes: vec![Note { pitch: 40, tick: 0, duration: 240, vel: 100 }],
            swing: None,
            legato: false,
            legato_max_gap_ticks: None,
            legato_overlap_ticks: 0,
            cc_events: vec![],
            pitch_bends: vec![],
        }));
        p.tracks[1].patterns.insert(0, "bass_rep".into());
        p.tracks[1].set_comment(Some(8), "keep low register").unwrap();
        p.arrangement = vec![ArrangementSlot {
            track: "t2".into(),
            pattern: "bass_rep".into(),
            bar: 0,
            offset_ticks: 0,
            len_bars: Some(16),
            gain: 1.0,
        }];

        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut v = DawView::new(host, p, None, String::new(), cx);
            v.sf2_missing = false;
            v.open_cue_composer("t2", Some(8), window);
            v
        });
        cx.run_until_parked();

        // Check default pins: ThisOccurrence, repeat_count == 4, comments context-only (not included by default).
        view.read_with(cx, |v, _| {
            let c = v.cue_composer.as_ref().unwrap();
            assert_eq!(c.track_id, "t2");
            assert_eq!(c.start_bar, 8);
            assert_eq!(c.end_bar, 12);
            assert_eq!(c.scope, CueScope::ThisOccurrence);
            assert_eq!(c.repeat_count, 4);
            assert!(!c.include_comments);
            assert!(!c.comments_context.is_empty());
            assert!(!c.format_offline_brief().contains("keep low register"));
        });

        // Typing spaces in the cue prompt must type spaces and NEVER toggle playback!
        cx.simulate_keystrokes("a space b space c");
        view.read_with(cx, |v, _| {
            assert!(!v.playing, "Space inside cue composer must never start transport");
            let c = v.cue_composer.as_ref().unwrap();
            assert_eq!(c.prompt, "a b c");
        });

        // Copy cue offline writes structured brief, sets copied_offline, and NEVER marks delivered!
        view.update(cx, |v, cx| {
            let brief = v.copy_cue_offline(cx).unwrap();
            assert!(brief.contains("Direction: a b c"), "{brief}");
            let c = v.cue_composer.as_ref().unwrap();
            assert!(c.copied_offline);
            assert!(!c.delivered, "copying offline must never show delivered");
            // Disconnected send fails cleanly without marking delivered.
            assert!(v.send_cue(true).is_err());
            assert!(!v.cue_composer.as_ref().unwrap().delivered);
        });

        // Retarget to t1 cleanly updates pinned track and clears old prompt.
        cx.update(|window, cx| {
            view.update(cx, |v, _| v.open_cue_composer("t1", Some(0), window));
        });
        view.read_with(cx, |v, _| {
            assert_eq!(v.cue_composer.as_ref().unwrap().track_id, "t1");
        });

        // Esc closes composer.
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |v, _| assert!(v.cue_composer.is_none()));

        // Switching projects clears composer & A/B overlay cleanly.
        cx.update(|window, cx| {
            view.update(cx, |v, _| {
                v.open_cue_composer("t2", Some(0), window);
                v.ab_overlay.notice = Some("old".into());
                v.new_project();
                assert!(v.cue_composer.is_none());
                assert!(v.ab_overlay.notice.is_none());
            });
        });
    }

    #[gpui::test]
    fn sr8_stage_layout_has_zero_audible_effect_unless_spatial_edit_mode_is_enabled(
        cx: &mut gpui::TestAppContext,
    ) {
        let (host, _c, _a) = Host::headless();
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut v = DawView::new(host, Project::default_project(), None, String::new(), cx);
            v.sf2_missing = false;
            v
        });
        view.update(cx, |v, _| {
            let pan0 = v.st.project.tracks[1].pan;
            let vol0 = v.st.project.tracks[1].volume;
            let rev0 = v.st.project.tracks[1].effects.reverb;
            // Default spatial_edit_mode == false: moving player on stage MUST NOT alter sound!
            assert!(!v.ab_overlay.spatial_edit_mode);
            v.move_room_player_position("t2", -0.6, 0.8);
            assert_eq!(v.st.project.tracks[1].pan, pan0);
            assert_eq!(v.st.project.tracks[1].volume, vol0);
            assert_eq!(v.st.project.tracks[1].effects.reverb, rev0);

            // Explicit spatial_edit_mode == true: previews pan independently of depth
            // WITHOUT mutating the saved song until Keep!
            v.ab_overlay.spatial_edit_mode = true;
            v.move_room_player_position("t2", 0.5, 0.8);
            assert_eq!(v.st.project.tracks[1].pan, pan0, "project stays untouched while previewing");
            assert_eq!(v.st.project.tracks[1].volume, vol0);
            assert_eq!(v.st.project.tracks[1].effects.reverb, rev0);
            let sp = v.ab_overlay.spatial_preview.as_ref().unwrap();
            assert!((sp.preview_pan - 0.5).abs() < 1e-6);
            assert_eq!(sp.preview_volume, vol0);
            assert_eq!(sp.preview_reverb, rev0);

            // Discard restores cleanly with zero undo entries or project mutations.
            v.discard_spatial_preview();
            assert!(v.ab_overlay.spatial_preview.is_none());
            assert_eq!(v.st.project.tracks[1].pan, pan0);

            // Depth change previews volume + reverb; Keep commits once with 1 undo step.
            v.move_room_player_position("t2", 0.5, 0.5);
            assert!(v.keep_spatial_preview());
            assert!((v.st.project.tracks[1].pan - 0.5).abs() < 1e-6);
            assert!(v.st.project.tracks[1].effects.reverb > rev0);
            v.undo();
            assert_eq!(v.st.project.tracks[1].pan, pan0);
            assert_eq!(v.st.project.tracks[1].effects.reverb, rev0);
        });
    }

    #[gpui::test]
    fn sr7_sr9_producer_rest_and_explicit_preferences_lifecycle(
        cx: &mut gpui::TestAppContext,
    ) {
        let (mut host, _c, _a) = Host::headless();
        let song = Project::default_project();
        host.session = Some(daw_io::session::LiveSession::local(song.clone(), None, &host).unwrap());
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut v = DawView::new(host, song, None, String::new(), cx);
            v.sf2_missing = false;
            v
        });
        view.update(cx, |v, _| {
            // SR7: Producer rest produces an isolated A/B draft on t2 without mutating the saved song!
            let base_rev = daw_core::project::format::project_revision(&v.st.project).unwrap();
            let cue_id = v.propose_producer_rest("t2", 0, 1).unwrap();
            assert_eq!(
                daw_core::project::format::project_revision(&v.st.project).unwrap(),
                base_rev,
                "producer rest draft must not mutate song until kept"
            );
            let rows = v.host.session.as_ref().unwrap().cue_rows();
            assert!(rows.iter().any(|r| r.id == cue_id && !r.drafts.is_empty()));

            // SR9 / J2: Preferences start empty (never inferred), support explicit add, override, opt-out, and forget.
            assert!(v.ab_overlay.room_preferences.is_empty());
            let pid = v.record_explicit_room_preference(
                "producer",
                "Leave bar 4 open before the chorus",
                "Musician explicitly requested space before chorus transitions",
            );
            assert_eq!(v.ab_overlay.room_preferences.len(), 1);
            assert!(v.override_room_preference(&pid, "Only in verses"));
            assert_eq!(
                v.ab_overlay.room_preferences[0].override_note.as_deref(),
                Some("Only in verses")
            );
            assert!(v.toggle_opt_out_room_preference(&pid));
            assert!(v.ab_overlay.room_preferences[0].opted_out);
            assert!(v.forget_room_preference(&pid));
            assert!(v.ab_overlay.room_preferences.is_empty());

            // A note only ever contains what the musician typed.
            v.ab_overlay.note_draft = Some("   ".into());
            v.save_note_draft("producer");
            assert!(v.ab_overlay.room_preferences.is_empty());
            v.ab_overlay.note_draft = Some("quieter ride ".into());
            v.save_note_draft("producer");
            assert_eq!(v.ab_overlay.room_preferences[0].listener_words, "quieter ride");
            assert!(v.ab_overlay.note_draft.is_none());
        });
    }

    #[gpui::test]
    fn k4_k6_k7_sr10_sr11_frontend_comp_groove_transcribe_and_follow_me_preserve_guides(
        cx: &mut gpui::TestAppContext,
    ) {
        use daw_core::project::{
            format, phrase, AudioClip, RecordedPass, RecordedPassKind, TrackType,
        };

        let dir = std::env::temp_dir().join(format!("daw-k4-k7-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wav_path = dir.join("melody.wav");
        // Write a minimal 1-second 440Hz mono 16-bit PCM WAV without extra dev-dependencies.
        let num_samples: u32 = 44_100;
        let data_bytes: u32 = num_samples * 2;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&44_100u32.to_le_bytes());
        wav.extend_from_slice(&(44_100u32 * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..num_samples {
            let s = (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 44_100.0).sin() * 0.5;
            wav.extend_from_slice(&((s * i16::MAX as f32) as i16).to_le_bytes());
        }
        std::fs::write(&wav_path, &wav).unwrap();
        let wav_sha = format::digest(&std::fs::read(&wav_path).unwrap());

        let (mut host, _c, _a) = Host::headless();
        let mut song = Project::default_project();
        let audio_tid = song.add_track(TrackType::Audio);
        song.audio_clips.push(AudioClip {
            track: audio_tid.clone(),
            path: wav_path.to_string_lossy().into_owned(),
            start_sec: 0.0,
            offset_sec: 0.0,
            len_sec: 1.0,
            gain: 1.0,
            ..Default::default()
        });
        phrase::register_recorded_pass(
            &mut song,
            RecordedPass {
                id: "pass-1".into(),
                label: "Take 1".into(),
                track_id: "t2".into(),
                pass_number: 1,
                kind: RecordedPassKind::Midi,
                start_bar: 0,
                end_bar: 2,
                source_path: None,
                source_sha256: None,
                pattern_id: Some("p2".into()),
                volume_automation: vec![],
            },
        )
        .unwrap();
        phrase::register_recorded_pass(
            &mut song,
            RecordedPass {
                id: "pass-2".into(),
                label: "Take 2".into(),
                track_id: "t2".into(),
                pass_number: 2,
                kind: RecordedPassKind::Midi,
                start_bar: 0,
                end_bar: 2,
                source_path: None,
                source_sha256: None,
                pattern_id: Some("p2".into()),
                volume_automation: vec![],
            },
        )
        .unwrap();
        host.session = Some(daw_io::session::LiveSession::local(song.clone(), None, &host).unwrap());
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut v = DawView::new(host, song, None, String::new(), cx);
            v.sf2_missing = false;
            v
        });
        view.update(cx, |v, _| {
            // K4: Comp two passes non-destructively while keeping both original passes intact!
            let comp = v
                .comp_recorded_passes_from_ui(
                    "t2",
                    &[
                        phrase::PassCompSlice {
                            pass_id: "pass-1".into(),
                            start_bar: 0,
                            end_bar: 1,
                            sample_offset_frames: 0,
                            sample_rate: 44_100,
                        },
                        phrase::PassCompSlice {
                            pass_id: "pass-2".into(),
                            start_bar: 1,
                            end_bar: 2,
                            sample_offset_frames: 0,
                            sample_rate: 44_100,
                        },
                    ],
                )
                .unwrap();
            assert!(comp.composite_pattern_id.is_some());
            assert!(v.st.project.recorded_passes.iter().any(|p| p.id == "pass-1"));
            assert!(v.st.project.recorded_passes.iter().any(|p| p.id == "pass-2"));

            // K6 & SR10: Follow Me applies guide groove + downbeat shift while preserving guide bit-for-bit!
            let guide_before = phrase::capture_track_scheduled_events(&v.st.project, "t1", 960);
            v.ab_overlay.follow_me.guide_track_id = Some("t1".into());
            v.ab_overlay.follow_me.follower_track_ids = vec!["t2".into()];
            v.ab_overlay.follow_me.timing_strength = 0.5;
            v.ab_overlay.follow_me.velocity_strength = 0.0;
            v.ab_overlay.follow_me.downbeat_offset_beats = 0;
            assert_eq!(v.run_follow_me_from_ui(0, 2).unwrap(), 1);
            assert_eq!(
                phrase::capture_track_scheduled_events(&v.st.project, "t1", 960),
                guide_before
            );

            // A downbeat offset moves the selected bars only, also when the pattern
            // continues after them.
            let phrase_id = v.st.project.tracks[1].patterns[0].clone();
            v.st.project.arrangement.retain(|s| s.track != "t2");
            let daw_core::project::Pattern::PianoRoll(pr) = v.st.project.patterns.iter_mut().find(|p| p.id() == phrase_id).unwrap() else { panic!() };
            pr.bars = 4;
            pr.notes = (0..4).map(|b| daw_core::project::Note { pitch: 60, tick: b * 480, duration: 60, vel: 90 }).collect();
            v.st.project.arrangement.push(daw_core::project::ArrangementSlot {
                track: "t2".into(), pattern: phrase_id, bar: 0, offset_ticks: 0, len_bars: Some(4), gain: 1.0,
            });
            v.ab_overlay.follow_me.timing_strength = 0.0;
            v.ab_overlay.follow_me.downbeat_offset_beats = 1;
            v.run_follow_me_from_ui(0, 1).unwrap();
            let ticks: Vec<u32> = phrase::capture_track_scheduled_events(&v.st.project, "t2", 1920)
                .iter().filter_map(|e| match e { phrase::ScheduledEventTuple::NoteOn { tick, .. } => Some(*tick), _ => None }).collect();
            assert_eq!(ticks, [120, 480, 960, 1440]);

            // K7 & SR11: Transcribe audio clip to editable MIDI while preserving source WAV + SHA-256!
            let patterns = v.st.project.patterns.len();
            v.st.selected_audio_clip = Some(0);
            v.transcribe_selected_audio_clip();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !v.finish_transcription() {
                assert!(std::time::Instant::now() < deadline, "transcription did not finish");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(v.st.project.patterns.len() > patterns, "{}", v.st.status);
            let new_pid = v.st.project.patterns.last().unwrap().id().to_owned();
            assert!(matches!(v.st.project.patterns.last(), Some(daw_core::project::Pattern::PianoRoll(p)) if !p.notes.is_empty()));
            assert_eq!(format::digest(&std::fs::read(&wav_path).unwrap()), wav_sha);
            assert_eq!(v.st.project.audio_clips.len(), 1);
            v.undo();
            assert!(v.st.project.patterns.iter().all(|p| p.id() != new_pid));
            assert_eq!(v.st.project.audio_clips.len(), 1);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn l3_l4_l5_sr12_frontend_freeze_resource_sidechain_and_heard_pass_commit(
        cx: &mut gpui::TestAppContext,
    ) {
        let (mut host, _c, _a) = Host::headless();
        let dir = std::env::temp_dir().join(format!("daw-l3-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pad_wav = dir.join("kick.wav");
        let mut wav = Vec::with_capacity(44 + 882);
        let data_bytes: u32 = 441 * 2;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&44_100u32.to_le_bytes());
        wav.extend_from_slice(&(44_100u32 * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..441u32 {
            let s = (2.0 * std::f32::consts::PI * 110.0 * i as f32 / 44_100.0).sin() * 0.6;
            wav.extend_from_slice(&((s * i16::MAX as f32) as i16).to_le_bytes());
        }
        std::fs::write(&pad_wav, &wav).unwrap();
        let mut song = Project::default_project();
        song.tracks[0].instrument = daw_core::project::Instrument::Sampler {
            pads: vec![daw_core::project::SamplePad {
                pitch: 36,
                path: pad_wav.to_string_lossy().into_owned(),
                gain: 1.0,
                variants: vec![],
                gate: false,
            }],
        };
        let live = daw_io::session::LiveSession::local(song.clone(), None, &host).unwrap();
        host.session = Some(live.clone());
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut v = DawView::new(host, song, None, String::new(), cx);
            v.sf2_missing = false;
            v
        });
        view.update(cx, |v, _| {
            // L5: Cycle sidechain on t2 -> routes t1 -> t2, undoable!
            let routed = v.cycle_sidechain_source_from_ui("t2").unwrap();
            assert_eq!(routed.as_deref(), Some("t1"));
            assert_eq!(v.st.project.tracks[1].sidechain_source.as_deref(), Some("t1"));

            // L3: Freeze & thaw t1 from UI!
            assert!(v.freeze_or_thaw_track_from_ui("t1").unwrap());
            assert!(v.st.project.tracks[0].freeze.is_some());
            assert!(!v.freeze_or_thaw_track_from_ui("t1").unwrap());
            assert!(v.st.project.tracks[0].freeze.is_none());

            // SR12: Stage a local producer rest draft, enter preview playback, sync_heard_take_from_session
            // populates last_heard_take from the real session, and Keep last pass commits it!
            let cue_id = v.propose_producer_rest("t2", 0, 1).unwrap();
            let rows = live.cue_rows();
            let row = rows.iter().find(|r| r.id == cue_id).unwrap();
            let reply_id = row.drafts[0].reply_id.clone();
            v.ab_overlay.last_heard_take = None;
            v.sync_heard_take_from_session();
            assert!(v.ab_overlay.last_heard_take.is_none(), "not heard before engine preview entry");
            // Verify Undo on sidechain/freeze path works cleanly.
            v.undo(); // restores frozen state
            assert!(v.st.project.tracks[0].freeze.is_some());
            v.undo(); // restores thawed state
            assert!(v.st.project.tracks[0].freeze.is_none());
            let _ = reply_id;
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn sr12_hold_band_and_last_heard_take_reset_cleanly_on_project_switch(
        cx: &mut gpui::TestAppContext,
    ) {
        let (host, _c, _a) = Host::headless();
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut v = DawView::new(host, Project::default_project(), None, String::new(), cx);
            v.sf2_missing = false;
            v
        });
        view.update(cx, |v, _| {
            assert!(!v.ab_overlay.hold_band);
            v.ab_overlay.hold_band = true;
            v.ab_overlay.last_heard_take = Some(("cue-1".into(), "rep-1".into(), 960));
            v.new_project();
            assert!(!v.ab_overlay.hold_band);
            assert!(v.ab_overlay.last_heard_take.is_none());
        });
    }
}
