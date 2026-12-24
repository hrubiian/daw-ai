use crate::app::TopMenu;
use daw_core::project::Project;
#[cfg(test)]
use daw_core::sequencer::TICKS_PER_BAR;
use daw_core::sequencer::TICKS_PER_BEAT;
use std::collections::HashSet;
use std::path::PathBuf;

/// Active top-level workspace view (SR1: Arrange is default).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WorkspaceView {
    #[default]
    Arrange,
    StudioRoom,
}

/// Dock visibility snapshot saved when collapsing docks for Studio Room rehearsal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedDockLayout {
    pub mixer_open: bool,
    pub browser_open: bool,
    pub arrange_full: bool,
}

/// Editors in the bottom dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockTab {
    Sequencer,
    PianoRoll,
    Fx,
    Clip,
}

impl DockTab {
    pub fn label(self) -> &'static str {
        match self {
            DockTab::Sequencer => "Sequencer",
            DockTab::PianoRoll => "Piano Roll",
            DockTab::Fx => "FX",
            DockTab::Clip => "Clip",
        }
    }
    pub const ALL: [DockTab; 4] = [
        DockTab::Sequencer,
        DockTab::PianoRoll,
        DockTab::Fx,
        DockTab::Clip,
    ];
}

/// Timeline grid snapping resolution for moving, cropping, splitting, and pasting audio clips.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SnapGrid {
    Off,
    Sixteenth,
    Eighth,
    #[default]
    Quarter,
    Bar,
}

impl SnapGrid {
    pub const ALL: [SnapGrid; 5] = [
        SnapGrid::Off,
        SnapGrid::Sixteenth,
        SnapGrid::Eighth,
        SnapGrid::Quarter,
        SnapGrid::Bar,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SnapGrid::Off => "Off",
            SnapGrid::Sixteenth => "1/16",
            SnapGrid::Eighth => "1/8",
            SnapGrid::Quarter => "1/4",
            SnapGrid::Bar => "Bar",
        }
    }

    pub fn next(self) -> Self {
        match self {
            SnapGrid::Off => SnapGrid::Sixteenth,
            SnapGrid::Sixteenth => SnapGrid::Eighth,
            SnapGrid::Eighth => SnapGrid::Quarter,
            SnapGrid::Quarter => SnapGrid::Bar,
            SnapGrid::Bar => SnapGrid::Off,
        }
    }

    /// Quantization step in ticks, or `None` when snapping is Off.
    pub fn step_ticks(self, ticks_per_bar: u32) -> Option<f64> {
        let tpb = f64::from(ticks_per_bar.max(1));
        let beat = f64::from(TICKS_PER_BEAT);
        match self {
            SnapGrid::Off => None,
            SnapGrid::Sixteenth => Some(beat / 4.0),
            SnapGrid::Eighth => Some(beat / 2.0),
            SnapGrid::Quarter => Some(beat),
            SnapGrid::Bar => Some(tpb),
        }
    }
}

/// The GPUI-independent slice of app state, so logic is unit-testable without a
/// window or the engine running. `app.rs`'s root view wraps this plus the `Host`.
/// What's being renamed inline (double-click on a name).
#[derive(Debug, Clone, PartialEq)]
pub enum RenameTarget {
    Track(String),
    Pattern(String),
    /// (pattern id, row index)
    Row(String, usize),
}

pub struct HeadlessState {
    pub project: Project,
    pub project_path: Option<PathBuf>,
    pub file_revision: Option<String>,
    pub saved_hash: String,
    pub playhead: u32,
    /// Currently selected track id (drives header highlight + which dock content).
    pub selected_track: Option<String>,
    /// Soloed track ids. Non-empty → only these tracks sound.
    pub soloed: HashSet<String>,
    /// Global FX bypass toggle (auditions dry signal without modifying project).
    pub fx_bypass: bool,
    pub active_dock: DockTab,
    pub mixer_open: bool,
    pub browser_open: bool,
    /// Pattern currently shown in the editor dock (defaults to the selected
    /// track's first pattern; changed by the pattern picker or a clip click).
    pub selected_pattern: Option<String>,
    /// Which GM category is selected in the instrument browser.
    pub browser_category: usize,
    /// JAM mode: hot-reload the project file when it changes on disk.
    pub jam_mode: bool,
    /// Transient status line (save/export/live feedback).
    pub status: String,
    /// Last-seen project file mtime, for optional file-watch change detection.
    pub project_mtime: Option<std::time::SystemTime>,
    /// Preferred mixer and editor heights in pixels.
    pub mixer_h: f32,
    pub dock_h: f32,
    /// Waveform peaks cached by WAV path (computed lazily on first render).
    pub peaks_cache: std::collections::HashMap<String, std::sync::Arc<Vec<f32>>>,
    /// Source-duration (seconds) cache, keyed by WAV path.
    pub peaks_dur_cache: std::collections::HashMap<String, f64>,
    /// Per-track lane heights (px), keyed by track id. Absent = `default_track_h`.
    pub track_heights: std::collections::HashMap<String, f32>,
    /// Global default track height (px), adjustable via Track Height zoom.
    pub default_track_h: f32,
    /// Arrangement track-header column width (px), draggable by the user.
    pub track_header_w: f32,
    /// Active timeline snap resolution for audio clip editing.
    pub snap_grid: SnapGrid,
    /// Currently selected audio clip index in `project.audio_clips`.
    pub selected_audio_clip: Option<usize>,
    /// The selected clip and the clip count before the project may be replaced.
    remembered_clip: Option<(daw_core::project::AudioClip, usize)>,
    /// Audio clip clipboard for Cut / Copy / Paste (`Ctrl+X` / `Ctrl+C` / `Ctrl+V`).
    pub audio_clipboard: Option<daw_core::project::AudioClip>,
    /// Full-window Arrange mode: arrangement fills the window below the header.
    pub arrange_full: bool,
    /// Arrangement zoom factor; effective bar width = BAR_W * arrange_zoom (clamped in app).
    pub arrange_zoom: f32,
    /// Horizontal scroll offset (px) of the arrange timeline; 0 = bar 1 at the left.
    pub arrange_scroll_x: f32,
    /// Vertical scroll offset (px) of the track area; 0 = first track at the top.
    /// Shared by the track-header column and the arrange lanes so they stay aligned.
    pub arrange_scroll_y: f32,
    /// Which top menu dropdown is open (None = closed).
    pub open_menu: Option<TopMenu>,
    /// Instrument-browser search query (empty = normal category view).
    pub browser_search: String,
    /// Accent-color index into app::ACCENTS.
    pub accent_idx: usize,
    /// Whether the Audio Effects overlay is open.
    pub fx_window_open: bool,
    /// Selected return bus (0 = reverb, 1 = delay): FX dock shows its params.
    pub selected_return: Option<usize>,
    /// CLAP discovery results (background scan at startup).
    pub clap_plugins: Vec<daw_core::audio::clap::ClapPluginDesc>,
    /// Param & editor metadata per live CLAP slot uid.
    pub clap_meta: std::collections::HashMap<String, daw_core::audio::clap::ClapSlotMeta>,
    /// Inline rename state: target + edit buffer (double-click a name).
    pub renaming: Option<RenameTarget>,
    pub rename_buf: String,
    /// Anchor of the audio-clip drag in progress (`None` between drags).
    pub audio_drag: Option<AudioDragAnchor>,
    /// A CLAP instrument click waiting for its confirming second click:
    /// (track id, plugin path, plugin id, when armed).
    pub pending_instrument: Option<(String, String, String, std::time::Instant)>,
    /// SR1 · Active workspace view (`Arrange` default; `StudioRoom` stage).
    pub workspace_view: WorkspaceView,
    /// SR1 · Saved dock visibility when collapsed for Studio Room rehearsal.
    pub saved_dock_layout: Option<SavedDockLayout>,
}

/// How long an armed instrument swap waits for its confirming click.
const INSTRUMENT_CONFIRM_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

/// What an audio-clip drag moves: the whole clip, a crop edge, or a time-stretch edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioDragKind {
    Move,
    CropStart,
    CropEnd,
    StretchEnd,
}

/// Cursor x and clip placement captured on a drag's first move event.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioDragAnchor {
    idx: usize,
    kind: AudioDragKind,
    anchor_sec: f64,
    start_sec: f64,
    offset_sec: f64,
    len_sec: f64,
    playback_rate: f32,
}

impl HeadlessState {
    /// Convert an audio time in seconds to a timeline pixel x coordinate
    /// through the project's meter and tempo map (fractional sub-tick precision).
    pub fn seconds_to_timeline_x(&self, sec: f64, bar_w: f32) -> f32 {
        let tpb = f64::from(self.project.ticks_per_bar().max(1));
        let tick = daw_core::musical_time::seconds_to_tick_f64(
            self.bpm(),
            &self.project.tempo_changes,
            sec.max(0.0),
        );
        (tick / tpb * f64::from(bar_w)) as f32
    }

    /// Convert a timeline pixel x coordinate (scroll-adjusted, relative to bar 0)
    /// back to seconds through the project's meter and tempo map.
    pub fn timeline_x_to_seconds(&self, timeline_x: f64, bar_w: f32) -> f64 {
        let tpb = f64::from(self.project.ticks_per_bar().max(1));
        let tick = (timeline_x / f64::from(bar_w.max(f32::EPSILON))).max(0.0) * tpb;
        daw_core::musical_time::tick_f64_to_seconds(self.bpm(), &self.project.tempo_changes, tick)
    }

    /// True while clip `idx` is being dragged as `kind` (anchor captured).
    pub fn is_audio_drag(&self, idx: usize, kind: AudioDragKind) -> bool {
        self.audio_drag.is_some_and(|a| a.idx == idx && a.kind == kind)
    }

    /// Snap a timeline time in seconds to the active `snap_grid` (no-op if Off or `bypass`).
    pub fn snap_time_sec(&self, sec: f64, bypass: bool) -> f64 {
        if bypass {
            return sec.max(0.0);
        }
        let Some(step) = self.snap_grid.step_ticks(self.project.ticks_per_bar()) else {
            return sec.max(0.0);
        };
        let tick = daw_core::musical_time::seconds_to_tick_f64(
            self.bpm(),
            &self.project.tempo_changes,
            sec.max(0.0),
        );
        let snapped = (tick / step).round() * step;
        daw_core::musical_time::tick_f64_to_seconds(
            self.bpm(),
            &self.project.tempo_changes,
            snapped.max(0.0),
        )
    }

    /// Drag clip `idx` (body, crop edge, or stretch edge) using musical-time mapping.
    pub fn drag_audio_clip_musical(
        &mut self,
        idx: usize,
        kind: AudioDragKind,
        timeline_x: f64,
        bar_w: f32,
    ) -> bool {
        self.drag_audio_clip_musical_snapped(idx, kind, timeline_x, bar_w, true)
    }

    /// Drag clip `idx` with optional grid snapping (`bypass_snap = true` disables snap).
    pub fn drag_audio_clip_musical_snapped(
        &mut self,
        idx: usize,
        kind: AudioDragKind,
        timeline_x: f64,
        bar_w: f32,
        bypass_snap: bool,
    ) -> bool {
        let Some(c) = self.project.audio_clips.get(idx) else { return false };
        let before = (c.start_sec, c.offset_sec, c.len_sec, c.playback_rate);
        let pointer_sec = self.timeline_x_to_seconds(timeline_x, bar_w);
        if !self.is_audio_drag(idx, kind) {
            self.audio_drag = Some(AudioDragAnchor {
                idx,
                kind,
                anchor_sec: pointer_sec,
                start_sec: before.0,
                offset_sec: before.1,
                len_sec: before.2,
                playback_rate: before.3,
            });
        }
        let Some(a) = self.audio_drag else { return false };
        let delta = pointer_sec - a.anchor_sec;
        // Restore the anchored placement, then apply the whole travel once.
        if let Some(c) = self.project.audio_clips.get_mut(idx) {
            c.start_sec = a.start_sec;
            c.offset_sec = a.offset_sec;
            c.len_sec = a.len_sec;
            c.playback_rate = a.playback_rate;
        }
        match kind {
            AudioDragKind::Move => {
                let target = self.snap_time_sec((a.start_sec + delta).max(0.0), bypass_snap);
                self.project.move_audio_clip(idx, target);
            }
            AudioDragKind::CropStart => {
                let target_start = self.snap_time_sec((a.start_sec + delta).max(0.0), bypass_snap);
                self.project.crop_audio_clip_start(idx, target_start - a.start_sec);
            }
            AudioDragKind::CropEnd => {
                let target_end = self.snap_time_sec((a.start_sec + a.len_sec + delta).max(0.0), bypass_snap);
                self.project.crop_audio_clip_end(idx, target_end - a.start_sec);
            }
            AudioDragKind::StretchEnd => {
                let target_end = self.snap_time_sec((a.start_sec + a.len_sec + delta).max(0.0), bypass_snap);
                self.project.stretch_audio_clip_end(idx, target_end - a.start_sec);
            }
        }
        let c = &self.project.audio_clips[idx];
        (c.start_sec, c.offset_sec, c.len_sec, c.playback_rate) != before
    }

    /// Constant-tempo wrapper: drag clip `idx` at `mouse_x` with `pps` pixels/sec.
    pub fn drag_audio_clip(&mut self, idx: usize, kind: AudioDragKind, mouse_x: f32, pps: f32) -> bool {
        let bar_w = (f64::from(pps.max(f32::EPSILON)) * self.project.seconds_per_bar()) as f32;
        self.drag_audio_clip_musical(idx, kind, f64::from(mouse_x), bar_w)
    }

    /// The drag was released: the next drag re-anchors at its own grab.
    pub fn end_audio_drag(&mut self) {
        self.audio_drag = None;
    }

    pub fn from_project(project: Project, project_path: Option<PathBuf>) -> Self {
        let file_revision = project_path.as_ref().and_then(|path| daw_core::project::format::load_versioned(path).ok().map(|(disk, revision)| {
            if daw_core::project::format::project_revision(&disk).ok() == daw_core::project::format::project_revision(&project).ok() { revision } else { "stale-loaded-project".into() }
        }));
        let saved_hash = daw_core::project::format::project_revision(&project).unwrap_or_default();
        let selected_track = project.tracks.first().map(|t| t.id.clone());
        let selected_pattern = selected_track
            .as_ref()
            .and_then(|tid| project.tracks.iter().find(|t| &t.id == tid))
            .and_then(|t| t.patterns.first().cloned());
        Self {
            project,
            project_path,
            file_revision,
            saved_hash,
            playhead: 0,
            selected_track,
            soloed: HashSet::new(),
            fx_bypass: false,
            active_dock: DockTab::Sequencer,
            mixer_open: false,
            browser_open: false,
            selected_pattern,
            browser_category: 0,
            jam_mode: false,
            status: String::new(),
            project_mtime: None,
            mixer_h: 304.0,
            dock_h: 200.0,
            peaks_cache: std::collections::HashMap::new(),
            peaks_dur_cache: std::collections::HashMap::new(),
            track_heights: std::collections::HashMap::new(),
            default_track_h: 72.0,
            track_header_w: 460.0,
            snap_grid: SnapGrid::Quarter,
            selected_audio_clip: None,
            remembered_clip: None,
            audio_clipboard: None,
            arrange_full: false,
            arrange_zoom: 1.0,
            arrange_scroll_x: 0.0,
            arrange_scroll_y: 0.0,
            open_menu: None,
            browser_search: String::new(),
            accent_idx: 0,
            fx_window_open: false,
            selected_return: None,
            clap_plugins: Vec::new(),
            clap_meta: std::collections::HashMap::new(),
            renaming: None,
            rename_buf: String::new(),
            audio_drag: None,
            pending_instrument: None,
            workspace_view: WorkspaceView::Arrange,
            saved_dock_layout: None,
        }
    }

    /// SR1 · Switch between Arrange and Studio Room without touching the song,
    /// selection, pattern, zoom, docks, saved hash, or undo history.
    pub fn switch_workspace_view(&mut self, view: WorkspaceView) {
        self.workspace_view = view;
    }

    /// SR1 · Collapse mixer/browser/editor docks for rehearsal and restore the
    /// exact previous dock state on return.
    pub fn toggle_rehearsal_docks(&mut self) {
        if let Some(saved) = self.saved_dock_layout.take() {
            self.mixer_open = saved.mixer_open;
            self.browser_open = saved.browser_open;
            self.arrange_full = saved.arrange_full;
        } else {
            self.saved_dock_layout = Some(SavedDockLayout {
                mixer_open: self.mixer_open,
                browser_open: self.browser_open,
                arrange_full: self.arrange_full,
            });
            self.mixer_open = false;
            self.browser_open = false;
            self.arrange_full = true;
        }
    }

    /// SR2 · Move track selection up/down by `delta` using stable track IDs
    /// (supports compact 800×480 keyboard navigation).
    pub fn select_adjacent_track(&mut self, delta: isize) {
        if self.project.tracks.is_empty() {
            self.selected_track = None;
            self.selected_pattern = None;
            return;
        }
        let cur = self
            .selected_track
            .as_deref()
            .and_then(|id| self.project.tracks.iter().position(|t| t.id == id))
            .unwrap_or(0);
        let len = self.project.tracks.len() as isize;
        let next = (cur as isize + delta).clamp(0, len - 1) as usize;
        let next_id = self.project.tracks[next].id.clone();
        self.select_track(&next_id);
    }

    pub fn bpm(&self) -> f64 {
        self.project.project.bpm
    }

    pub fn playhead(&self) -> u32 {
        self.playhead
    }

    pub fn set_playhead(&mut self, tick: u32) {
        self.playhead = tick;
    }

    /// Zero-based bar index the playhead currently sits in.
    pub fn current_bar(&self) -> u32 {
        self.playhead / self.project.ticks_per_bar()
    }

    pub fn select_track(&mut self, id: &str) {
        self.selected_return = None;
        self.selected_track = Some(id.to_string());
        self.selected_pattern = self
            .project
            .tracks
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.patterns.first().cloned());
    }

    /// Repair the selection after the project was replaced (undo, a shared
    /// session update, a JAM reload): keep the selected track and pattern
    /// when they still exist, else fall back to the nearest valid choice.
    pub fn reconcile_selection(&mut self) {
        let track_alive = self.selected_track.as_ref()
            .is_some_and(|id| self.project.tracks.iter().any(|t| &t.id == id));
        if !track_alive {
            self.selected_track = self.project.tracks.first().map(|t| t.id.clone());
        }
        let patterns = self.track_pattern_ids();
        if !self.selected_pattern.as_ref().is_some_and(|p| patterns.contains(p)) {
            self.selected_pattern = patterns.first().cloned();
        }
        let ids: HashSet<&str> = self.project.tracks.iter().map(|t| t.id.as_str()).collect();
        self.soloed.retain(|id| ids.contains(id.as_str()));
        self.track_heights.retain(|id, _| ids.contains(id.as_str()));
        if self.renaming.is_some() { self.renaming = None; }
        self.selected_audio_clip = self.selected_audio_clip.and_then(|i| self.surviving_audio_clip(i));
        self.remember_audio_clip();
    }

    /// Note which clip is selected, before undo or an agent's edit replaces the
    /// project: a list position alone could point at a different clip after it.
    pub fn remember_audio_clip(&mut self) {
        let clips = &self.project.audio_clips;
        self.remembered_clip = self.selected_audio_clip.and_then(|i| clips.get(i)).map(|c| (c.clone(), clips.len()));
    }

    fn surviving_audio_clip(&self, index: usize) -> Option<usize> {
        let (old, count) = self.remembered_clip.as_ref()?;
        let clips = &self.project.audio_clips;
        let source = |c: &daw_core::project::AudioClip| c.track == old.track && c.path == old.path;
        let placed = |c: &daw_core::project::AudioClip| source(c) && c.start_sec == old.start_sec && c.offset_sec == old.offset_sec;
        if clips.get(index).is_some_and(placed) {
            return Some(index);
        }
        clips.iter().position(placed)
            // Moved or cropped in place: nothing was added or removed.
            .or_else(|| (clips.len() == *count && clips.get(index).is_some_and(source)).then_some(index))
    }

    pub fn select_pattern(&mut self, id: &str) {
        self.selected_pattern = Some(id.to_string());
    }

    pub fn selected_pattern_id(&self) -> Option<String> {
        self.selected_pattern.clone()
    }

    /// Pattern ids belonging to the selected track, in track order.
    pub fn track_pattern_ids(&self) -> Vec<String> {
        self.selected_track
            .as_ref()
            .and_then(|tid| self.project.tracks.iter().find(|t| &t.id == tid))
            .map(|t| t.patterns.clone())
            .unwrap_or_default()
    }

    pub fn set_browser_category(&mut self, idx: usize) {
        self.browser_category = idx;
    }

    /// Current playhead position in seconds (from tick + project bpm).
    pub fn playhead_seconds(&self) -> f64 {
        let ticks_per_sec = (self.project.project.bpm / 60.0) * TICKS_PER_BEAT as f64;
        self.playhead as f64 / ticks_per_sec.max(1.0)
    }

    pub fn set_status(&mut self, s: impl Into<String>) { self.status = s.into(); }

    /// Whether a click on CLAP instrument `plugin_id` should replace track
    /// `tid`'s instrument now. The first track is selected on open, so a
    /// single browser click used to silently swap out its sound: the first
    /// click only arms the swap (the status line says so), and a second click
    /// on the same plugin within a few seconds confirms it. A track that
    /// already plays this plugin is left alone (re-picking resets its patch).
    pub fn confirm_clap_instrument(&mut self, tid: &str, path: &str, plugin_id: &str, now: std::time::Instant) -> bool {
        let Some(track) = self.project.tracks.iter().find(|t| t.id == tid) else { return false };
        let current = match &track.instrument {
            daw_core::project::Instrument::Clap(s) if s.path == path && s.id == plugin_id => {
                self.pending_instrument = None;
                self.status = format!("{} already plays {plugin_id}", track.name);
                return false;
            }
            daw_core::project::Instrument::Clap(s) => s.id.clone(),
            daw_core::project::Instrument::Soundfont { preset, soundfont: Some(sf), .. } => format!("{sf} preset {preset}"),
            daw_core::project::Instrument::Soundfont { preset, .. } => format!("GM preset {preset}"),
            daw_core::project::Instrument::Sampler { .. } => "sampler".into(),
            daw_core::project::Instrument::AudioFile { .. } => "audio".into(),
            daw_core::project::Instrument::Sfz { path } => format!("sfz {path}"),
        };
        let confirmed = matches!(&self.pending_instrument,
            Some((t, p, id, at)) if t == tid && p == path && id == plugin_id && now.duration_since(*at) <= INSTRUMENT_CONFIRM_WINDOW);
        if confirmed {
            self.pending_instrument = None;
        } else {
            self.status = format!("click {plugin_id} again to replace {} ({current})", track.name);
            self.pending_instrument = Some((tid.into(), path.into(), plugin_id.into(), now));
        }
        confirmed
    }
    pub fn toggle_jam(&mut self) {
        self.jam_mode = !self.jam_mode;
        // Re-arm the hot-reload guard so re-enabling JAM re-observes (doesn't
        // instantly reload a file edited while JAM was off).
        self.project_mtime = None;
    }

    pub fn toggle_solo(&mut self, id: &str) {
        if !self.soloed.remove(id) {
            self.soloed.insert(id.to_string());
        }
    }

    /// Whether `id` should be silenced right now: its own mute flag, or — when
    /// anything is soloed — not being one of the soloed tracks.
    pub fn effective_muted(&self, id: &str) -> bool {
        let own = self.project.tracks.iter()
            .find(|t| t.id == id)
            .map(|t| t.muted)
            .unwrap_or(false);
        let solo_silenced = !self.soloed.is_empty() && !self.soloed.contains(id);
        own || solo_silenced
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaced_project_keeps_a_surviving_selection_and_repairs_a_stale_one() {
        let mut st = HeadlessState::from_project(Project::default_project(), None);
        let second = st.project.tracks[1].id.clone();
        st.select_track(&second);
        st.soloed.insert(second.clone());
        let pattern = st.selected_pattern.clone();
        // An agent edit that leaves the track in place keeps the selection.
        st.project.project.bpm += 3.;
        st.reconcile_selection();
        assert_eq!(st.selected_track.as_deref(), Some(second.as_str()));
        assert_eq!(st.selected_pattern, pattern);
        assert!(st.soloed.contains(&second));
        // Removing it falls back to a track and pattern that exist.
        st.project.remove_track(&second);
        st.reconcile_selection();
        let first = st.project.tracks[0].id.clone();
        assert_eq!(st.selected_track.as_deref(), Some(first.as_str()));
        assert_eq!(st.selected_pattern, st.project.tracks[0].patterns.first().cloned());
        assert!(st.soloed.is_empty(), "solo of a removed track must not silence the rest");
    }

    #[test]
    fn selected_audio_clip_survives_edits_to_other_clips_and_never_moves_to_another() {
        let mut st = HeadlessState::from_project(Project::default_project(), None);
        let track = st.project.add_track(daw_core::project::TrackType::Audio);
        for (i, path) in ["a.wav", "b.wav", "c.wav"].into_iter().enumerate() {
            st.project.add_audio_clip(&track, path, i as f64 * 4.0, 4.0);
        }
        let selected = |st: &HeadlessState| st.selected_audio_clip.map(|i| st.project.audio_clips[i].path.clone());
        st.selected_audio_clip = Some(1);
        st.remember_audio_clip();
        // An agent removes the first clip: the selection follows "b".
        st.project.remove_audio_clip(0);
        st.reconcile_selection();
        assert_eq!(selected(&st).as_deref(), Some("b.wav"));
        // A changed gain or an undone move keeps it.
        st.project.audio_clips[0].start_sec = 9.0;
        st.reconcile_selection();
        assert_eq!(selected(&st).as_deref(), Some("b.wav"));
        // Removing "b" itself must not leave "c" selected.
        st.remember_audio_clip();
        st.project.remove_audio_clip(0);
        st.reconcile_selection();
        assert_eq!(st.selected_audio_clip, None);
    }

    fn st_with_clip(start_sec: f64) -> HeadlessState {
        let mut p = Project::default_project();
        let t = p.add_track(daw_core::project::TrackType::Audio);
        p.audio_clips.push(daw_core::project::AudioClip {
            track: t, path: "take.wav".into(), start_sec, offset_sec: 0.0, len_sec: 4.0, gain: 1.0,
            ..Default::default()
        });
        HeadlessState::from_project(p, None)
    }

    #[test]
    fn audio_clip_drag_follows_the_cursor_without_jumping_or_running_away() {
        // 100 px per second; the user grabs the clip mid-body at x = 300.
        let mut st = st_with_clip(2.0);
        let clip = |st: &HeadlessState| st.project.audio_clips[0].clone();
        st.drag_audio_clip(0, AudioDragKind::Move, 300.0, 100.0);
        assert_eq!(clip(&st).start_sec, 2.0, "grabbing doesn't jump the clip");
        // Several move events arrive before the next repaint (same stale
        // bounds): the clip must land at the cursor delta, not accumulate.
        for _ in 0..5 {
            st.drag_audio_clip(0, AudioDragKind::Move, 350.0, 100.0);
        }
        assert!((clip(&st).start_sec - 2.5).abs() < 1e-9, "moved +0.5 s once, got {}", clip(&st).start_sec);
        st.drag_audio_clip(0, AudioDragKind::Move, 250.0, 100.0);
        assert!((clip(&st).start_sec - 1.5).abs() < 1e-9, "and back left");
        // A new drag (after release) re-anchors at its own grab point.
        st.end_audio_drag();
        st.drag_audio_clip(0, AudioDragKind::Move, 900.0, 100.0);
        assert!((clip(&st).start_sec - 1.5).abs() < 1e-9, "re-grab elsewhere: no jump");
    }

    #[test]
    fn audio_clip_crop_drags_are_anchored_too() {
        let mut st = st_with_clip(2.0);
        let clip = |st: &HeadlessState| st.project.audio_clips[0].clone();
        // Right edge: +1 s, repeated events don't keep growing it.
        st.drag_audio_clip(0, AudioDragKind::CropEnd, 600.0, 100.0);
        for _ in 0..3 { st.drag_audio_clip(0, AudioDragKind::CropEnd, 700.0, 100.0); }
        assert!((clip(&st).len_sec - 5.0).abs() < 1e-9, "len 4 → 5, got {}", clip(&st).len_sec);
        st.end_audio_drag();
        // Left edge: trim 0.5 s off the front; the audio under the cut stays put.
        st.drag_audio_clip(0, AudioDragKind::CropStart, 200.0, 100.0);
        for _ in 0..3 { st.drag_audio_clip(0, AudioDragKind::CropStart, 250.0, 100.0); }
        let c = clip(&st);
        assert!((c.start_sec - 2.5).abs() < 1e-9 && (c.offset_sec - 0.5).abs() < 1e-9 && (c.len_sec - 4.5).abs() < 1e-9,
            "trimmed once: {c:?}");
    }

    #[test]
    fn audio_clip_musical_mapping_and_drag_align_across_tempo_ramp_scroll_and_zoom() {
        use daw_core::project::TempoPoint;
        let mut p = Project::default_project();
        p.project.bpm = 120.0;
        p.project.time_signature = [4, 4];
        // Constant-tempo parity check first.
        let st_const = HeadlessState::from_project(p.clone(), None);
        let bar_w = 120.0f32;
        let pps = bar_w / st_const.project.seconds_per_bar() as f32;
        for sec in [0.0, 0.375, 2.0, 5.12345] {
            let x = st_const.seconds_to_timeline_x(sec, bar_w);
            assert!((x - (sec as f32) * pps).abs() < 1e-4, "constant-tempo pixel parity at {sec}s");
            let back = st_const.timeline_x_to_seconds(f64::from(x), bar_w);
            assert!((back - sec).abs() < 1e-6, "constant-tempo round trip at {sec}s");
        }

        // Tempo ramp: 120 BPM from bar 0..2, then ramp 120 -> 60 BPM across bars 2..4 (ticks 960..1920).
        p.tempo_changes = vec![
            TempoPoint { tick: 960, bpm: 120.0, ramp: false },
            TempoPoint { tick: 1920, bpm: 60.0, ramp: true },
        ];
        p.audio_clips.push(daw_core::project::AudioClip {
            track: "t1".into(),
            path: "take.wav".into(),
            start_sec: 4.0, // bar 2.0 exactly
            offset_sec: 0.25,
            len_sec: 3.0,
            gain: 1.0,
            ..Default::default()
        });
        let mut st = HeadlessState::from_project(p, None);
        let zoom_bar_w = 180.0f32;
        let left_x = st.seconds_to_timeline_x(4.0, zoom_bar_w);
        let right_x = st.seconds_to_timeline_x(7.0, zoom_bar_w);
        assert!((left_x - 2.0 * zoom_bar_w).abs() < 1e-4, "bar 2 starts at 2 * bar_w");
        // In the ramp 120 -> 60 BPM, 3 seconds covers fewer bars than at 120 BPM (1.5 bars = 270 px).
        assert!(right_x - left_x < 1.5 * zoom_bar_w - 10.0, "width={}", right_x - left_x);

        // Sub-tick fractional round-trip across the ramp.
        for sec in [4.00137, 5.4321, 7.89012] {
            let x = st.seconds_to_timeline_x(sec, zoom_bar_w);
            let back = st.timeline_x_to_seconds(f64::from(x), zoom_bar_w);
            assert!((back - sec).abs() < 1e-5, "ramp round trip failed for {sec}: back={back}");
        }

        // Move across the ramp with nonzero scroll accounted for by timeline_x.
        let anchor_x = f64::from(st.seconds_to_timeline_x(4.5, zoom_bar_w));
        let dest_x = f64::from(st.seconds_to_timeline_x(6.25, zoom_bar_w));
        st.drag_audio_clip_musical(0, AudioDragKind::Move, anchor_x, zoom_bar_w);
        assert!(st.drag_audio_clip_musical(0, AudioDragKind::Move, dest_x, zoom_bar_w));
        assert!((st.project.audio_clips[0].start_sec - (4.0 + 1.75)).abs() < 1e-5);
        st.end_audio_drag();

        // Trim end down below MIN_CLIP_SEC: clamps to MIN_CLIP_SEC cleanly.
        let end_anchor = f64::from(st.seconds_to_timeline_x(8.75, zoom_bar_w));
        let tiny_target = f64::from(st.seconds_to_timeline_x(4.0, zoom_bar_w));
        st.drag_audio_clip_musical(0, AudioDragKind::CropEnd, end_anchor, zoom_bar_w);
        st.drag_audio_clip_musical(0, AudioDragKind::CropEnd, tiny_target, zoom_bar_w);
        assert!((st.project.audio_clips[0].len_sec - daw_core::project::MIN_CLIP_SEC).abs() < 1e-9);
    }

    #[test]
    fn state_reads_project_metadata() {
        let project = Project::default_project();
        let bpm = project.project.bpm;
        let st = HeadlessState::from_project(project, None);
        assert_eq!(st.bpm(), bpm);
        assert_eq!(st.playhead(), 0);
        assert_eq!(st.selected_track.as_deref(), Some("t1")); // first track selected
        assert!(!st.mixer_open);
        assert_eq!(st.active_dock, DockTab::Sequencer);
    }

    #[test]
    fn set_playhead_updates() {
        let mut st = HeadlessState::from_project(Project::default_project(), None);
        st.set_playhead(480);
        assert_eq!(st.playhead(), 480);
    }

    #[test]
    fn tick_to_bar_uses_ticks_per_bar() {
        let mut st = HeadlessState::from_project(Project::default_project(), None);
        assert_eq!(st.current_bar(), 0);
        st.set_playhead(TICKS_PER_BAR);
        assert_eq!(st.current_bar(), 1);            // exactly one bar in
        st.set_playhead(TICKS_PER_BAR * 2 - 1);
        assert_eq!(st.current_bar(), 1);            // still in bar 1, not yet bar 2
    }

    #[test]
    fn selecting_track_picks_its_first_pattern() {
        let mut st = HeadlessState::from_project(Project::default_project(), None);
        // default: first track t1 selected, whose first pattern is p1.
        assert_eq!(st.selected_pattern.as_deref(), Some("p1"));
        st.select_track("t2");
        assert_eq!(st.selected_pattern.as_deref(), Some("p2"));
        // explicit pattern selection overrides
        st.select_pattern("p1");
        assert_eq!(st.selected_pattern_id(), Some("p1".to_string()));
    }

    #[test]
    fn track_pattern_ids_lists_selected_tracks_patterns() {
        let st = HeadlessState::from_project(Project::default_project(), None);
        // t1 has ["p1"]; selecting it lists p1
        assert_eq!(st.track_pattern_ids(), vec!["p1".to_string()]);
    }

    #[test]
    fn browser_category_defaults_zero_and_sets() {
        let mut st = HeadlessState::from_project(Project::default_project(), None);
        assert_eq!(st.browser_category, 0);
        st.set_browser_category(4);
        assert_eq!(st.browser_category, 4);
    }

    #[test]
    fn phase4_state_defaults_and_setters() {
        let mut st = HeadlessState::from_project(Project::default_project(), None);
        assert!(!st.jam_mode);
        assert_eq!(st.status, "");
        assert_eq!(st.snap_grid, SnapGrid::Quarter);
        st.set_status("saved");
        assert_eq!(st.status, "saved");
        st.toggle_jam();
        assert!(st.jam_mode);
        st.snap_grid = st.snap_grid.next();
        assert_eq!(st.snap_grid, SnapGrid::Bar);
    }

    #[test]
    fn clap_instrument_click_asks_before_replacing_a_tracks_sound() {
        let mut st = HeadlessState::from_project(Project::default_project(), None);
        let tid = st.project.tracks[0].id.clone();
        let t0 = std::time::Instant::now();
        let surge = ("/usr/lib/clap/Surge XT.clap", "org.surge-synth-team.surge-xt");
        assert!(!st.confirm_clap_instrument(&tid, surge.0, surge.1, t0), "first click only arms the swap");
        assert!(st.status.contains("again"), "status says how to confirm: {}", st.status);
        assert!(st.confirm_clap_instrument(&tid, surge.0, surge.1, t0 + std::time::Duration::from_secs(2)), "second click confirms");
        // A second click long after the first is a new first click.
        assert!(!st.confirm_clap_instrument(&tid, surge.0, surge.1, t0 + std::time::Duration::from_secs(10)));
        assert!(!st.confirm_clap_instrument(&tid, surge.0, surge.1, t0 + std::time::Duration::from_secs(20)), "stale arm expired");
        // Clicking a different plugin re-arms instead of confirming.
        assert!(!st.confirm_clap_instrument(&tid, "/x.clap", "other.synth", t0 + std::time::Duration::from_secs(21)));
        // A track that already plays this plugin keeps its sound (re-picking would reset it).
        st.project.set_track_clap_instrument(&tid, surge.0, surge.1).unwrap();
        let t1 = t0 + std::time::Duration::from_secs(30);
        assert!(!st.confirm_clap_instrument(&tid, surge.0, surge.1, t1));
        assert!(!st.confirm_clap_instrument(&tid, surge.0, surge.1, t1), "same plugin never replaces itself");
    }

    #[test]
    fn solo_makes_other_tracks_effectively_muted() {
        let mut st = HeadlessState::from_project(Project::default_project(), None);
        // nothing soloed → effective mute follows the track's own flag
        assert!(!st.effective_muted("t1"));
        st.toggle_solo("t2");
        assert!(st.effective_muted("t1"));   // not soloed → silenced
        assert!(!st.effective_muted("t2"));  // soloed → audible
        st.toggle_solo("t2");                // un-solo
        assert!(!st.effective_muted("t1"));
    }
}
