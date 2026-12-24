use super::*;

#[cfg(test)]
pub(super) fn playhead_time(tick: u32, bpm: f64) -> String {
    playhead_time_with_map(tick, bpm, &[])
}

pub(super) fn playhead_time_with_map(
    tick: u32,
    bpm: f64,
    tempo_changes: &[daw_core::project::TempoPoint],
) -> String {
    let seconds = daw_core::musical_time::tick_to_seconds(bpm, tempo_changes, tick);
    let millis = (seconds * 1000.).round() as u64;
    let hours = millis / 3_600_000;
    let minutes = millis / 60_000 % 60;
    let seconds = millis / 1000 % 60;
    let millis = millis % 1000;
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{seconds:02}.{millis:03}")
    } else {
        format!("{minutes:02}:{seconds:02}.{millis:03}")
    }
}

impl DawView {
    pub(super) fn toggle_play(&mut self) {
        self.playing = !self.playing;
        // Pausing while armed ends the take (a frozen playhead can't record).
        if !self.playing && self.midi_recording {
            self.end_midi_record();
        }
        // Pausing also punches out an active audio take.
        if !self.playing {
            use daw_core::audio::input::RecordPhase;
            let rec = self.host.recording.status();
            if rec.take_active || matches!(rec.phase, RecordPhase::AwaitingRoll | RecordPhase::Recording) {
                self.stop_audio_take();
            }
        }
        let cmd = if self.playing {
            SequencerCommand::Play
        } else {
            SequencerCommand::Pause
        };
        if let Some(session) = &self.host.session {
            if let Err(e) = session.transport(if self.playing { daw_core::session::Command::Play } else { daw_core::session::Command::Pause }) {
                self.playing = session.playing();
                self.st.set_status(e.to_string());
            }
        } else { let _ = self.send_command(cmd); }
    }

    pub(super) fn project_name(&self) -> SharedString {
        SharedString::from(self.st.project.project.name.clone())
    }

    /// True stop: pause and return the playhead to the start.
    pub(super) fn stop(&mut self) {
        self.cancel_mix_gesture();
        if self.midi_recording {
            self.end_midi_record();
        }
        {
            use daw_core::audio::input::RecordPhase;
            let rec = self.host.recording.status();
            if rec.take_active {
                self.stop_audio_take();
            } else if !rec.take_finishing {
                match rec.phase {
                    RecordPhase::AwaitingRoll | RecordPhase::Recording => self.stop_audio_take(),
                    // Stop while armed-but-idle disarms (closes the input stream).
                    RecordPhase::Armed => {
                        self.host.disarm_input();
                        self.armed_track = None;
                        self.armed_input = None;
                        self.st.set_status("record disarmed");
                    }
                    RecordPhase::Idle => {}
                }
            }
        }
        self.playing = false;
        if let Some(session) = &self.host.session {
            if let Err(e) = session.transport(daw_core::session::Command::Stop) { self.st.set_status(e.to_string()); }
        } else {
            let _ = self.send_command(SequencerCommand::Pause);
            let _ = self.send_command(SequencerCommand::Seek(0));
        }
    }

    /// The open piano-roll pattern as `(index in project.patterns, length in ticks)`,
    /// or `None` when no piano-roll pattern is open (e.g. a Step pattern is selected).
    pub(super) fn open_pr_pattern(&self) -> Option<(usize, u32)> {
        let pid = self.st.selected_pattern_id()?;
        let idx = self.st.project.patterns.iter().position(|p| p.id() == pid)?;
        match &self.st.project.patterns[idx] {
            daw_core::project::Pattern::PianoRoll(pr) => Some((idx, pr.ticks_per_bar * pr.bars as u32)),
            _ => None,
        }
    }

    /// Finish the pinned pass, including expression and release events.
    pub(super) fn end_midi_record(&mut self) {
        if !self.midi_recording { return; }
        self.midi_recording = false;
        let ph = self.st.playhead();
        if let Some(pass) = self.midi_pass.take() {
            let result = pass.finish(&mut self.st.project, ph);
            self.sync_midi_strip();
            if let Err(err) = result {
                self.st.set_status(err);
                return;
            }
            self.push_live();
        }
        self.st.set_status("recording stopped");
    }

    /// Toggle real-time MIDI recording into the open piano-roll pattern. Arming
    /// auto-starts the transport and clears the pattern (replace mode).
    pub(super) fn toggle_midi_record(&mut self) {
        if self.midi_recording {
            self.end_midi_record();
            return;
        }
        let Some((idx, _len)) = self.open_pr_pattern() else {
            self.st.set_status("open a piano-roll pattern to record");
            return;
        };
        if !self.playing {
            if let Some(session) = &self.host.session {
                if let Err(e) = session.transport(daw_core::session::Command::Play) {
                    self.st.set_status(e.to_string());
                    return;
                }
            } else {
                let _ = self.send_command(SequencerCommand::Play);
            }
            self.playing = true;
        }
        let Some(pass) = daw_io::midi::MidiPass::start(
            &self.st.project, self.st.selected_track.as_deref().unwrap_or_default(),
            self.st.project.patterns[idx].id(), self.st.playhead(),
        ) else {
            self.st.set_status("select a track with a playable MIDI pattern");
            return;
        };
        self.midi_pass = Some(pass);
        self.sync_midi_strip();
        self.undo.record("record MIDI", &self.st.project);
        let lr = self.st.project.loop_region.clone();
        if !lr.enabled {
            // Replace mode (legacy). With the loop region enabled we overdub:
            // each pass's notes layer into the pattern, nothing is cleared.
            if let daw_core::project::Pattern::PianoRoll(pr) = &mut self.st.project.patterns[idx] {
                pr.notes.clear();
                pr.cc_events.clear();
                pr.pitch_bends.clear();
            }
        }
        self.push_live();
        self.piano_step_input = None;
        self.midi_recording = true;
        self.st.set_status("recording MIDI…");
    }

    /// Point live MIDI input at the selected track's mixer strip (the shared
    /// atomic carries a strip index = track index). Keep the previous musical
    /// track by ID when an audio track is selected or tracks move.
    pub(super) fn sync_midi_strip(&mut self) {
        use daw_core::{audio::MAX_STRIPS, project::TrackType};
        let playable = self.st.project.tracks.iter().take(MAX_STRIPS).enumerate()
            .filter(|(_, track)| track.track_type != TrackType::Audio);
        let target_id = self.midi_pass.as_ref().map(|p| &p.track_id).or(self.st.selected_track.as_ref());
        let target = playable.clone().find(|(_, track)| Some(&track.id) == target_id)
            .or_else(|| playable.clone().find(|(_, track)| Some(&track.id) == self.midi_track.as_ref()))
            .or_else(|| playable.into_iter().next());
        self.midi_track = target.map(|(_, track)| track.id.clone());
        // MAX_STRIPS is outside the mixer and distinct from the utility strip.
        self.host.midi_channel.store(target.map_or(MAX_STRIPS, |(index, _)| index) as u8, Ordering::Relaxed);
    }

    pub(super) fn selected_track_is_audio(&self) -> bool {
        self.st
            .selected_track
            .as_deref()
            .and_then(|id| self.st.project.tracks.iter().find(|t| t.id == id))
            .map(|t| t.track_type == daw_core::project::TrackType::Audio)
            .unwrap_or(false)
    }

    /// Rec pill: audio track → audio take flow; otherwise the MIDI-record flow.
    pub(super) fn toggle_record(&mut self) {
        if self.midi_recording { self.end_midi_record(); return; }
        use daw_core::audio::input::RecordPhase;
        let rec = self.host.recording.status();
        if rec.take_active { self.stop_audio_take(); return; }
        if rec.take_finishing { self.st.set_status("finishing take…"); return; }
        if !self.selected_track_is_audio() {
            self.toggle_midi_record();
            return;
        }
        match rec.phase {
            RecordPhase::Idle => self.arm_audio_record(),
            RecordPhase::Armed => self.start_audio_take(),
            RecordPhase::AwaitingRoll | RecordPhase::Recording => self.stop_audio_take(),
        }
    }

    /// First Rec press on an audio track: open the input stream, meter live.
    pub(super) fn arm_audio_record(&mut self) {
        let Some(track_id) = self.st.selected_track.clone() else { return };
        self.arm_audio_track(&track_id);
    }

    pub(super) fn arm_audio_track(&mut self, track_id: &str) {
        let Some(input) = self.effective_track_input(track_id) else { return };
        let mut cfg = self.config.clone();
        cfg.input_device = input.device.clone();
        cfg.input_channels = input.channels;
        match self.host.arm_input(&cfg, input.source) {
            Ok((name, guitar)) => {
                self.armed_track = Some(track_id.to_owned());
                self.armed_input = Some(input);
                self.capture_guitar = guitar;
                self.st.set_status(format!("armed: {name} · {} — Rec to start, Stop to disarm", if guitar { if cfg.guitar.ampforge_enabled { "AmpForge" } else { "amp + cabinet" } } else { "dry input" }));
            }
            Err(e) => self.st.set_status(format!("input unavailable: {e}")),
        }
    }

    /// Re-open the capture stream after a device/channel change, never mid-take.
    pub(super) fn rearm_capture_if_armed(&mut self) {
        use daw_core::audio::input::RecordPhase;
        let rec = self.host.recording.status();
        if !rec.take_active && !rec.take_finishing && rec.armed && rec.phase == RecordPhase::Armed {
            let Some(track) = self.armed_track.clone() else { return };
            let monitoring = self.track_monitoring(&track);
            self.host.disarm_input();
            self.arm_audio_track(&track);
            if monitoring && self.host.recording.is_armed() {
                self.enable_track_monitor(&track);
            }
        }
    }

    /// Second Rec press: queue the take and start the count-in (none if the
    /// transport is already rolling — punch-in).
    pub(super) fn start_audio_take(&mut self) {
        let Some(track_id) = self.st.selected_track.clone() else { return };
        // The route must belong to the track receiving this take.
        if self.armed_track.as_deref() != Some(track_id.as_str())
            || self.armed_input != self.effective_track_input(&track_id)
            || !self.host.recording.is_armed()
        {
            self.host.disarm_input();
            self.arm_audio_record();
            if self.host.recording.status().phase != daw_core::audio::input::RecordPhase::Armed { return; }
        }
        if let Some(input) = self.effective_track_input(&track_id) {
            self.capture_guitar = self.host.capture_uses_guitar(input.source);
        }
        if let Err(e) = self.sync_capture_tone() {
            self.st.set_status(format!("cannot record guitar rack: {e}"));
            return;
        }
        if self.config.guitar.ampforge_enabled {
            if let Some(plugin) = self.host.monitor.as_mut().and_then(|m| m.plugin.as_mut()) { plugin.hide_editor(); }
        }
        self.host.recording.set_latency_trim_ms(self.config.latency_trim_ms);
        let bars = if self.playing { 0 } else { self.config.count_in_bars };
        let res = if let Some(session) = &self.host.session {
            session.start_recording_on_track(&track_id, bars)
        } else {
            let base = self.st.project_path.as_deref().and_then(std::path::Path::parent);
            self.host.recording.start_take(&track_id, bars, base)
        };
        if let Err(e) = res {
            self.st.set_status(e.to_string());
            return;
        }
        self.playing = true;
        self.st.set_status(if bars > 0 {
            format!("count-in: {bars} bar(s)…")
        } else {
            "recording…".to_string()
        });
    }

    /// Punch out: finalize the take; the transport keeps rolling. The clip is
    /// committed by `RecordingController` (or placed in `poll_recording` when standalone).
    pub(super) fn stop_audio_take(&mut self) {
        self.host.recording.stop_take(false);
        self.st.set_status("finishing take…");
    }

    /// Per-frame: latch the roll tick, collect finished takes into clips.
    /// Returns true while the meter should repaint (capture stream open).
    pub(super) fn poll_recording(&mut self) -> bool {
        use daw_io::recording::TakeOutcome;
        if self.host.session.is_some() {
            let (notices, _needs_release) = self.host.recording.drain_notices();
            for notice in notices {
                self.st.set_status(notice.status);
            }
            return self.host.recording.is_armed();
        }
        let (outcomes, _needs_release) = self.host.recording.poll_standalone(
            self.st.bpm(),
            &self.st.project.tempo_changes,
            &self.st.project.tracks,
            self.st.selected_track.as_deref(),
            false,
        );
        for outcome in outcomes {
            match outcome {
                TakeOutcome::Rolled { .. } => {
                    self.st.set_status("recording…");
                }
                TakeOutcome::Failed { message } => {
                    self.st.set_status(message);
                }
                TakeOutcome::TooShort { .. } => {
                    self.st.set_status("take too short — discarded");
                }
                TakeOutcome::TrackMissing { path } => {
                    self.st.set_status(format!("take kept on disk (its track was removed): {}", path.display()));
                }
                TakeOutcome::SavedClip {
                    track_id,
                    path,
                    start_sec,
                    offset_sec,
                    len_sec,
                    silence_clip_index,
                    dropped_frames,
                    pass,
                } => {
                    if dropped_frames > 0 {
                        self.st.set_status(format!("warning: {dropped_frames} input frames dropped"));
                    }
                    // Undo removes the clip from the project; the WAV stays on disk.
                    self.undo.record("record take", &self.st.project);
                    self.st.project.audio_clips.push(daw_core::project::AudioClip {
                        track: track_id,
                        path: path.clone(),
                        start_sec,
                        offset_sec,
                        len_sec,
                        gain: 1.0,
                        ..Default::default()
                    });
                    // Loop passes stack: silence the previous pass's clip (it stays
                    // in the project for manual comping — nothing is destroyed).
                    if let Some(prev) = silence_clip_index {
                        self.st.project.set_audio_clip_gain(prev, 0.0);
                    }
                    self.host
                        .recording
                        .record_last_clip(self.st.project.audio_clips.len() - 1);
                    // (pump section 0c caches the waveform peaks for the new path)
                    self.push_live();
                    if pass > 1 {
                        self.st.set_status(format!("pass {pass} saved: {path}"));
                    } else {
                        self.st.set_status(format!("take saved: {path}"));
                    }
                }
                TakeOutcome::Finished => {}
            }
        }
        self.host.recording.is_armed()
    }

    /// A small input-level meter, shown while the capture stream is open.
    pub(super) fn input_meter(&self) -> Option<gpui::Div> {
        let theme = self.theme();
        let (peak, clipped) = self.host.recording.meter()?;
        let bars = 12usize;
        let lit = (peak.min(1.0) * bars as f32).round() as usize;
        let cells = (0..bars).map(move |i| {
            let on = i < lit;
            let color = if i >= bars - 2 { RECORD } else if i >= bars - 5 { METER_WARN } else { 0x6ee87a };
            div().w(px(4.)).h(px(12.)).rounded_sm().bg(rgb(if on { color } else { theme.panel_alt }))
        });
        Some(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(div().text_color(rgb(if clipped { RECORD } else { theme.text_dim })).child(if clipped { "CLIP" } else { "IN" }))
                .children(cells),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::playhead_time;

    #[test]
    fn playhead_time_displays_milliseconds_at_the_current_tempo() {
        assert_eq!(playhead_time(0, 92.), "00:00.000");
        assert_eq!(playhead_time(480, 92.), "00:02.609");
        assert_eq!(playhead_time(14_399, 120.), "00:59.996");
        assert_eq!(playhead_time(14_400, 120.), "01:00.000");
        assert_eq!(playhead_time(864_000, 120.), "01:00:00.000");
    }

    #[gpui::test]
    fn recording_midi_again_replaces_pedal_and_bends_too(cx: &mut gpui::TestAppContext) {
        use daw_core::project::{CcPoint, Pattern, PitchBendPoint, Project};
        let (host, _commands, _audio) = daw_io::Host::headless();
        let mut project = Project::default_project();
        let pattern = project.patterns.iter().position(|p| matches!(p, Pattern::PianoRoll(_))).unwrap();
        let id = project.patterns[pattern].id().to_owned();
        project.set_pattern_cc(&id, vec![CcPoint { tick: 0, cc: 64, value: 127 }]).unwrap();
        project.set_pattern_pitch_bends(&id, vec![PitchBendPoint { tick: 0, cents: 100.0 }]).unwrap();
        let track = project.tracks.iter().find(|t| t.patterns.contains(&id)).unwrap().id.clone();
        let (view, cx) = cx.add_window_view(|_, cx| super::super::DawView::new(host, project, None, String::new(), cx));
        view.update(cx, |v, _| {
            v.st.select_track(&track);
            v.st.select_pattern(&id);
            v.toggle_midi_record();
            assert!(v.midi_recording, "{}", v.st.status);
            let Pattern::PianoRoll(pr) = &v.st.project.patterns[pattern] else { unreachable!() };
            assert!(pr.notes.is_empty() && pr.cc_events.is_empty() && pr.pitch_bends.is_empty());
        });
    }

    #[gpui::test]
    fn poll_recording_surfaces_failure_clears_wait_and_preserves_previous_pass(
        cx: &mut gpui::TestAppContext,
    ) {
        use daw_core::audio::input::{
            CaptureFailureStage, CaptureStream, InputChannels, RecordPhase, TakeEvent, TakeFailure,
            TakeResult,
        };
        use daw_core::project::{Project, TrackType};
        use daw_io::host::Host;
        use std::sync::atomic::Ordering;

        let dir = std::env::temp_dir().join(format!("daw_gpui_a2_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p1 = dir.join("take-p1.wav");
        let p2_partial = dir.join("take-p2.wav");
        let p3 = dir.join("take-p3.wav");
        std::fs::write(&p2_partial, b"partial-take-bytes").unwrap();

        let (host, _commands, _audio) = Host::headless();
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut project = Project::default_project();
            project.add_track(TrackType::Audio);
            let mut view = super::super::DawView::new(host, project, None, String::new(), cx);
            view.config = Default::default();
            view.sf2_missing = false;
            view
        });

        view.update(cx, |v, _| {
            let audio_id = v
                .st
                .project
                .tracks
                .iter()
                .find(|t| t.track_type == TrackType::Audio)
                .unwrap()
                .id
                .clone();
            let (capture, take_tx) = CaptureStream::synthetic(48_000, InputChannels::Mono(0));
            capture.shared.session_active.store(true, Ordering::Release);
            v.host.attach_synthetic_capture(capture);
            v.host.recording.set_track_and_auto_release_for_test(Some(audio_id), false);
            v.host.recording.set_take_active_for_test(true);
            v.host.recording.begin_for_test(Some(0));

            // Pass 1 succeeds.
            take_tx
                .send(TakeEvent::Saved(TakeResult {
                    path: p1.clone(),
                    duration_sec: 2.0,
                    dropped_frames: 0,
                    start_tick: 0,
                }))
                .unwrap();
            v.poll_recording();
            assert_eq!(v.st.project.audio_clips.len(), 1);
            assert_eq!(v.st.project.audio_clips[0].gain, 1.0);
            assert_eq!(v.host.recording.status().pass, 1);

            // Pass 2 fails: partial file stays on disk and off the timeline; pass 1 stays audible.
            take_tx
                .send(TakeEvent::Failed(TakeFailure {
                    path: p2_partial.clone(),
                    stage: CaptureFailureStage::Write,
                    message: "disk full".into(),
                    frames_written: 64,
                }))
                .unwrap();
            v.poll_recording();
            assert_eq!(v.st.project.audio_clips.len(), 1);
            assert_eq!(v.st.project.audio_clips[0].gain, 1.0);
            assert_eq!(v.host.recording.status().pass, 1);
            assert!(p2_partial.exists());
            assert!(v.st.status.contains("capture failed (write"), "status: {}", v.st.status);

            // Pass 3 succeeds in the same loop session and silences pass 1.
            take_tx
                .send(TakeEvent::Saved(TakeResult {
                    path: p3.clone(),
                    duration_sec: 2.0,
                    dropped_frames: 0,
                    start_tick: 0,
                }))
                .unwrap();
            v.poll_recording();
            assert_eq!(v.st.project.audio_clips.len(), 2);
            assert_eq!(v.st.project.audio_clips[0].gain, 0.0);
            assert_eq!(v.st.project.audio_clips[1].gain, 1.0);

            // Final pass fails on punch-out: clears finishing wait and resets phase to Armed.
            v.host.recording.set_take_active_for_test(false);
            v.host.recording.set_take_finishing_for_test(true);
            take_tx
                .send(TakeEvent::Failed(TakeFailure {
                    path: p2_partial.clone(),
                    stage: CaptureFailureStage::Finalize,
                    message: "flush failed".into(),
                    frames_written: 32,
                }))
                .unwrap();
            v.host.recording.set_session_active_for_test(false);
            v.poll_recording();
            let rec = v.host.recording.status();
            assert!(!rec.take_finishing, "finishing wait must clear on failure");
            assert_eq!(rec.phase, RecordPhase::Armed);
            assert_eq!(v.st.project.audio_clips.len(), 2);
            assert_eq!(v.st.project.audio_clips[1].gain, 1.0);
            assert!(v.st.status.contains("capture failed (finalize"), "status: {}", v.st.status);
        });

        std::fs::remove_dir_all(&dir).ok();
    }
}
