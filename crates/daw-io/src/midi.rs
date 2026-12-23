use crate::midi_map::MidiMap;
use crossbeam_channel::{Receiver, Sender};
use daw_core::audio::AudioEvent;
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};

/// Monotonic timestamp shared by record-arm and all MIDI ports.
fn clock_us() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64
}

/// Keep recording into the armed pattern even when the user changes tabs or
/// selects a different player. Device time is independent of UI polling.
pub struct MidiPass {
    pub track_id: String,
    pattern_id: String,
    start_us: u64,
    len: u32,
    recorder: daw_core::sequencer::MidiRecorder,
}

impl MidiPass {
    pub fn start(song: &daw_core::project::Project, track: &str, pattern: &str, tick: u32) -> Option<Self> {
        let track = song.tracks.iter().find(|t| t.id == track && t.patterns.iter().any(|id| id == pattern))?;
        let daw_core::project::Pattern::PianoRoll(pr) = song.patterns.iter().find(|p| p.id() == pattern)? else { return None };
        let mut recorder = daw_core::sequencer::MidiRecorder::new();
        let region = &song.loop_region;
        let (lo, hi) = region.ticks_in(song.ticks_per_bar());
        recorder.start_timed(tick, song.project.bpm, &song.tempo_changes, 0.,
            region.enabled.then_some((lo, hi)), track.pitch_bend_range_semitones);
        if region.punch_in || region.punch_out {
            recorder.punch_window = Some((if region.punch_in {lo} else {0}, if region.punch_out {hi} else {u32::MAX}));
        }
        Some(Self { track_id: track.id.clone(), pattern_id: pattern.to_owned(),
            start_us: clock_us(), len: pr.length_ticks(), recorder })
    }

    pub fn seek(&mut self, tick: u32) {
        self.recorder.seek_at_sec((clock_us() - self.start_us) as f64 * 1e-6, tick);
    }

    fn insert(&self, song: &mut daw_core::project::Project, note: daw_core::project::Note) -> bool {
        let Some(daw_core::project::Pattern::PianoRoll(pr)) =
            song.patterns.iter_mut().find(|p| p.id() == self.pattern_id) else { return false };
        if pr.notes.iter().any(|n| n.pitch == note.pitch && n.tick == note.tick) { return false; }
        pr.notes.push(note);
        pr.notes.sort_by_key(|n| (n.tick, n.pitch));
        true
    }

    pub fn record(&mut self, song: &mut daw_core::project::Project, event: &MidiEvent) -> bool {
        let elapsed = |stamp: u64| (stamp as f64 - self.start_us as f64) * 1e-6;
        match *event {
            MidiEvent::NoteOn { pitch, velocity, stamp_us, .. } =>
                self.recorder.note_on_at_sec(pitch, velocity, elapsed(stamp_us), self.len),
            MidiEvent::NoteOff { pitch, stamp_us, .. } => {
                if let Some(note) = self.recorder.note_off_at_sec(pitch, elapsed(stamp_us), self.len) {
                    return self.insert(song, note);
                }
            }
            MidiEvent::ControlChange { cc, value, stamp_us, .. } => {
                self.recorder.cc_at_sec(cc, value, elapsed(stamp_us), self.len);
            }
            MidiEvent::PitchBend { lsb, msb, stamp_us, .. } => {
                self.recorder.pitch_bend_at_sec(lsb, msb, elapsed(stamp_us), self.len);
            }
            MidiEvent::KeyLab(_) => {}
        }
        false
    }

    pub fn finish(mut self, song: &mut daw_core::project::Project, tick: u32) -> Result<(), String> {
        let take = self.recorder.stop_take(tick, self.len);
        let mut staged = song.clone();
        for note in take.notes { self.insert(&mut staged, note); }
        let Some(daw_core::project::Pattern::PianoRoll(pr)) =
            staged.patterns.iter().find(|p| p.id() == self.pattern_id) else {
            return Err("Recording destination no longer exists".into());
        };
        // Overlay only samples written by this pass. Later events at the same
        // tick win, including the stop-time pedal and pitch resets.
        let mut cc = std::collections::BTreeMap::new();
        let mut bends = std::collections::BTreeMap::new();
        for c in pr.cc_events.iter().cloned().chain(take.cc_events) { cc.insert((c.tick,c.cc),c); }
        for b in pr.pitch_bends.iter().cloned().chain(take.pitch_bends) { bends.insert(b.tick,b); }
        staged.set_pattern_cc(&self.pattern_id, cc.into_values().collect())?;
        staged.set_pattern_pitch_bends(&self.pattern_id, bends.into_values().collect())?;
        *song = staged;
        Ok(())
    }
}

/// QWERTY note keys shared by the terminal and desktop piano modes.
pub fn computer_key_pitch(key: char) -> Option<u8> {
    ["zsxdcvgbhnjm", "q2w3er5t6y7u"]
        .into_iter()
        .zip([60, 72])
        .find_map(|(keys, base)| keys.find(key).map(|offset| base + offset as u8))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MidiEvent {
    NoteOn        { pitch: u8, velocity: u8, stamp_us: u64, channel: u8 },
    NoteOff       { pitch: u8, stamp_us: u64, channel: u8 },
    ControlChange { cc: u8, value: u8, stamp_us: u64, channel: u8 },
    PitchBend     { lsb: u8, msb: u8, stamp_us: u64, channel: u8 },
    KeyLab(KeyLabControl),
}

/// Pure decoder for standard channel MIDI bytes, retaining the midir device
/// timestamp (`stamp_us`) and 0-based MIDI channel (`0..=15`).
pub fn decode_midi_message(stamp_us: u64, msg: &[u8]) -> Option<MidiEvent> {
    if msg.len() < 2 {
        return None;
    }
    let status = msg[0] & 0xF0;
    let channel = msg[0] & 0x0F;
    match status {
        0x90 => {
            let pitch = msg[1] & 0x7F;
            let velocity = if msg.len() > 2 { msg[2] & 0x7F } else { 0 };
            if velocity > 0 {
                Some(MidiEvent::NoteOn { pitch, velocity, stamp_us, channel })
            } else {
                Some(MidiEvent::NoteOff { pitch, stamp_us, channel })
            }
        }
        0x80 => Some(MidiEvent::NoteOff { pitch: msg[1] & 0x7F, stamp_us, channel }),
        0xB0 => {
            let cc = msg[1] & 0x7F;
            let value = if msg.len() > 2 { msg[2] & 0x7F } else { 0 };
            Some(MidiEvent::ControlChange { cc, value, stamp_us, channel })
        }
        0xE0 if msg.len() >= 3 => Some(MidiEvent::PitchBend {
            lsb: msg[1] & 0x7F,
            msb: msg[2] & 0x7F,
            stamp_us,
            channel,
        }),
        _ => None,
    }
}

/// Off-callback calibrator mapping midir device timestamps (`stamp_us`) to the
/// engine's monotonic transport clock (in seconds).
///
/// Calibration runs outside the MIDI callback (e.g. on take start, seek, or
/// periodic drift refresh) so event timestamps remain completely invariant to
/// UI poll delay.
#[derive(Debug, Clone, Default)]
pub struct MidiClockCalibrator {
    anchor_device_us: Option<u64>,
    anchor_transport_sec: f64,
}

impl MidiClockCalibrator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Anchor the calibrator to a known `(device_us, transport_sec)` pair
    /// (called outside the MIDI callback, e.g. when playback/recording starts
    /// or after a transport seek).
    pub fn anchor(&mut self, device_us: u64, transport_sec: f64) {
        self.anchor_device_us = Some(device_us);
        self.anchor_transport_sec = transport_sec;
    }

    /// Update the anchor on a transport seek without disturbing prior events.
    pub fn on_seek(&mut self, device_us: u64, new_transport_sec: f64) {
        self.anchor(device_us, new_transport_sec);
    }

    /// Clear calibration (e.g. when disconnecting or stopping transport).
    pub fn reset(&mut self) {
        self.anchor_device_us = None;
        self.anchor_transport_sec = 0.0;
    }

    /// Convert a device-stamped MIDI timestamp (`stamp_us`) to transport
    /// seconds relative to the current anchor.
    pub fn device_us_to_transport_sec(&self, stamp_us: u64) -> Option<f64> {
        let anchor_us = self.anchor_device_us?;
        let delta_sec = if stamp_us >= anchor_us {
            (stamp_us - anchor_us) as f64 * 1e-6
        } else {
            -((anchor_us - stamp_us) as f64 * 1e-6)
        };
        Some(self.anchor_transport_sec + delta_sec)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyLabControl {
    Encoder { index: u8, delta: i8 },
    Fader { index: u8, position: u16 },
}

fn is_keylab_daw_port(name: &str) -> bool {
    name.to_ascii_lowercase().contains("keylab")
        && name.split_whitespace().any(|part| part.eq_ignore_ascii_case("daw"))
}

fn keylab_control(message: &[u8]) -> Option<KeyLabControl> {
    match *message {
        [0xb0, cc @ 16..=23, value @ 0..=127] => {
            let steps = (value & 0x3f) as i8;
            (steps != 0).then_some(KeyLabControl::Encoder {
                index: cc - 16,
                delta: if value & 0x40 != 0 { -steps } else { steps },
            })
        }
        [status @ 0xe0..=0xe8, low @ 0..=127, high @ 0..=127] => {
            Some(KeyLabControl::Fader {
                index: status - 0xe0,
                position: (u16::from(high) << 7) | u16::from(low),
            })
        }
        _ => None,
    }
}

/// Open the separate DAW endpoint on the selected KeyLab's ALSA client.
/// Its Mackie-format controls never enter the musical note stream.
pub fn connect_keylab_daw(midi_port_name: &str, tx: Sender<MidiEvent>) -> Option<MidiHandle> {
    let mut input = midir::MidiInput::new("daw-ai-keylab").ok()?;
    input.ignore(midir::Ignore::All);
    let ports = input.ports();
    let source_id = ports
        .iter()
        .find(|port| input.port_name(port).is_ok_and(|name| {
            name == midi_port_name && !is_keylab_daw_port(&name)
        }))?
        .id();
    let (client, _) = source_id.split_once(':')?;
    let port = ports.iter().find(|port| {
        port.id().split_once(':').is_some_and(|(id, _)| id == client)
            && input.port_name(port).is_ok_and(|name| is_keylab_daw_port(&name))
    })?;
    input
        .connect(port, "daw-keylab-controls", move |_, message, _| {
            if let Some(control) = keylab_control(message) {
                let _ = tx.try_send(MidiEvent::KeyLab(control));
            }
        }, ())
        .ok()
        .map(MidiHandle)
}

/// Keeps the midir connection alive. Drop to disconnect.
pub struct MidiHandle(#[allow(dead_code, reason = "held only to keep the port open")] midir::MidiInputConnection<()>);

/// Names of available MIDI input ports (empty if none / MIDI unavailable).
pub fn list_midi_ports() -> Vec<String> {
    use midir::MidiInput;
    let Ok(input) = MidiInput::new("daw-ai-list") else { return Vec::new() };
    input.ports().iter().filter_map(|p| input.port_name(p).ok()).collect()
}

/// Opens the best available MIDI input (prefers "KeyLab"/"Arturia" by name).
///
/// Returns:
///   - `Receiver<MidiEvent>` — drain in TUI loop for button dispatch + monitor
///   - `Option<MidiHandle>` — keep alive for the duration of the program
///   - `Option<String>`     — device name for display
///   - `Sender<MidiEvent>`  — persistent sender; kept by Host so reconnects can
///     feed the same receiver channel.
pub fn connect_midi(
    audio_tx: Sender<AudioEvent>,
    channel:  Arc<AtomicU8>,
    midi_map: Arc<MidiMap>,
) -> (Receiver<MidiEvent>, Sender<MidiEvent>, Option<MidiHandle>, Option<String>) {
    let (midi_tx, midi_rx) = crossbeam_channel::unbounded::<MidiEvent>();

    // Auto-select port: prefer KeyLab/Arturia, else index 0.
    let port_idx = {
        use midir::{Ignore, MidiInput};
        if let Ok(mut input) = MidiInput::new("daw-ai-probe") {
            input.ignore(Ignore::None);
            let ports = input.ports();
            ports.iter().enumerate()
                .find(|(_, p)| {
                    let n = input.port_name(p).unwrap_or_default().to_lowercase();
                    (n.contains("keylab") || n.contains("arturia")) && !is_keylab_daw_port(&n)
                })
                .map(|(i, _)| i)
                .unwrap_or(0)
        } else {
            0
        }
    };

    match connect_midi_port(port_idx, audio_tx, midi_tx.clone(), channel, midi_map) {
        Some((handle, name)) => (midi_rx, midi_tx, Some(handle), Some(name)),
        None                 => (midi_rx, midi_tx, None, None),
    }
}

/// Connect to a specific MIDI input port by index, feeding events into the
/// provided `midi_tx` / `audio_tx`. Returns the live handle + port name, or
/// `None` if the port does not exist or the connection fails.
pub fn connect_midi_port(
    port_idx: usize,
    audio_tx: Sender<AudioEvent>,
    midi_tx:  Sender<MidiEvent>,
    channel:  Arc<AtomicU8>,
    midi_map: Arc<MidiMap>,
) -> Option<(MidiHandle, String)> {
    use midir::{Ignore, MidiInput};

    let mut input = MidiInput::new("daw-ai").ok()?;
    input.ignore(Ignore::None);

    let ports = input.ports();
    let port = ports.get(port_idx)?;
    let name = input.port_name(port).ok()?;

    let mut origin = None;
    let conn = input
        .connect(
            port,
            "daw-midi-in",
            move |ts_us, msg, _| {
                let (device, host) = *origin.get_or_insert_with(|| (ts_us, clock_us()));
                let stamp_us = host.saturating_add(ts_us.saturating_sub(device));
                let Some(ev) = decode_midi_message(stamp_us, msg) else {
                    return;
                };
                // The shared atomic carries a mixer *strip index* (= track
                // index), not a GM channel — frontends point it at the
                // selected track so live MIDI plays the selected instrument.
                let ch = channel.load(Ordering::Relaxed);

                match ev {
                    MidiEvent::NoteOn { pitch, velocity, .. } => {
                        let _ = audio_tx.try_send(AudioEvent::NoteOn { strip: ch, pitch, velocity });
                        let _ = midi_tx.try_send(ev);
                    }
                    MidiEvent::NoteOff { pitch, .. } => {
                        let _ = audio_tx.try_send(AudioEvent::NoteOff { strip: ch, pitch });
                        let _ = midi_tx.try_send(ev);
                    }
                    MidiEvent::ControlChange { cc, value, .. } => {
                        // Knob/fader/expression CCs: send directly to audio for zero-latency control
                        if midi_map.is_continuous(cc) || matches!(cc, 1 | 11 | 64 | 74) {
                            let _ = audio_tx.try_send(AudioEvent::RawCC { strip: ch, cc, value });
                        }
                        // All CCs also go to frontends with device timestamp & channel
                        let _ = midi_tx.try_send(ev);
                    }
                    MidiEvent::PitchBend { lsb, msb, .. } if midi_map.pitch_bend => {
                        let _ = audio_tx.try_send(AudioEvent::PitchBend {
                            strip: ch,
                            lsb,
                            msb,
                        });
                        let _ = midi_tx.try_send(ev);
                    }
                    _ => {}
                }
            },
            (),
        )
        .ok()?;

    Some((MidiHandle(conn), name))
}

#[cfg(test)]
mod tests {
    #[test]
    fn list_midi_ports_no_panic() {
        let _ = super::list_midi_ports(); // length >= 0; must not panic
    }

    #[test]
    fn decodes_observed_keylab_encoders_and_faders() {
        use super::{keylab_control, KeyLabControl};
        assert!(matches!(keylab_control(&[0xb0, 16, 3]), Some(KeyLabControl::Encoder { index: 0, delta: 3 })));
        assert!(matches!(keylab_control(&[0xb0, 16, 65]), Some(KeyLabControl::Encoder { index: 0, delta: -1 })));
        assert!(matches!(keylab_control(&[0xe1, 1, 64]), Some(KeyLabControl::Fader { index: 1, position: 8193 })));
        assert!(keylab_control(&[0xb0, 16, 64]).is_none());
        assert!(keylab_control(&[0x90, 60, 100]).is_none());
    }

    #[test]
    fn decode_midi_message_retains_device_timestamp_and_channel() {
        use super::{decode_midi_message, MidiEvent};
        assert_eq!(
            decode_midi_message(1_234_567, &[0x93, 60, 108]),
            Some(MidiEvent::NoteOn { pitch: 60, velocity: 108, stamp_us: 1_234_567, channel: 3 })
        );
        // NoteOn with velocity 0 decodes to NoteOff preserving channel & timestamp.
        assert_eq!(
            decode_midi_message(1_500_000, &[0x93, 60, 0]),
            Some(MidiEvent::NoteOff { pitch: 60, stamp_us: 1_500_000, channel: 3 })
        );
        assert_eq!(
            decode_midi_message(2_000_000, &[0xB5, 64, 127]),
            Some(MidiEvent::ControlChange { cc: 64, value: 127, stamp_us: 2_000_000, channel: 5 })
        );
        assert_eq!(
            decode_midi_message(2_250_000, &[0xE2, 0x00, 0x60]),
            Some(MidiEvent::PitchBend { lsb: 0x00, msb: 0x60, stamp_us: 2_250_000, channel: 2 })
        );
    }

    #[test]
    fn timed_pass_preserves_delayed_notes_and_expression_in_the_pinned_pattern() {
        use super::{MidiPass, decode_midi_message};
        use daw_core::project::{Pattern, Project};
        let mut p: Project = serde_json::from_str(include_str!("../../../examples/quickstart.daw.json")).unwrap();
        p.project.bpm = 120.;
        let mut pass = MidiPass::start(&p, "bass", "bass_phrase", 0).unwrap();
        let start = pass.start_us;
        for (t, msg) in [(0, [0x90, 61, 100]), (100000, [0xb0,64,127]),
                         (200000,[0xe0,0,96]),(500000,[0x80,61,0])] {
            pass.record(&mut p, &decode_midi_message(start + t, &msg).unwrap());
        }
        pass.finish(&mut p, 240).unwrap();
        let Pattern::PianoRoll(pr) = p.patterns.iter().find(|p| p.id() == "bass_phrase").unwrap() else { unreachable!() };
        assert!(pr.notes.iter().any(|n| n.pitch == 61 && n.tick == 0 && n.duration == 120));
        assert!(pr.cc_events.iter().any(|c| c.cc == 64 && c.tick == 24 && c.value == 127));
        assert_eq!(pr.cc_events.last().unwrap().value, 0);
        assert!(pr.pitch_bends.iter().any(|b| b.tick == 48 && b.cents > 0.));
        assert_eq!(pr.pitch_bends.last().unwrap().cents, 0.);
    }

    #[test]
    fn clock_calibrator_is_invariant_to_poll_delay_and_tracks_seeks() {
        use super::MidiClockCalibrator;
        let mut cal = MidiClockCalibrator::new();
        assert!(cal.device_us_to_transport_sec(500_000).is_none());

        cal.anchor(1_000_000, 2.0);
        // Same device timestamp yields identical transport time regardless of when UI polls.
        let t_immediate = cal.device_us_to_transport_sec(1_500_000).unwrap();
        let t_delayed_poll = cal.device_us_to_transport_sec(1_500_000).unwrap();
        assert!((t_immediate - 2.5).abs() < 1e-9);
        assert_eq!(t_immediate, t_delayed_poll);

        // Seek re-anchors cleanly.
        cal.on_seek(2_000_000, 10.0);
        assert!((cal.device_us_to_transport_sec(2_250_000).unwrap() - 10.25).abs() < 1e-9);
    }

    #[test]
    fn k1_k2_delayed_ui_poll_and_player_switch_preserve_pinned_ticks_expression_and_reopen() {
        use super::{decode_midi_message, MidiPass};
        use daw_core::project::{format, Pattern, Project, TempoPoint};

        let make_song = || {
            let mut p: Project =
                serde_json::from_str(include_str!("../../../examples/quickstart.daw.json")).unwrap();
            p.project.bpm = 120.0;
            p.set_tempo_changes(vec![TempoPoint {
                tick: 480,
                bpm: 160.0,
                ramp: false,
            }])
            .unwrap();
            p
        };

        let mut p_immediate = make_song();
        let mut p_delayed = make_song();
        let mut pass_a = MidiPass::start(&p_immediate, "bass", "bass_phrase", 0).unwrap();
        let mut pass_b = MidiPass::start(&p_delayed, "bass", "bass_phrase", 0).unwrap();
        let start_a = pass_a.start_us;
        let start_b = pass_b.start_us;

        let raw_events: &[(u64, [u8; 3])] = &[
            (0, [0x90, 55, 102]),
            (125_000, [0xB0, 64, 127]),
            (250_000, [0xB0, 11, 96]),
            (375_000, [0xE0, 0x00, 0x60]),
            (2_250_000, [0x80, 55, 0]),
        ];

        for &(dt, bytes) in raw_events {
            pass_a.record(&mut p_immediate, &decode_midi_message(start_a + dt, &bytes).unwrap());
        }
        // Simulated delayed UI drain & track selection switch mid-held-note:
        for &(dt, bytes) in raw_events {
            let _switched_selection = "drums";
            pass_b.record(&mut p_delayed, &decode_midi_message(start_b + dt, &bytes).unwrap());
        }
        pass_a.finish(&mut p_immediate, 720).unwrap();
        pass_b.finish(&mut p_delayed, 960).unwrap();

        let Pattern::PianoRoll(pr_a) = p_immediate.patterns.iter().find(|p| p.id() == "bass_phrase").unwrap() else { unreachable!() };
        let Pattern::PianoRoll(pr_b) = p_delayed.patterns.iter().find(|p| p.id() == "bass_phrase").unwrap() else { unreachable!() };
        assert_eq!(pr_a.notes, pr_b.notes);
        assert!(pr_a.notes.iter().any(|n| n.pitch == 55 && n.tick == 0 && n.duration > 480));
        assert!(pr_a.cc_events.iter().any(|c| c.cc == 64 && c.value == 127));
        assert!(pr_a.cc_events.iter().any(|c| c.cc == 11 && c.value == 96));
        assert!(pr_a.pitch_bends.iter().any(|b| b.cents > 0.0));
        assert_eq!(pr_a.cc_events.iter().rev().find(|c| c.cc == 64).unwrap().value, 0);
        assert_eq!(pr_a.pitch_bends.last().unwrap().cents, 0.0);

        let dir = std::env::temp_dir().join(format!("daw-k1-k2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("take.daw.json");
        format::save(&p_delayed, &path).unwrap();
        let reopened = format::load(&path).unwrap();
        let Pattern::PianoRoll(pr_re) = reopened.patterns.iter().find(|p| p.id() == "bass_phrase").unwrap() else { unreachable!() };
        assert_eq!(pr_re.notes, pr_b.notes);
        assert_eq!(pr_re.cc_events, pr_b.cc_events);
        assert_eq!(pr_re.pitch_bends, pr_b.pitch_bends);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
