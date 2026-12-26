use crate::midi::MidiEvent;
use crate::midi_map::{ButtonAction, FaderParam, KnobParam, MidiMap};
use crossbeam_channel::Sender;
use daw_io::recording::{CaptureSlot, RecordingController, TakeOutcome};
use daw_core::dsp::output::OutputHistory;
use daw_core::project::{ArrangementSlot, Instrument, Note, Pattern, Project, TrackType};
use daw_core::sequencer::SequencerCommand;
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicU8, AtomicU32, Ordering},
    Arc, Mutex,
};

#[derive(Debug, Clone, PartialEq)]
pub enum DialogMode { None, SaveAs, ExportWav }

/// Sequencer-owned transport atomics the audio-take flow reads (from `Host`).
#[derive(Clone, Default)]
pub struct RecordTransport {
    /// Odd = recording window open; the capture writer splits takes on it.
    pub take_gate: Arc<AtomicU32>,
    /// Playhead tick where the current take began.
    pub roll_start_tick: Arc<AtomicU32>,
    /// Stopped / CountIn / Rolling.
    pub transport_state: Arc<AtomicU8>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Tab {
    Tracks,
    Sequencer,
    PianoRoll,
    Mixer,
    Browser,
    Effects,
    Arrange,
    Viz,
    Code,
}

impl Tab {
    pub fn label(&self) -> &'static str {
        match self {
            Tab::Tracks    => "1 Tracks",
            Tab::Sequencer => "2 Sequencer",
            Tab::PianoRoll => "3 Piano Roll",
            Tab::Mixer     => "4 Mixer",
            Tab::Browser   => "5 Browser",
            Tab::Effects   => "6 FX",
            Tab::Arrange   => "7 Arrange",
            Tab::Viz       => "8 Viz",
            Tab::Code      => "9 Code",
        }
    }
    pub fn all() -> [Tab; 9] {
        [Tab::Tracks, Tab::Sequencer, Tab::PianoRoll, Tab::Mixer, Tab::Browser, Tab::Effects, Tab::Arrange, Tab::Viz, Tab::Code]
    }
}

pub struct App {
    pub session: Option<daw_io::session::LiveSession>,
    pub export_control: Option<std::sync::Arc<daw_core::render_control::RenderControl>>,
    export_result: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    pub active_tab:    Tab,
    pub project:       Project,
    pub project_path:  Option<std::path::PathBuf>,
    pub file_revision: Option<String>,
    pub saved_hash: String,
    pub is_playing:    bool,
    pub seq_tx:        Sender<SequencerCommand>,
    pub should_quit:   bool,
    pub pending_quit:  bool,
    /// The last key was a Ctrl+Q whose save failed; the next one may discard.
    pub quit_save_failed: bool,
    pub active_track:  usize,
    pub seq_row:       usize,
    pub seq_col:       usize,
    pub seq_pat:       usize,   // which of the active track's patterns is being edited
    pub pr_pitch:      u8,
    pub pr_tick:       u32,
    pub mixer_track:   usize,
    pub browser_left:  usize,
    pub browser_right: usize,
    pub rename_mode:   bool,
    pub rename_buf:    String,
    pub is_recording:  bool,
    /// Audio-take recording (same capture subsystem as the GUI): the input
    /// stream is open only while a take is recording or finishing.
    pub rec_transport: RecordTransport,
    pub recording:     RecordingController,
    capture_slot:      CaptureSlot,
    /// A take was open at punch-out; keep the input until it arrives.
    pub rec_awaiting_final: bool,
    pub rec_status:    String,
    pub effects_param: usize,
    pub mod_sel:        usize,
    pub live_play:      bool,
    pub dialog_mode:    DialogMode,
    pub dialog_buf:     String,
    pub dialog_status:  String,
    pub waveform_cache: HashMap<String, Vec<f32>>,
    pub arr_track:      usize,
    pub arr_bar:        usize,
    pub midi_ev_rx:     crossbeam_channel::Receiver<MidiEvent>,
    pub midi_channel:   Arc<AtomicU8>,
    pub midi_device:    Option<String>,
    pub midi_map:       Arc<MidiMap>,
    pub midi_last_cc:   Option<(u8, u8)>,
    // Piano-roll real-time MIDI recording
    pub playback_tick:        Arc<AtomicU32>,
    pub pr_midi_record:       bool,
    pub midi_pass: Option<daw_io::midi::MidiPass>,
    // Armed mixer volume-fader automation pass recorder (K3)
    pub volume_auto_recorder: daw_core::sequencer::VolumeAutomationRecorder,
    // Hardware MIDI CC positions (0-127), initialised to midpoint
    pub knob_values:          HashMap<KnobParam, u8>,
    pub fader_values:         HashMap<FaderParam, u8>,
    // Visualization — shared with audio thread
    pub vis_buf:              Arc<Mutex<OutputHistory>>,
    pub vis_snapshot:         Vec<f32>,
    // JAM mode — hot-reload the project file when it changes on disk
    // (lets Claude / an external editor re-pattern the music while it plays).
    pub jam_mode:             bool,
    pub project_mtime:        Option<std::time::SystemTime>,
    pub last_reload_check:    std::time::Instant,
    pub jam_status:           String,
    // Live-code (mini-notation) REPL pane
    pub repl_target:          usize,                    // track index the buffer targets
    pub repl_bufs:            HashMap<String, String>,  // track id → mini-notation buffer
    pub repl_status:          String,
    // D2: explicit local edit generation & idle draw/copy gating
    pub local_edit_generation: u64,
    pub ui_dirty:              bool,
    pub last_animation_draw:   std::time::Instant,
    pub vis_copies:            u64,
    pub ui_paints:             u64,
}

/// File modification time, or `None` if it can't be read.
fn file_mtime(path: &std::path::Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

impl App {
    pub fn new(
        project: Project,
        project_path: Option<std::path::PathBuf>,
        seq_tx: Sender<SequencerCommand>,
        rec_transport: RecordTransport,
        midi_ev_rx: crossbeam_channel::Receiver<MidiEvent>,
        midi_channel: Arc<AtomicU8>,
        midi_device: Option<String>,
        midi_map: Arc<MidiMap>,
        playback_tick: Arc<AtomicU32>,
        vis_buf: Arc<Mutex<OutputHistory>>,
    ) -> Self {
        let file_revision = project_path.as_ref().and_then(|path| daw_core::project::format::load_versioned(path).ok().map(|(disk, revision)| {
            if daw_core::project::format::project_revision(&disk).ok() == daw_core::project::format::project_revision(&project).ok() { revision } else { "stale-loaded-project".into() }
        }));
        let saved_hash = daw_core::project::format::project_revision(&project).unwrap_or_default();
        let recording = RecordingController::new(
            seq_tx.clone(),
            Arc::clone(&rec_transport.take_gate),
            Arc::clone(&rec_transport.roll_start_tick),
            Arc::clone(&rec_transport.transport_state),
            Arc::new(AtomicU32::new(44_100)),
            None,
        );
        App {
            session: None,
            export_control: None,
            export_result: Default::default(),
            active_tab: Tab::Tracks,
            project,
            project_path,
            file_revision,
            saved_hash,
            is_playing: false,
            seq_tx,
            should_quit: false,
            pending_quit: false,
            quit_save_failed: false,
            active_track: 0,
            seq_row: 0,
            seq_col: 0,
            seq_pat: 0,
            pr_pitch: 60,
            pr_tick: 0,
            mixer_track: 0,
            browser_left: 0,
            browser_right: 0,
            rename_mode: false,
            rename_buf: String::new(),
            is_recording: false,
            rec_transport,
            recording,
            capture_slot: CaptureSlot::new(),
            rec_awaiting_final: false,
            rec_status: String::new(),
            effects_param: 0,
            mod_sel: 0,
            live_play: false,
            dialog_mode: DialogMode::None,
            dialog_buf: String::new(),
            dialog_status: String::new(),
            waveform_cache: HashMap::new(),
            arr_track: 0,
            arr_bar:   0,
            midi_ev_rx,
            midi_channel,
            midi_device,
            midi_map,
            midi_last_cc: None,
            playback_tick,
            pr_midi_record:      false,
            midi_pass: None,
            volume_auto_recorder: daw_core::sequencer::VolumeAutomationRecorder::new(),
            knob_values:         HashMap::new(),
            fader_values:        HashMap::new(),
            vis_buf,
            vis_snapshot:        Vec::new(),
            jam_mode:            false,
            project_mtime:       None,
            last_reload_check:   std::time::Instant::now(),
            jam_status:          String::new(),
            repl_target:         0,
            repl_bufs:           HashMap::new(),
            repl_status:         String::new(),
            local_edit_generation: 0,
            ui_dirty:            true,
            last_animation_draw: std::time::Instant::now(),
            vis_copies:          0,
            ui_paints:           0,
        }
    }

    /// Record that a local input/mutation may have changed `self.project`.
    pub fn mark_local_edit(&mut self) {
        self.local_edit_generation = self.local_edit_generation.wrapping_add(1);
        self.ui_dirty = true;
    }

    /// Record that visible UI state changed (resize, tab switch, status, remote sync).
    pub fn mark_ui_dirty(&mut self) {
        self.ui_dirty = true;
    }

    /// Gate idle waveform copies and terminal redraws on active tab, changes,
    /// and a 33 ms animation deadline while playing/recording.
    pub fn prepare_frame(&mut self, now: std::time::Instant) -> bool {
        let animating = self.is_playing || self.is_recording || self.rec_awaiting_final;
        let animation_due = animating
            && now.saturating_duration_since(self.last_animation_draw)
                >= std::time::Duration::from_millis(33);
        if !self.ui_dirty && !animation_due {
            return false;
        }
        if self.active_tab == Tab::Viz && (animating || self.ui_dirty) {
            if let Ok(buf) = self.vis_buf.try_lock() {
                self.vis_snapshot.clear();
                self.vis_snapshot.extend(buf.recent_mono(4096));
                self.vis_copies += 1;
            }
        }
        self.ui_dirty = false;
        if animation_due || animating {
            self.last_animation_draw = now;
        }
        self.ui_paints += 1;
        true
    }

    pub fn toggle_metronome(&mut self) {
        self.project.project.metronome = !self.project.project.metronome;
        self.send(SequencerCommand::SetMetronome(self.project.project.metronome));
    }

    pub fn active_track_id(&self) -> Option<&str> {
        self.project.tracks.get(self.active_track).map(|t| t.id.as_str())
    }

    pub fn send(&self, cmd: SequencerCommand) {
        if let Some(session) = &self.session {
            let command = match &cmd {
                SequencerCommand::Play => Some(daw_core::session::Command::Play),
                SequencerCommand::Pause => Some(daw_core::session::Command::Pause),
                SequencerCommand::Seek(tick) => Some(daw_core::session::Command::Seek { tick: *tick }),
                _ => None,
            };
            if let Some(command) = command {
                if let Err(e) = session.transport(command) { eprintln!("session transport: {e}"); }
                return;
            }
        }
        if let Some(session) = &self.session {
            if daw_io::session::is_project_edit(&cmd) {
                if let Err(e) = session.submit(&self.project) { eprintln!("session edit: {e}"); }
                return;
            }
        }
        let _ = self.seq_tx.try_send(cmd);
    }

    pub fn toggle_play(&mut self) {
        if self.is_playing {
            if self.pr_midi_record { self.toggle_pr_midi_record(); }
            self.is_playing = false;
            self.send(SequencerCommand::Pause);
        } else {
            self.is_playing = true;
            self.send(SequencerCommand::Play);
        }
    }

    fn active_recording(&self) -> &RecordingController {
        self.session
            .as_ref()
            .map(|s| s.recording())
            .unwrap_or(&self.recording)
    }

    /// Ctrl+R: record an audio take on the active audio track, or punch out.
    /// The transport rolls (after the configured count-in when stopped) and
    /// each take lands as an audio clip at its start tick — the same capture
    /// flow as the GUI. Finished takes are placed by `poll_recording`.
    pub fn toggle_recording(&mut self) {
        if self.is_recording {
            self.is_recording = false;
            let rec = self.active_recording().clone();
            let waiting = rec.stop_take(true);
            self.rec_awaiting_final = waiting;
            if !waiting {
                self.capture_slot.release_keeping_status(&rec);
            }
            self.rec_status = rec.status().status;
            return;
        }
        let Some(track) = self.project.tracks.get(self.active_track) else { return };
        if track.track_type != TrackType::Audio {
            return; // only audio tracks record audio takes
        }
        let track_id = track.id.clone();
        let cfg = daw_io::config::UserConfig::load();
        let rec = self.active_recording().clone();
        if let Err(e) = self.capture_slot.arm(&rec, &cfg) {
            self.rec_status = format!("input unavailable: {e}");
            return;
        }
        rec.set_latency_trim_ms(cfg.latency_trim_ms);
        let bars = if self.is_playing { 0 } else { cfg.count_in_bars };
        let res = if let Some(session) = &self.session {
            session.start_recording_on_track(&track_id, bars)
        } else {
            let base = self.project_path.as_deref().and_then(std::path::Path::parent);
            rec.start_take(&track_id, bars, base)
        };
        if let Err(e) = res {
            self.rec_status = e.to_string();
            return;
        }
        self.is_playing = true;
        self.is_recording = true;
        self.rec_status = rec.status().status;
    }

    /// Close the input stream and reset the take flow.
    #[allow(dead_code)]
    fn release_input(&mut self) {
        let rec = self.active_recording().clone();
        self.capture_slot.disarm(&rec);
        self.rec_awaiting_final = false;
    }

    /// Per frame: latch the roll tick and place finished takes as clips.
    pub fn poll_recording(&mut self) {
        if let Some(session) = self.session.clone() {
            let rec = session.recording();
            let (notices, needs_release) = rec.drain_notices();
            for notice in notices {
                self.ui_dirty = true;
                self.rec_status = notice.status;
                if let Some((track_id, path)) = notice.saved_clip {
                    self.cache_waveform(&track_id, &path);
                }
            }
            if needs_release {
                self.capture_slot.release_keeping_status(rec);
                self.rec_awaiting_final = false;
            }
            return;
        }
        let rec = self.recording.clone();
        let (outcomes, needs_release) = rec.poll_standalone(
            self.project.project.bpm,
            &self.project.tempo_changes,
            &self.project.tracks,
            None,
            true,
        );
        for outcome in outcomes {
            self.ui_dirty = true;
            match outcome {
                TakeOutcome::Rolled { .. } => {
                    self.rec_status = "recording…".into();
                }
                TakeOutcome::Failed { message } => {
                    self.rec_status = message;
                }
                TakeOutcome::TooShort { .. } => {
                    self.rec_status = "take too short — discarded".into();
                }
                TakeOutcome::TrackMissing { path } => {
                    self.rec_status = format!("take kept on disk (its track was removed): {}", path.display());
                }
                TakeOutcome::SavedClip {
                    track_id,
                    path,
                    start_sec,
                    offset_sec,
                    len_sec,
                    silence_clip_index,
                    dropped_frames,
                    ..
                } => {
                    self.project.audio_clips.push(daw_core::project::AudioClip {
                        track: track_id.clone(), path: path.clone(), start_sec, offset_sec, len_sec, gain: 1.0,
                        ..Default::default()
                    });
                    // Loop passes stack: silence the previous pass (kept for comping).
                    if let Some(prev) = silence_clip_index {
                        self.project.set_audio_clip_gain(prev, 0.0);
                    }
                    self.recording.record_last_clip(self.project.audio_clips.len() - 1);
                    self.cache_waveform(&track_id, &path);
                    self.mark_local_edit();
                    self.send(SequencerCommand::UpdateLive(self.project.clone()));
                    self.rec_status = if dropped_frames > 0 {
                        format!("take saved: {path} ({dropped_frames} input frames dropped)")
                    } else {
                        format!("take saved: {path}")
                    };
                }
                TakeOutcome::Finished => {}
            }
        }
        if needs_release {
            self.capture_slot.release_keeping_status(&rec);
            self.rec_awaiting_final = false;
        }
    }

    pub fn transpose(&mut self, semitones: i32) {
        for pattern in &mut self.project.patterns {
            if let daw_core::project::Pattern::PianoRoll(pr) = pattern {
                for note in &mut pr.notes {
                    note.pitch = ((note.pitch as i32 + semitones).clamp(0, 127)) as u8;
                }
            }
        }
        const KEYS: [&str; 12] = ["C","C#","D","D#","E","F","F#","G","G#","A","A#","B"];
        let idx = KEYS.iter().position(|&k| k == self.project.project.key.as_str()).unwrap_or(0);
        self.project.project.key = KEYS[((idx as i32 + semitones).rem_euclid(12)) as usize].to_string();
        self.send(SequencerCommand::UpdateLive(self.project.clone()));
    }

    pub fn live_play_note(&mut self, pitch: u8) {
        let Some(track) = self.project.tracks.get(self.active_track) else { return };
        if track.track_type == TrackType::Audio { return; }

        let track_id = track.id.clone();
        let bpm = self.project.project.bpm;
        let dur_ms = ((60000.0 / bpm / 4.0) as u64).max(80); // ~16th note

        self.send(SequencerCommand::PreviewNote { track_id: track_id.clone(), pitch, velocity: 90 });

        // Schedule NoteOff from a lightweight background thread (minimal stack)
        let tx = self.seq_tx.clone();
        let tid = track_id.clone();
        let _ = std::thread::Builder::new()
            .stack_size(32 * 1024)
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(dur_ms));
                let _ = tx.try_send(SequencerCommand::PreviewNoteOff { track_id: tid, pitch });
            });

        if self.active_tab == Tab::PianoRoll {
            self.midi_step_record(pitch, 90);
        }
    }

    pub fn cache_waveform(&mut self, track_id: &str, path: &str) {
        if path.is_empty() { return; }
        if let Ok((left, _right)) = daw_core::audio::load_wav_stereo(
            std::path::Path::new(path), 0
        ) {
            self.waveform_cache.insert(track_id.to_string(), left);
        }
    }

    pub fn refresh_all_waveforms(&mut self) {
        let runtime = self.session.as_ref().map(|s| s.runtime_project(&self.project)).unwrap_or_else(|| self.project.clone());
        let pairs: Vec<(String, String)> = runtime.tracks.iter()
            .filter_map(|t| {
                if let Instrument::AudioFile { path } = &t.instrument {
                    if !path.is_empty() { return Some((t.id.clone(), path.clone())); }
                }
                None
            })
            .collect();
        for (id, path) in pairs {
            self.cache_waveform(&id, &path);
        }
    }

    pub fn adjust_swing(&mut self, delta: f32) {
        let sw = (self.project.project.swing + delta).clamp(0.0, 1.0);
        self.project.project.swing = sw;
        self.send(SequencerCommand::SetSwing(sw));
    }

    /// Compile the target track's mini-notation buffer and apply it to that
    /// track's first pattern (same id + bar count, so the arrangement keeps
    /// working), pushed live and bar-quantized via UpdateLive.
    pub fn repl_eval(&mut self) {
        let Some(track) = self.project.tracks.get(self.repl_target) else { return };
        let track_id = track.id.clone();
        let buf = self.repl_bufs.get(&track_id).cloned().unwrap_or_default();
        if buf.trim().is_empty() { self.repl_status = "empty — type some mini-notation".into(); return; }

        let spb = self.project.steps_per_bar();
        let tpb = self.project.ticks_per_bar();
        let (pid, bars) = match track.patterns.first().cloned() {
            Some(pid) => {
                let bars = self.project.patterns.iter()
                    .find(|p| p.id() == pid).map(|p| p.bars_in(spb) as u8).unwrap_or(1);
                (pid, bars.max(1))
            }
            None => (format!("live_{track_id}"), 1),
        };

        match daw_core::mini_notation::compile(&buf, &pid, "live", bars, tpb, 100) {
            Ok(pat) => {
                let n = pat.notes.len();
                let pattern = daw_core::project::Pattern::PianoRoll(pat);
                if let Some(slot) = self.project.patterns.iter_mut().find(|p| p.id() == pid) {
                    *slot = pattern;
                } else {
                    self.project.patterns.push(pattern);
                    if let Some(t) = self.project.tracks.get_mut(self.repl_target) {
                        if !t.patterns.iter().any(|x| x == &pid) { t.patterns.push(pid.clone()); }
                    }
                }
                self.repl_status = format!("✓ {n} notes → {track_id} ({bars} bar)");
                self.send(SequencerCommand::UpdateLive(self.project.clone()));
            }
            Err(e) => self.repl_status = format!("✗ {e}"),
        }
    }

    /// Cycle velocity humanization 0 → 0.25 → 0.5 → 0.75 → 1.0 → 0.
    pub fn cycle_humanize(&mut self) {
        let next = ((self.project.project.humanize * 4.0).round() as i32 + 1) % 5;
        self.project.project.humanize = next as f32 / 4.0;
        self.send(SequencerCommand::UpdateLive(self.project.clone()));
    }

    /// Returns the mixer strip index (= track index) for the active track, or
    /// `None` for audio tracks (live MIDI has nothing to play there).
    pub fn active_midi_channel(&self) -> Option<u8> {
        let track = self.project.tracks.get(self.active_track)?;
        if track.track_type == daw_core::project::TrackType::Audio {
            return None;
        }
        Some(self.active_track as u8)
    }

    pub fn handle_midi_button(&mut self, action: ButtonAction) {
        match action {
            ButtonAction::RecordToggle => self.toggle_recording(),
            ButtonAction::PlayPause    => self.toggle_play(),
            ButtonAction::Panic        => self.send(SequencerCommand::Panic),
            ButtonAction::TrackNext    => {
                if !self.project.tracks.is_empty() {
                    self.active_track = (self.active_track + 1)
                        .min(self.project.tracks.len() - 1);
                }
            }
            ButtonAction::TrackPrev => {
                self.active_track = self.active_track.saturating_sub(1);
            }
            ButtonAction::TabBrowser => {
                self.active_tab = Tab::Browser;
            }
            ButtonAction::EncoderLeft => {
                self.active_track = self.active_track.saturating_sub(1);
            }
            ButtonAction::EncoderRight => {
                if !self.project.tracks.is_empty() {
                    self.active_track = (self.active_track + 1)
                        .min(self.project.tracks.len() - 1);
                }
            }
        }
    }

    /// Writes the active track's strip index into the shared atomic so the
    /// midir callback routes live MIDI to the selected track's strip.
    pub fn sync_midi_channel(&self) {
        let pinned = self.midi_pass.as_ref().and_then(|pass|
            self.project.tracks.iter().position(|t| t.id == pass.track_id)).map(|i| i as u8);
        if let Some(ch) = pinned.or_else(|| self.active_midi_channel()) {
            self.midi_channel.store(ch, Ordering::Relaxed);
        }
    }

    /// Writes a note into the active piano-roll pattern at the current step
    /// position. Called for both keyboard live play and MIDI keyboard input.
    pub fn midi_step_record(&mut self, pitch: u8, velocity: u8) {
        let pattern_id = self.project.tracks.get(self.active_track)
            .and_then(|t| t.patterns.first())
            .cloned();
        if let Some(pid) = pattern_id {
            if let Some(pidx) = self.project.patterns.iter().position(|p| p.id() == pid) {
                if let Pattern::PianoRoll(pr) = &mut self.project.patterns[pidx] {
                    let tick = self.pr_tick;
                    if !pr.notes.iter().any(|n| n.pitch == pitch && n.tick == tick) {
                        pr.notes.push(Note { pitch, tick, duration: 120, vel: velocity });
                        pr.notes.sort_by_key(|n| (n.tick, n.pitch));
                    }
                    self.pr_tick += 120;
                    self.send(SequencerCommand::UpdateLive(self.project.clone()));
                }
            }
        }
    }

    // ── Real-time MIDI recording into piano roll ──────────────────────────────

    pub fn toggle_pr_midi_record(&mut self) {
        let tick = self.playback_tick.load(Ordering::Relaxed);
        if let Some(pass) = self.midi_pass.take() {
            self.pr_midi_record = false;
            self.sync_midi_channel();
            if let Err(err) = pass.finish(&mut self.project, tick) {
                self.dialog_status = err;
                return;
            }
            self.send(SequencerCommand::UpdateLive(self.project.clone()));
        } else if self.is_playing {
            if let Some(track) = self.project.tracks.get(self.active_track) {
                self.midi_pass = track.patterns.first().and_then(|pid|
                    daw_io::midi::MidiPass::start(&self.project, &track.id, pid, tick));
                self.pr_midi_record = self.midi_pass.is_some();
                self.sync_midi_channel();
            }
        }
    }

    pub fn record_midi_event(&mut self, event: &daw_io::midi::MidiEvent) {
        if let Some(pass) = &mut self.midi_pass {
            if pass.record(&mut self.project, event) {
                self.send(SequencerCommand::UpdateLive(self.project.clone()));
            }
        }
    }

    pub fn apply_effects(&self) {
        if let Some(track) = self.project.tracks.get(self.active_track) {
            self.send(SequencerCommand::SetTrackEffects {
                track_id: track.id.clone(),
                effects:  track.effects.clone(),
            });
        }
    }

    /// Called when a hardware knob CC arrives (from MIDI input or keyboard).
    /// Updates the stored position and syncs overlapping EffectChain fields for display.
    pub fn on_knob_cc(&mut self, knob: KnobParam, value: u8) {
        self.knob_values.insert(knob, value);
        let v = value as f32 / 127.0;
        if let Some(track) = self.project.tracks.get_mut(self.active_track) {
            match knob {
                KnobParam::Cutoff    => { track.effects.cutoff    = v; }
                KnobParam::Resonance => { track.effects.resonance = v; }
                KnobParam::Chorus    => { track.effects.chorus    = v; }
                KnobParam::LfoAmt    => { track.effects.lfo_depth = v; }
                _ => {}
            }
        }
    }

    /// Called when a hardware fader CC arrives (from MIDI input or keyboard).
    /// Updates the stored position; Volume fader also updates track.volume.
    pub fn on_fader_cc(&mut self, fader: FaderParam, value: u8) {
        self.fader_values.insert(fader, value);
        if fader == FaderParam::Volume {
            let v = value as f32 / 127.0;
            if let Some(track) = self.project.tracks.get_mut(self.active_track) {
                track.volume = v;
                let (id, vol) = (track.id.clone(), track.volume);
                if self.volume_auto_recorder.is_active() && self.volume_auto_recorder.is_armed(&id) {
                    let tick = self.playback_tick.load(Ordering::Relaxed);
                    self.volume_auto_recorder.record_fader(&id, tick, vol);
                }
                self.send(SequencerCommand::SetTrackVolume { track_id: id, volume: vol });
            }
        }
    }

    pub fn is_dirty(&self) -> bool {
        daw_core::project::format::project_revision(&self.project).ok().as_deref()
            != Some(self.saved_hash.as_str())
    }

    pub fn cancel_dialog(&mut self) {
        self.dialog_mode = DialogMode::None;
        self.dialog_buf.clear();
        self.pending_quit = false;
    }

    /// Attempt to quit cleanly: clean projects exit immediately, dirty named
    /// projects save once (staying open with the error on failure), and dirty
    /// untitled projects open Save As while remembering the pending quit.
    pub fn request_quit(&mut self) {
        if !self.is_dirty() {
            self.pending_quit = false;
            self.should_quit = true;
            return;
        }
        if self.project_path.is_some() {
            self.pending_quit = false;
            match self.save() {
                Ok(()) => {
                    self.dialog_status = "Saved.".into();
                    self.should_quit = true;
                }
                Err(e) => {
                    self.should_quit = false;
                    self.dialog_status = format!(
                        "Save error: {e} (Ctrl+Q again: save as a new file, Ctrl+D: quit without saving)"
                    );
                    self.quit_save_failed = true;
                }
            }
        } else {
            self.ask_where_to_save_before_quitting();
        }
    }

    /// Open Save As and quit once it succeeds.
    pub fn ask_where_to_save_before_quitting(&mut self) {
        self.pending_quit = true;
        self.should_quit = false;
        self.dialog_buf = "project.daw.json".into();
        self.dialog_mode = DialogMode::SaveAs;
    }

    /// Explicitly discard unsaved local edits and exit without saving.
    pub fn discard_and_quit(&mut self) {
        self.pending_quit = false;
        self.dialog_mode = DialogMode::None;
        self.dialog_buf.clear();
        self.should_quit = true;
    }

    /// Save to current path, or open Save-As dialog if none is set.
    pub fn save_or_prompt(&mut self) {
        self.pending_quit = false;
        if self.project_path.is_some() {
            if let Err(e) = self.save() {
                self.dialog_status = format!("Save error: {e}");
            } else {
                self.dialog_status = "Saved.".into();
            }
        } else {
            self.dialog_buf = "project.daw.json".into();
            self.dialog_mode = DialogMode::SaveAs;
        }
    }

    /// Toggle JAM mode. When enabled, the app watches the project file and
    /// hot-reloads it whenever it changes on disk — so Claude (or any editor)
    /// can re-pattern the music while it keeps playing.
    pub fn toggle_jam(&mut self) {
        self.jam_mode = !self.jam_mode;
        if self.jam_mode {
            // Arm from the current file state so we only react to later edits.
            self.project_mtime = self.project_path.as_ref().and_then(|p| file_mtime(p));
            self.last_reload_check = std::time::Instant::now();
            self.jam_status = "JAM armed — edit the .daw.json to re-pattern live".into();
        } else {
            self.jam_status = "JAM off".into();
        }
    }

    fn reconcile_track_index(
        tracks: &[daw_core::project::Track],
        prev_id: Option<&str>,
        current: usize,
    ) -> usize {
        if let Some(id) = prev_id {
            if let Some(pos) = tracks.iter().position(|t| t.id == id) {
                return pos;
            }
        }
        current.min(tracks.len().saturating_sub(1))
    }

    /// Poll the project file (throttled) and hot-reload on external change.
    /// Called from the event loop. Uses `UpdateLive`, so the playhead keeps
    /// running and the swap lands on the next bar. Returns `true` when visible
    /// UI state changed.
    pub fn poll_hot_reload(&mut self) -> bool {
        let mut changed = false;
        if let Some(message) = self.export_result.lock().ok().and_then(|mut r| r.take()) {
            self.export_control = None;
            self.dialog_status = message;
            changed = true;
        }
        if let Some(session) = &self.session {
            let prev_active = self.project.tracks.get(self.active_track).map(|t| t.id.clone());
            let prev_mixer = self.project.tracks.get(self.mixer_track).map(|t| t.id.clone());
            let prev_arr = self.project.tracks.get(self.arr_track).map(|t| t.id.clone());
            match session.sync_with_generation(&mut self.project, self.local_edit_generation) {
                Ok(true) => {
                    self.active_track = Self::reconcile_track_index(
                        &self.project.tracks,
                        prev_active.as_deref(),
                        self.active_track,
                    );
                    self.mixer_track = Self::reconcile_track_index(
                        &self.project.tracks,
                        prev_mixer.as_deref(),
                        self.mixer_track,
                    );
                    self.arr_track = Self::reconcile_track_index(
                        &self.project.tracks,
                        prev_arr.as_deref(),
                        self.arr_track,
                    );
                    if let Some(t) = self.project.tracks.get(self.active_track) {
                        self.seq_pat = self.seq_pat.min(t.patterns.len().saturating_sub(1));
                    } else {
                        self.seq_pat = 0;
                    }
                    changed = true;
                }
                Ok(false) => {}
                Err(e) => {
                    let msg = e.to_string();
                    if self.jam_status != msg {
                        self.jam_status = msg;
                        changed = true;
                    }
                }
            }
            let status = session.status();
            if self.is_playing != status.playing {
                self.is_playing = status.playing;
                changed = true;
            }
            if status.engine_status.starts_with("failed")
                || status.engine_status.starts_with("unavailable")
                || status.engine_status.starts_with("overloaded")
            {
                if self.jam_status != status.engine_status {
                    self.jam_status = status.engine_status;
                    changed = true;
                }
            } else if self.jam_status.starts_with("failed")
                || self.jam_status.starts_with("unavailable")
                || self.jam_status.starts_with("overloaded")
            {
                self.jam_status.clear();
                changed = true;
            }
        }
        if !self.jam_mode {
            if changed { self.ui_dirty = true; }
            return changed;
        }
        if self.last_reload_check.elapsed() < std::time::Duration::from_millis(300) {
            if changed { self.ui_dirty = true; }
            return changed;
        }
        self.last_reload_check = std::time::Instant::now();

        let Some(path) = self.project_path.clone() else {
            if changed { self.ui_dirty = true; }
            return changed;
        };
        let Some(mtime) = file_mtime(&path) else {
            if changed { self.ui_dirty = true; }
            return changed;
        };
        if Some(mtime) == self.project_mtime {
            if changed { self.ui_dirty = true; }
            return changed;
        }

        // File changed externally. Skip self-writes published via `session.SaveProject`.
        if let Some(session) = &self.session {
            let disk_hash = daw_core::project::format::revision(&path).ok().flatten();
            if disk_hash.is_some() && disk_hash == session.expected_disk_hash() {
                self.file_revision = disk_hash;
                self.project_mtime = Some(mtime);
                if let Ok((disk_proj, _)) = daw_core::project::format::load_versioned(&path) {
                    if daw_core::project::format::project_revision(&disk_proj).ok()
                        == daw_core::project::format::project_revision(&self.project).ok()
                    {
                        self.saved_hash = daw_core::project::format::project_revision(&self.project).unwrap_or_default();
                    }
                }
                if changed {
                    self.ui_dirty = true;
                }
                return changed;
            }
        }
        // It may be mid-write (partial/invalid JSON);
        // on parse error we leave state untouched and retry on the next poll.
        if self.is_dirty() {
            let msg = "JAM conflict: local edits retained; save as a new file before loading external changes";
            if self.jam_status != msg {
                self.jam_status = msg.into();
                changed = true;
            }
            return changed;
        }
        match daw_core::project::format::load_versioned(&path) {
            Ok((proj, revision)) => {
                let prev_active = self.project.tracks.get(self.active_track).map(|t| t.id.clone());
                let prev_mixer = self.project.tracks.get(self.mixer_track).map(|t| t.id.clone());
                let prev_arr = self.project.tracks.get(self.arr_track).map(|t| t.id.clone());
                if let Some(session) = &self.session {
                    session.set_expected_disk_hash(Some(revision.clone()));
                }
                self.file_revision = Some(revision);
                self.saved_hash = daw_core::project::format::project_revision(&proj).unwrap_or_default();
                self.project = proj;
                self.active_track = Self::reconcile_track_index(&self.project.tracks, prev_active.as_deref(), self.active_track);
                self.mixer_track = Self::reconcile_track_index(&self.project.tracks, prev_mixer.as_deref(), self.mixer_track);
                self.arr_track = Self::reconcile_track_index(&self.project.tracks, prev_arr.as_deref(), self.arr_track);
                self.project_mtime = Some(mtime);
                // Live update keeps the playhead so the groove continues.
                self.send(SequencerCommand::UpdateLive(self.project.clone()));
                let n = self.project.tracks.len();
                self.jam_status = format!("⟳ reloaded ({n} tracks)");
                changed = true;
            }
            Err(_) => { /* partial write — try again next tick */ }
        }
        if changed {
            self.ui_dirty = true;
        }
        changed
    }

    pub fn save(&mut self) -> anyhow::Result<()> {
        let path = self.project_path.clone()
            .ok_or_else(|| anyhow::anyhow!("no project path set"))?;
        let persisted = self.session.as_ref().filter(|s| Some(s.project_directory().as_path()) != path.parent()).map(|s| s.runtime_project(&self.project)).unwrap_or_else(|| self.project.clone());
        let revision = daw_core::project::format::save_if_unchanged(&persisted, &path, self.file_revision.as_deref())?;
        if let Some(session) = &self.session {
            session.set_expected_disk_hash(Some(revision.clone()));
        }
        self.file_revision = Some(revision);
        self.saved_hash = daw_core::project::format::project_revision(&self.project)?;
        // Remember our own write so JAM mode doesn't reload it as an external change.
        self.project_mtime = file_mtime(&path);
        Ok(())
    }

    /// A plain file name typed into a dialog goes into the song's folder.
    fn typed_path(&self, name: String) -> std::path::PathBuf {
        match &self.session {
            Some(session) => session.project_directory().join(name),
            None => name.into(),
        }
    }

    pub fn confirm_save_as(&mut self) {
        let raw = self.dialog_buf.trim().to_string();
        let path = if raw.ends_with(".daw.json") || raw.ends_with(".json") {
            self.typed_path(raw)
        } else {
            self.typed_path(format!("{raw}.daw.json"))
        };
        let path = match daw_core::project::format::absolute(&path) {
            Ok(path) => path,
            Err(e) => {
                self.dialog_status = format!("Save error: {e}");
                self.cancel_dialog();
                return;
            }
        };
        let project = self.session.as_ref().map(|s| s.runtime_project(&self.project)).unwrap_or_else(|| self.project.clone());
        match daw_core::project::format::save_if_unchanged(&project, &path, None) {
            Ok(revision)  => {
                if let Some(session) = &self.session {
                    if let Err(e) = session.adopt_saved_copy(&project, &path) {
                        self.dialog_status = format!("copy saved to {}; session conflict: {e}", path.display());
                        self.cancel_dialog();
                        return;
                    }
                }
                self.project = project;
                self.file_revision = Some(revision);
                self.saved_hash = daw_core::project::format::project_revision(&self.project).unwrap_or_default();
                self.project_path  = Some(path.clone());
                self.project_mtime = file_mtime(&path);
                self.dialog_status = format!("Saved → {}", path.display());
                let finish_quit = std::mem::take(&mut self.pending_quit);
                self.dialog_mode = DialogMode::None;
                self.dialog_buf.clear();
                if finish_quit {
                    self.should_quit = true;
                }
            }
            Err(e) => {
                self.dialog_status = format!("Save error: {e}");
                self.cancel_dialog();
            }
        }
    }

    pub fn arr_place(&mut self) {
        if self.project.tracks.is_empty() { return; }
        let bar = self.arr_bar as u32;
        let Some(t) = self.project.tracks.get(self.arr_track) else { return };
        let track_id = t.id.clone();
        let track_patterns = t.patterns.clone();
        if track_patterns.is_empty() { return; }

        // Find what pattern is currently at this bar (if any)
        let existing_pat = self.project.arrangement.iter()
            .find(|s| s.track == track_id && s.bar == bar)
            .map(|s| s.pattern.clone());

        // Remove any slots for this track that overlap the target bar
        let patterns = &self.project.patterns;
        let track_id_ref = &track_id;
        self.project.arrangement.retain(|s| {
            if &s.track != track_id_ref { return true; }
            let pat_bars = patterns.iter().find(|p| p.id() == s.pattern)
                .map(|p| p.bars())
                .unwrap_or(1);
            !(s.bar <= bar && bar < s.bar + pat_bars)
        });

        // Cycle to the next pattern in this track's list
        let next_pat = if let Some(cur) = existing_pat {
            let idx = track_patterns.iter().position(|p| p == &cur).unwrap_or(0);
            let next_idx = (idx + 1) % track_patterns.len();
            if next_idx == 0 && track_patterns.len() == 1 {
                return; // only one pattern — second Enter removes, so just stop here
            }
            track_patterns[next_idx].clone()
        } else {
            track_patterns[0].clone()
        };

        self.project.arrangement.push(ArrangementSlot {
            track:   track_id,
            pattern: next_pat,
            bar,
            offset_ticks: 0,
            len_bars: None,
            gain: 1.0,
        });
        self.send(SequencerCommand::UpdateLive(self.project.clone()));
    }

    pub fn arr_remove(&mut self) {
        if self.project.tracks.is_empty() { return; }
        let bar = self.arr_bar as u32;
        let Some(t) = self.project.tracks.get(self.arr_track) else { return };
        let track_id = t.id.clone();
        let patterns = &self.project.patterns;
        let tid      = &track_id;
        self.project.arrangement.retain(|s| {
            if &s.track != tid { return true; }
            let pat_bars = patterns.iter().find(|p| p.id() == s.pattern)
                .map(|p| p.bars())
                .unwrap_or(1);
            !(s.bar <= bar && bar < s.bar + pat_bars)
        });
        self.send(SequencerCommand::UpdateLive(self.project.clone()));
    }

    pub fn confirm_export_wav(&mut self) {
        let raw = self.dialog_buf.trim().to_string();
        let format = if std::path::Path::new(&raw).extension().is_some_and(|e| e.eq_ignore_ascii_case("mp3")) {
            daw_core::audio::ExportFormat::Mp3
        } else {
            daw_core::audio::ExportFormat::Wav
        };
        let path = if format == daw_core::audio::ExportFormat::Mp3 || raw.to_ascii_lowercase().ends_with(".wav") {
            self.typed_path(raw)
        } else {
            self.typed_path(format!("{raw}.wav"))
        };
        let sf2 = daw_io::config::UserConfig::load().soundfont();
        if self.export_control.is_some() { return; }
        let project = self.session.as_ref().map(|s| s.runtime_project(&self.project)).unwrap_or_else(|| self.project.clone());
        let control = std::sync::Arc::new(daw_core::render_control::RenderControl::default());
        self.export_control = Some(control.clone());
        let result = self.export_result.clone();
        self.dialog_status = format!("Exporting → {}… (Ctrl+E cancels)", path.display());
        std::thread::spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> anyhow::Result<()> {
                format.check_available()?;
                let (samples, sr) = daw_core::audio::export::render_range_samples(&project, &sf2, true, None, &control)?;
                control.check()?;
                format.write(&path, &samples, sr, &control)
            }));
            let message = match outcome {
                Ok(Ok(())) => format!("Exported → {}", path.display()),
                Ok(Err(e)) => format!("Export error: {e}"),
                Err(_) => "Export worker panicked".into(),
            };
            if let Ok(mut slot) = result.lock() { *slot = Some(message); }
        });
        self.dialog_mode = DialogMode::None;
        self.dialog_buf.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::midi_map::MidiMap;
    use daw_core::project::{EffectChain, Instrument, Project, Track, TrackType};
    use std::sync::{Arc, atomic::{AtomicU8, AtomicU32}};

    fn make_app(tracks: Vec<Track>) -> App {
        let (seq_tx, _) = crossbeam_channel::unbounded();
        let (_, midi_rx) = crossbeam_channel::unbounded();
        let mut project = Project::default_project();
        project.tracks = tracks;
        App::new(
            project,
            None,
            seq_tx,
            RecordTransport::default(),
            midi_rx,
            Arc::new(AtomicU8::new(0)),
            None,
            Arc::new(MidiMap::default()),
            Arc::new(AtomicU32::new(0)),
            Default::default(),
        )
    }

    #[test]
    fn audio_take_flow_without_a_device() {
        use daw_core::audio::input::{RecordPhase, TRANSPORT_ROLLING};
        let mut app = make_app(Project::default_project().tracks);
        // Default tracks are drums/bass: Ctrl+R records audio only on audio tracks.
        app.toggle_recording();
        assert!(!app.is_recording && !app.recording.is_armed());

        // The roll latches the take's start tick once the transport rolls.
        app.recording.begin_for_test(None);
        app.rec_transport.roll_start_tick.store(480, Ordering::Release);
        app.rec_transport.transport_state.store(TRANSPORT_ROLLING, Ordering::Release);
        app.poll_recording();
        let st = app.recording.status();
        assert_eq!((st.phase, st.roll_tick), (RecordPhase::Recording, 480));

        // Punch-out during the count-in (no take open) releases the input now.
        app.recording.begin_for_test(None);
        app.is_recording = true;
        app.rec_transport.take_gate.store(0, Ordering::Release);
        app.toggle_recording();
        assert!(!app.is_recording && !app.rec_awaiting_final && !app.recording.is_armed());
        assert_eq!(app.recording.status().phase, RecordPhase::Idle);
    }

    fn melodic_track(id: &str) -> Track {
        Track {
            id: id.into(), name: id.into(),
            track_type: TrackType::Melodic,
            instrument: Instrument::Soundfont { preset: 0, bank: 0, soundfont: None },
            volume: 1.0, pan: 0.0, muted: false,
            patterns: vec![],
            effects: EffectChain::default(),
            comments: Vec::new(),
            volume_automation: Vec::new(),
            modulators: Vec::new(),
            clap_fx: Vec::new(),
            tuning_cents: 0.0,
            pitch_bend_range_semitones: 2,
            freeze: None,
            sidechain_source: None,
            input: None,
        }
    }

    fn drum_track(id: &str) -> Track {
        Track {
            id: id.into(), name: id.into(),
            track_type: TrackType::Drum,
            instrument: Instrument::Soundfont { preset: 0, bank: 0, soundfont: None },
            volume: 1.0, pan: 0.0, muted: false,
            patterns: vec![],
            effects: EffectChain::default(),
            comments: Vec::new(),
            volume_automation: Vec::new(),
            modulators: Vec::new(),
            clap_fx: Vec::new(),
            tuning_cents: 0.0,
            pitch_bend_range_semitones: 2,
            freeze: None,
            sidechain_source: None,
            input: None,
        }
    }

    fn audio_track(id: &str) -> Track {
        Track {
            id: id.into(), name: id.into(),
            track_type: TrackType::Audio,
            instrument: Instrument::AudioFile { path: String::new() },
            volume: 1.0, pan: 0.0, muted: false,
            patterns: vec![],
            effects: EffectChain::default(),
            comments: Vec::new(),
            volume_automation: Vec::new(),
            modulators: Vec::new(),
            clap_fx: Vec::new(),
            tuning_cents: 0.0,
            pitch_bend_range_semitones: 2,
            freeze: None,
            sidechain_source: None,
            input: None,
        }
    }

    #[test]
    fn first_melodic_track_is_channel_0() {
        let mut app = make_app(vec![melodic_track("t1")]);
        app.active_track = 0;
        assert_eq!(app.active_midi_channel(), Some(0));
    }

    #[test]
    fn jam_hot_reload_applies_external_edits() {
        use std::time::{Duration, Instant};
        let path = std::env::temp_dir()
            .join(format!("jam_test_{}_{:?}.daw.json", std::process::id(), std::thread::current().id()));

        let mut app = make_app(vec![melodic_track("t1")]);
        app.project_path = Some(path.clone());

        app.toggle_jam();
        assert!(app.jam_mode);

        // Simulate an external editor (e.g. Claude) re-patterning the file.
        let mut edited = Project::default_project();
        edited.project.bpm = 142.0;
        edited.tracks.clear();
        edited.arrangement.clear();
        daw_core::project::format::save(&edited, &path).unwrap();

        // Force the poll to run and to see the file as "changed".
        app.last_reload_check = Instant::now() - Duration::from_secs(1);
        app.project_mtime = None;
        app.poll_hot_reload();

        assert_eq!(app.project.project.bpm, 142.0, "bpm not hot-reloaded");
        assert_eq!(app.project.tracks.len(), 0, "tracks not hot-reloaded");
        assert!(app.jam_status.contains("reloaded"));

        std::fs::remove_file(&path).ok();
    }

    #[cfg(unix)]
    #[test]
    fn jam_hot_reload_updates_session_expected_disk_hash() {
        use std::time::{Duration, Instant};
        let dir = std::env::temp_dir().join(format!(
            "daw_tui_jam_hash_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("jam_hash.daw.json");
        let socket = dir.join("jam_hash.sock");

        let mut initial = Project::default_project();
        initial.tracks = vec![melodic_track("t1")];
        initial.patterns.clear();
        initial.arrangement.clear();
        daw_core::project::format::save(&initial, &path).unwrap();
        let initial_rev = daw_core::project::format::revision(&path).unwrap().unwrap();

        let (live, _rx) =
            daw_io::session::LiveSession::start_headless(initial.clone(), Some(&path), socket)
                .unwrap();
        assert_eq!(live.expected_disk_hash().as_deref(), Some(initial_rev.as_str()));

        let mut app = make_app(vec![melodic_track("t1")]);
        app.project = initial.clone();
        app.project_path = Some(path.clone());
        app.session = Some(live.clone());
        app.file_revision = Some(initial_rev);
        app.saved_hash = daw_core::project::format::project_revision(&initial).unwrap();
        app.toggle_jam();

        // Simulate an external write to disk.
        let mut edited = initial;
        edited.project.bpm = 138.0;
        daw_core::project::format::save(&edited, &path).unwrap();
        let ext_rev = daw_core::project::format::revision(&path).unwrap().unwrap();

        app.last_reload_check = Instant::now() - Duration::from_secs(1);
        app.project_mtime = None;
        app.poll_hot_reload();

        assert_eq!(app.project.project.bpm, 138.0);
        assert_eq!(
            live.expected_disk_hash().as_deref(),
            Some(ext_rev.as_str()),
            "TUI JAM reload must sync session expected_disk_hash"
        );
        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repl_eval_compiles_mini_notation_into_a_pattern() {
        let mut app = make_app(vec![melodic_track("t1")]);
        app.repl_target = 0;
        app.repl_bufs.insert("t1".into(), "c4 e4 g4".into());
        app.repl_eval();

        assert!(app.repl_status.starts_with('✓'), "status: {}", app.repl_status);
        let track = &app.project.tracks[0];
        assert_eq!(track.patterns.len(), 1);
        let pid = track.patterns[0].clone();
        let pat = app.project.patterns.iter().find(|p| p.id() == pid).unwrap();
        match pat {
            daw_core::project::Pattern::PianoRoll(pr) => {
                assert_eq!(pr.notes.len(), 3);
                assert_eq!(pr.notes[0].pitch, 60); // c4
                assert_eq!(pr.notes[2].pitch, 67); // g4
            }
            _ => panic!("expected a piano-roll pattern"),
        }
    }

    #[test]
    fn jam_off_does_not_reload() {
        let mut app = make_app(vec![melodic_track("t1")]);
        // jam_mode defaults off; poll should be a no-op even with a stale check time
        app.last_reload_check = std::time::Instant::now() - std::time::Duration::from_secs(1);
        app.poll_hot_reload();
        assert_eq!(app.project.tracks.len(), 1);
    }

    #[test]
    fn drum_track_routes_to_its_strip() {
        let mut app = make_app(vec![drum_track("d1")]);
        app.active_track = 0;
        assert_eq!(app.active_midi_channel(), Some(0)); // strip = track index
    }

    #[test]
    fn audio_track_returns_none() {
        let mut app = make_app(vec![audio_track("a1")]);
        app.active_track = 0;
        assert_eq!(app.active_midi_channel(), None);
    }

    #[test]
    fn strip_routing_is_track_index_audio_none() {
        let mut app = make_app(vec![
            melodic_track("t0"),
            audio_track("a0"),
            melodic_track("t1"),
            drum_track("d0"),
        ]);
        app.active_track = 0; assert_eq!(app.active_midi_channel(), Some(0));
        app.active_track = 1; assert_eq!(app.active_midi_channel(), None); // audio
        app.active_track = 2; assert_eq!(app.active_midi_channel(), Some(2));
        app.active_track = 3; assert_eq!(app.active_midi_channel(), Some(3));
    }

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "daw_tui_{label}_{}_{n}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn key(code: crossterm::event::KeyCode, modifiers: crossterm::event::KeyModifiers) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(code, modifiers)
    }

    fn ctrl_key(c: char) -> crossterm::event::KeyEvent {
        key(crossterm::event::KeyCode::Char(c), crossterm::event::KeyModifiers::CONTROL)
    }

    fn ctrl_shift_key(c: char) -> crossterm::event::KeyEvent {
        key(
            crossterm::event::KeyCode::Char(c),
            crossterm::event::KeyModifiers::CONTROL | crossterm::event::KeyModifiers::SHIFT,
        )
    }

    fn make_named_app(path: &std::path::Path) -> App {
        let mut app = make_app(Project::default_project().tracks);
        daw_core::project::format::save(&app.project, path).unwrap();
        let (loaded, revision) = daw_core::project::format::load_versioned(path).unwrap();
        app.saved_hash = daw_core::project::format::project_revision(&loaded).unwrap();
        app.project = loaded;
        app.project_path = Some(path.to_path_buf());
        app.file_revision = Some(revision);
        app
    }

    #[test]
    fn ctrl_q_on_externally_modified_named_file_stays_open_and_preserves_disk() {
        let dir = TempDir::new("a1_conflict");
        let path = dir.path().join("song.daw.json");
        let mut app = make_named_app(&path);

        // Make a local edit.
        app.project.project.bpm = 133.0;

        // Simulate an external edit to the same file on disk.
        let mut external = daw_core::project::format::load(&path).unwrap();
        external.project.bpm = 99.0;
        daw_core::project::format::save(&external, &path).unwrap();
        let external_bytes = std::fs::read(&path).unwrap();

        // Ctrl+Q must not quit or overwrite the external file.
        crate::event::handle_key(&mut app, ctrl_key('q'));
        assert!(!app.should_quit, "app should remain open on save conflict");
        assert!(!app.pending_quit);
        assert_eq!(app.dialog_mode, DialogMode::None, "user should be able to keep editing");
        assert_eq!(app.project.project.bpm, 133.0, "local project edits must remain intact");
        assert!(app.dialog_status.contains("Save error"), "status: {}", app.dialog_status);
        assert_eq!(std::fs::read(&path).unwrap(), external_bytes, "external bytes must be unchanged");

        // User can keep editing after the failed quit (e.g. bump BPM via '+').
        crate::event::handle_key(
            &mut app,
            key(crossterm::event::KeyCode::Char('+'), crossterm::event::KeyModifiers::NONE),
        );
        assert_eq!(app.project.project.bpm, 134.0);

        // Retry via Ctrl+S still fails safely and leaves external bytes intact.
        crate::event::handle_key(&mut app, ctrl_key('s'));
        assert!(!app.should_quit);
        assert!(app.dialog_status.contains("Save error"));
        assert_eq!(std::fs::read(&path).unwrap(), external_bytes);

        // Save As to a new path succeeds without quitting, keeping external file intact.
        let copy_path = dir.path().join("song-local.daw.json");
        crate::event::handle_key(&mut app, ctrl_shift_key('S'));
        assert_eq!(app.dialog_mode, DialogMode::SaveAs);
        assert!(!app.pending_quit);
        app.dialog_buf = copy_path.to_string_lossy().into_owned();
        crate::event::handle_key(
            &mut app,
            key(crossterm::event::KeyCode::Enter, crossterm::event::KeyModifiers::NONE),
        );
        assert!(!app.should_quit, "Ctrl+Shift+S Save As must not quit");
        assert!(!app.is_dirty());
        assert_eq!(daw_core::project::format::load(&copy_path).unwrap().project.bpm, 134.0);
        assert_eq!(std::fs::read(&path).unwrap(), external_bytes);

        // Now Ctrl+Q quits cleanly.
        crate::event::handle_key(&mut app, ctrl_key('q'));
        assert!(app.should_quit);
    }

    #[test]
    fn ctrl_q_conflict_allows_explicit_discard_without_overwriting_disk() {
        let dir = TempDir::new("a1_discard");
        let path = dir.path().join("song.daw.json");
        let mut app = make_named_app(&path);
        app.project.project.bpm = 140.0;

        let mut external = daw_core::project::format::load(&path).unwrap();
        external.project.bpm = 88.0;
        daw_core::project::format::save(&external, &path).unwrap();
        let external_bytes = std::fs::read(&path).unwrap();

        crate::event::handle_key(&mut app, ctrl_key('q'));
        assert!(!app.should_quit);
        assert_eq!(std::fs::read(&path).unwrap(), external_bytes);

        crate::event::handle_key(&mut app, ctrl_shift_key('Q'));
        assert!(app.should_quit, "explicit discard must set should_quit");
        assert_eq!(std::fs::read(&path).unwrap(), external_bytes, "discard must not write to disk");
    }

    #[test]
    fn ctrl_q_on_dirty_untitled_song_opens_save_as_and_cancel_clears_pending_quit() {
        let dir = TempDir::new("a1_untitled_esc");
        let mut app = make_app(Project::default_project().tracks);
        app.project.project.bpm = 128.0;

        crate::event::handle_key(&mut app, ctrl_key('q'));
        assert!(!app.should_quit, "dirty untitled song must not quit before saving");
        assert!(app.pending_quit);
        assert_eq!(app.dialog_mode, DialogMode::SaveAs, "must open Save As dialog");

        // Esc cancels the Save As dialog and clears pending_quit.
        crate::event::handle_key(
            &mut app,
            key(crossterm::event::KeyCode::Esc, crossterm::event::KeyModifiers::NONE),
        );
        assert!(!app.should_quit);
        assert!(!app.pending_quit);
        assert_eq!(app.dialog_mode, DialogMode::None);
        assert_eq!(app.project.project.bpm, 128.0);

        // Subsequent Ctrl+S opens Save As and saves without quitting.
        crate::event::handle_key(&mut app, ctrl_key('s'));
        assert_eq!(app.dialog_mode, DialogMode::SaveAs);
        assert!(!app.pending_quit);
        let target = dir.path().join("saved-via-ctrl-s.daw.json");
        app.dialog_buf = target.to_string_lossy().into_owned();
        crate::event::handle_key(
            &mut app,
            key(crossterm::event::KeyCode::Enter, crossterm::event::KeyModifiers::NONE),
        );
        assert!(!app.should_quit, "Ctrl+S after cancelled quit must not exit");
        assert!(!app.is_dirty());
        assert_eq!(daw_core::project::format::load(&target).unwrap().project.bpm, 128.0);
    }

    #[test]
    fn ctrl_q_on_dirty_untitled_handles_save_failure_and_retry() {
        let dir = TempDir::new("a1_untitled_retry");
        let existing = dir.path().join("occupied.daw.json");
        let mut external = Project::default_project();
        external.project.bpm = 95.0;
        daw_core::project::format::save(&external, &existing).unwrap();
        let existing_bytes = std::fs::read(&existing).unwrap();

        let mut app = make_app(Project::default_project().tracks);
        app.project.project.bpm = 131.0;

        // First attempt targets an already-existing file → fails safely.
        crate::event::handle_key(&mut app, ctrl_key('q'));
        assert!(app.pending_quit);
        assert_eq!(app.dialog_mode, DialogMode::SaveAs);
        app.dialog_buf = existing.to_string_lossy().into_owned();
        crate::event::handle_key(
            &mut app,
            key(crossterm::event::KeyCode::Enter, crossterm::event::KeyModifiers::NONE),
        );
        assert!(!app.should_quit, "failed Save As must not quit");
        assert!(!app.pending_quit, "failed Save As must clear pending_quit");
        assert_eq!(app.dialog_mode, DialogMode::None);
        assert!(app.dialog_status.contains("Save error"), "status: {}", app.dialog_status);
        assert_eq!(std::fs::read(&existing).unwrap(), existing_bytes);
        assert_eq!(app.project.project.bpm, 131.0);

        // Second attempt targets a missing parent dir → fails safely and closes dialog.
        crate::event::handle_key(&mut app, ctrl_key('q'));
        assert!(app.pending_quit);
        app.dialog_buf = dir.path().join("no-such-dir/song.daw.json").to_string_lossy().into_owned();
        crate::event::handle_key(
            &mut app,
            key(crossterm::event::KeyCode::Enter, crossterm::event::KeyModifiers::NONE),
        );
        assert!(!app.should_quit);
        assert!(!app.pending_quit);
        assert_eq!(app.dialog_mode, DialogMode::None);
        assert!(app.dialog_status.contains("Save error"));

        // Retry with a fresh path → saves once and quits.
        let fresh = dir.path().join("fresh.daw.json");
        crate::event::handle_key(&mut app, ctrl_key('q'));
        assert!(app.pending_quit);
        app.dialog_buf = fresh.to_string_lossy().into_owned();
        crate::event::handle_key(
            &mut app,
            key(crossterm::event::KeyCode::Enter, crossterm::event::KeyModifiers::NONE),
        );
        assert!(app.should_quit, "successful Save As for pending quit must exit");
        assert!(!app.pending_quit);
        assert!(!app.is_dirty());
        assert_eq!(daw_core::project::format::load(&fresh).unwrap().project.bpm, 131.0);
        assert_eq!(std::fs::read(&existing).unwrap(), existing_bytes);
    }

    #[cfg(unix)]
    #[test]
    fn a_plain_file_name_goes_beside_the_song() {
        let dir = TempDir::new("typed_name");
        let song = dir.path().join("song.daw.json");
        let mut app = make_named_app(&song);
        let (live, _rx) = daw_io::session::LiveSession::start_headless(
            app.project.clone(), Some(&song), dir.path().join("tui.sock"),
        ).unwrap();
        app.session = Some(live);
        assert_eq!(app.typed_path("mix.wav".into()), dir.path().join("mix.wav"));
        assert_eq!(app.typed_path("/other/mix.wav".into()), std::path::Path::new("/other/mix.wav"));
        app.dialog_buf = "second".into();
        app.confirm_save_as();
        assert!(dir.path().join("second.daw.json").is_file(), "{}", app.dialog_status);
    }

    #[test]
    fn ctrl_q_untitled_save_as_can_explicitly_discard() {
        let mut app = make_app(Project::default_project().tracks);
        app.project.project.bpm = 145.0;

        crate::event::handle_key(&mut app, ctrl_key('q'));
        assert_eq!(app.dialog_mode, DialogMode::SaveAs);
        assert!(app.pending_quit);

        crate::event::handle_key(&mut app, ctrl_shift_key('Q'));
        assert!(app.should_quit);
        assert!(!app.pending_quit);
        assert_eq!(app.dialog_mode, DialogMode::None);
        assert!(app.project_path.is_none());
    }

    #[test]
    fn quitting_without_saving_works_with_keys_every_terminal_sends() {
        // Most terminals send Ctrl+Shift+Q as plain Ctrl+Q; Ctrl+D always arrives.
        let mut untitled = make_app(Project::default_project().tracks);
        untitled.project.project.bpm = 145.0;
        crate::event::handle_key(&mut untitled, ctrl_key('q'));
        crate::event::handle_key(&mut untitled, ctrl_key('d'));
        assert!(untitled.should_quit && untitled.project_path.is_none());

        // After a save conflict: Ctrl+D leaves, a second Ctrl+Q saves elsewhere.
        for second in ['d', 'q'] {
            let dir = TempDir::new(&format!("quit_{second}"));
            let path = dir.path().join("song.daw.json");
            let mut app = make_named_app(&path);
            app.project.project.bpm = 140.0;
            let mut external = daw_core::project::format::load(&path).unwrap();
            external.project.bpm = 88.0;
            daw_core::project::format::save(&external, &path).unwrap();
            let bytes = std::fs::read(&path).unwrap();
            let tracks = app.project.tracks.len();
            crate::event::handle_key(&mut app, ctrl_key('q'));
            assert!(!app.should_quit);
            crate::event::handle_key(&mut app, ctrl_key(second));
            assert_eq!((app.should_quit, app.dialog_mode == DialogMode::SaveAs), (second == 'd', second == 'q'));
            assert_eq!(app.project.tracks.len(), tracks);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn ctrl_q_clean_quit_and_dirty_named_save_once() {
        // Clean untitled song quits immediately without prompting.
        let mut clean_untitled = make_app(Project::default_project().tracks);
        crate::event::handle_key(&mut clean_untitled, ctrl_key('q'));
        assert!(clean_untitled.should_quit);
        assert_eq!(clean_untitled.dialog_mode, DialogMode::None);

        // Clean named song quits without touching externally modified bytes.
        let dir = TempDir::new("a1_clean_and_save_once");
        let clean_path = dir.path().join("clean.daw.json");
        let mut clean_named = make_named_app(&clean_path);
        let mut external = daw_core::project::format::load(&clean_path).unwrap();
        external.project.bpm = 77.0;
        daw_core::project::format::save(&external, &clean_path).unwrap();
        let external_bytes = std::fs::read(&clean_path).unwrap();
        crate::event::handle_key(&mut clean_named, ctrl_key('q'));
        assert!(clean_named.should_quit);
        assert_eq!(std::fs::read(&clean_path).unwrap(), external_bytes);

        // Dirty named song saves once and quits.
        let dirty_path = dir.path().join("dirty.daw.json");
        let mut dirty_named = make_named_app(&dirty_path);
        let original_bytes = std::fs::read(&dirty_path).unwrap();
        dirty_named.project.project.bpm = 136.0;
        crate::event::handle_key(&mut dirty_named, ctrl_key('q'));
        assert!(dirty_named.should_quit);
        assert!(!dirty_named.is_dirty());
        assert_eq!(daw_core::project::format::load(&dirty_path).unwrap().project.bpm, 136.0);
        // Exactly one save means the .bak holds the original pre-edit bytes (a second save
        // would overwrite .bak with the already-updated 136 BPM file).
        let bak_path = dir.path().join("dirty.daw.json.bak");
        assert_eq!(std::fs::read(&bak_path).unwrap(), original_bytes);
    }

    #[test]
    fn poll_recording_surfaces_failure_clears_wait_and_preserves_previous_pass() {
        use daw_core::audio::input::{
            CaptureFailureStage, CaptureStream, InputChannels, RecordPhase, TakeEvent, TakeFailure,
            TakeResult,
        };
        let dir = TempDir::new("a2_tui_poll");
        let p1 = dir.path().join("take-p1.wav");
        let p2_partial = dir.path().join("take-p2.wav");
        let p3 = dir.path().join("take-p3.wav");
        std::fs::write(&p2_partial, b"partial-audio-data").unwrap();

        let mut app = make_app(vec![audio_track("a1")]);
        let (capture, take_tx) = CaptureStream::synthetic(48_000, InputChannels::Mono(0));
        capture.shared.session_active.store(true, Ordering::Release);
        app.capture_slot.attach_synthetic(&app.recording, capture);
        app.recording.set_track_and_auto_release_for_test(Some("a1".into()), true);
        app.recording.set_take_active_for_test(true);
        app.is_recording = true;
        app.recording.begin_for_test(Some(0));

        // Pass 1 succeeds and lands on the timeline at unity gain.
        take_tx
            .send(TakeEvent::Saved(TakeResult {
                path: p1.clone(),
                duration_sec: 2.0,
                dropped_frames: 0,
                start_tick: 0,
            }))
            .unwrap();
        app.poll_recording();
        assert_eq!(app.project.audio_clips.len(), 1);
        assert_eq!(app.project.audio_clips[0].gain, 1.0);
        assert_eq!(app.recording.status().pass, 1);

        // Pass 2 fails mid-write: partial data stays on disk and OFF the timeline,
        // pass 1 is NOT silenced, and capture remains open for pass 3.
        take_tx
            .send(TakeEvent::Failed(TakeFailure {
                path: p2_partial.clone(),
                stage: CaptureFailureStage::Write,
                message: "disk full".into(),
                frames_written: 128,
            }))
            .unwrap();
        app.poll_recording();
        assert_eq!(app.project.audio_clips.len(), 1, "failed pass must stay off timeline");
        assert_eq!(app.project.audio_clips[0].gain, 1.0, "previous pass must not be silenced on error");
        assert_eq!(app.recording.status().pass, 1);
        assert!(p2_partial.exists(), "recoverable partial file must stay on disk");
        assert!(app.rec_status.contains("capture failed (write"), "status: {}", app.rec_status);
        assert!(app.recording.is_armed(), "loop recording stays open after a pass error");

        // Pass 3 succeeds: lands on the timeline and now silences pass 1.
        take_tx
            .send(TakeEvent::Saved(TakeResult {
                path: p3.clone(),
                duration_sec: 2.0,
                dropped_frames: 0,
                start_tick: 0,
            }))
            .unwrap();
        app.poll_recording();
        assert_eq!(app.project.audio_clips.len(), 2);
        assert_eq!(app.project.audio_clips[0].gain, 0.0);
        assert_eq!(app.project.audio_clips[1].gain, 1.0);

        // Punch out with a failing final take: clears waiting state and releases capture.
        app.is_recording = false;
        app.recording.set_take_active_for_test(false);
        app.recording.set_take_finishing_for_test(true);
        app.rec_awaiting_final = true;
        take_tx
            .send(TakeEvent::Failed(TakeFailure {
                path: p2_partial.clone(),
                stage: CaptureFailureStage::Finalize,
                message: "flush failed".into(),
                frames_written: 64,
            }))
            .unwrap();
        app.recording.set_session_active_for_test(false);
        app.poll_recording();
        assert!(!app.rec_awaiting_final, "waiting state must clear after failed final take");
        assert!(!app.recording.is_armed(), "input stream must be released");
        assert_eq!(app.recording.status().phase, RecordPhase::Idle);
        assert_eq!(app.project.audio_clips.len(), 2);
        assert_eq!(app.project.audio_clips[1].gain, 1.0, "last good pass stays audible");
        assert!(app.rec_status.contains("capture failed (finalize"), "status: {}", app.rec_status);
    }

    #[cfg(unix)]
    #[test]
    fn poll_hot_reload_skips_inspect_and_hashes_when_idle_tracks_status_and_preserves_selection() {
        let dir = TempDir::new("d1_d2_idle");
        let socket = dir.path().join("tui.sock");
        let mut proj = Project::default_project();
        let t3 = proj.add_track(TrackType::Melodic); // t1, t2, t3
        let (live, _rx) = daw_io::session::LiveSession::start_headless(
            proj.clone(),
            None,
            socket.clone(),
        )
        .unwrap();

        let mut app = make_app(proj.tracks.clone());
        app.project = proj;
        app.session = Some(live.clone());
        app.active_track = 2; // t3
        app.mixer_track = 2;  // t3
        app.arr_track = 2;    // t3

        // Initial poll + initial paint.
        app.poll_hot_reload();
        let now = std::time::Instant::now();
        assert!(app.prepare_frame(now));
        let initial_inspects = live.inspect_count();
        let initial_hashes = live.hash_count();
        assert_eq!(initial_inspects, 0, "no full Inspect on unchanged init poll");
        assert_eq!(app.vis_copies, 0, "no waveform copy on Tracks tab");
        assert_eq!(app.ui_paints, 1);

        // 1,000 unchanged polls while stopped: 0 full Inspects, 0 full hashes, 0 waveform copies, 0 extra paints.
        for _ in 0..1000 {
            assert!(!app.poll_hot_reload());
            assert!(!app.prepare_frame(now));
        }
        assert_eq!(live.inspect_count(), initial_inspects, "0 full Inspects across 1000 idle polls");
        assert_eq!(live.hash_count(), initial_hashes, "0 full hashes across 1000 idle polls");
        assert_eq!(app.vis_copies, 0);
        assert_eq!(app.ui_paints, 1);

        // Play, pause, engine error and recovery reflected without any full Inspect.
        live.set_headless_runtime_state(true, None);
        assert!(app.poll_hot_reload());
        assert!(app.is_playing);
        assert_eq!(live.inspect_count(), 0);
        live.set_headless_runtime_state(false, Some("audio stream lost".into()));
        assert!(app.poll_hot_reload());
        assert!(!app.is_playing);
        assert!(app.jam_status.contains("audio stream lost"));
        live.set_headless_runtime_state(false, None);
        assert!(app.poll_hot_reload());
        assert!(app.jam_status.is_empty(), "error clears on recovery: {}", app.jam_status);
        assert_eq!(live.inspect_count(), 0);

        // Remote agent removes t1 (before selected t3): t3 stays selected by ID, and redraws while stopped!
        let rm = daw_io::session::call(
            &socket,
            &daw_core::session::Request {
                version: daw_core::session::PROTOCOL_VERSION,
                operation_id: "remote-rm-t1".into(),
                expected_revision: Some(0),
                expected_document_generation: Some(1),
                command: daw_core::session::Command::Batch {
                    label: "rm t1".into(),
                    edits: vec![daw_core::session::Edit::RemoveTrack { id: "t1".into() }],
                },
            },
        )
        .unwrap();
        assert!(rm.error.is_none());
        assert!(app.poll_hot_reload(), "remote edit must mark UI dirty while stopped");
        assert_eq!(app.active_track_id(), Some(t3.as_str()), "selection preserved by ID");
        assert_eq!(app.active_track, 1);
        assert_eq!(app.mixer_track, 1);
        assert_eq!(app.arr_track, 1);
        assert!(app.prepare_frame(now), "external edit triggers redraw while stopped");
        assert_eq!(app.ui_paints, 2);

        // Remote agent removes the selected track t3 itself -> safely clamps to surviving track (t2).
        let rm_sel = daw_io::session::call(
            &socket,
            &daw_core::session::Request {
                version: daw_core::session::PROTOCOL_VERSION,
                operation_id: "remote-rm-t3".into(),
                expected_revision: Some(1),
                expected_document_generation: Some(1),
                command: daw_core::session::Command::Batch {
                    label: "rm t3".into(),
                    edits: vec![daw_core::session::Edit::RemoveTrack { id: t3 }],
                },
            },
        )
        .unwrap();
        assert!(rm_sel.error.is_none());
        assert!(app.poll_hot_reload());
        assert_eq!(app.active_track, 0);
        assert_eq!(app.active_track_id(), Some("t2"));
        assert!(app.prepare_frame(now));

        // Terminal resize while stopped triggers a redraw without hashing or waveform copy.
        let hashes_before_resize = live.hash_count();
        app.mark_ui_dirty();
        assert!(app.prepare_frame(now));
        assert_eq!(live.hash_count(), hashes_before_resize);
        assert_eq!(app.vis_copies, 0);

        // Switching to Tab::Viz copies waveform once; while playing, 33 ms deadline gates animations.
        app.active_tab = Tab::Viz;
        app.mark_ui_dirty();
        assert!(app.prepare_frame(now));
        assert_eq!(app.vis_copies, 1);
        app.is_playing = true;
        assert!(!app.prepare_frame(now + std::time::Duration::from_millis(10)));
        assert!(app.prepare_frame(now + std::time::Duration::from_millis(40)));
        assert_eq!(app.vis_copies, 2);

        // Local edit bumps generation -> next poll hashes once and publishes to session.
        let hashes_before_edit = live.hash_count();
        app.project.project.bpm = 135.0;
        app.mark_local_edit();
        app.poll_hot_reload();
        assert_eq!(live.hash_count(), hashes_before_edit + 1);
        assert_eq!(live.inspect().unwrap().project.project.bpm, 135.0);
    }
}
