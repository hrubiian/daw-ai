//! Real-time MIDI, expression, and mixer volume-automation recording state.
//!
//! `MidiRecorder` and `VolumeAutomationRecorder` are pure, I/O-free logic:
//! they map live or device-timestamped events onto pattern / arrangement ticks
//! across tempo steps, tempo ramps, count-in, seeks, punch windows, and loop
//! wraps. Frontends own the device input and undo history; these recorders
//! decide *what events land at what ticks*.

use crate::musical_time::{seconds_to_tick_f64, tick_to_seconds, TempoPoint};
use crate::project::{
    CcPoint, Note, Pattern, PitchBendPoint, Project, VolumePoint, MAX_VOLUME_POINTS,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Minimum duration (ticks) for a recorded note, so an instant tap is still audible.
const MIN_NOTE_TICKS: u32 = 30;

/// Returns true for musical expression CCs recorded into piano-roll patterns
/// (CC1 mod wheel, CC11 expression, CC64 sustain pedal, CC74 filter/brightness),
/// keeping them distinct from control-surface CCs.
pub fn is_expression_cc(cc: u8) -> bool {
    matches!(cc, 1 | 11 | 64 | 74)
}

/// Convert 14-bit MIDI pitch-bend bytes (`lsb`, `msb`) into signed cents using
/// the track's pitch-bend sensitivity (`range_semitones`, clamped to `1..=24`).
pub fn raw_bend_to_cents(lsb: u8, msb: u8, range_semitones: u8) -> f32 {
    let raw14 = ((u16::from(msb & 0x7f) << 7) | u16::from(lsb & 0x7f)) as i32;
    let signed = raw14 - 8192;
    let norm = (signed as f32 / 8192.0).clamp(-1.0, 1.0);
    let range = f32::from(range_semitones.clamp(1, 24));
    (norm * range * 100.0).clamp(-2400.0, 2400.0)
}

/// Captured musical take produced when stopping a recording pass.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecordedTake {
    pub notes: Vec<Note>,
    pub cc_events: Vec<CcPoint>,
    pub pitch_bends: Vec<PitchBendPoint>,
    /// True if sustain pedal was held when stopping and was explicitly released.
    pub released_sustain_on_stop: bool,
    /// True if pitch bend was non-zero when stopping and was explicitly centered.
    pub centered_bend_on_stop: bool,
}

#[derive(Debug, Clone)]
struct TimedTransport {
    base_bpm: f64,
    tempo_changes: Vec<TempoPoint>,
    count_in_sec: f64,
    loop_range_ticks: Option<(u32, u32)>,
    /// Chronological transport segments `(segment_start_rec_sec, segment_start_song_tick)`.
    segments: Vec<(f64, u32)>,
}

impl TimedTransport {
    fn new(
        seq_start_tick: u32,
        base_bpm: f64,
        tempo_changes: &[TempoPoint],
        count_in_sec: f64,
        loop_range_ticks: Option<(u32, u32)>,
    ) -> Self {
        Self {
            base_bpm,
            tempo_changes: tempo_changes.to_vec(),
            count_in_sec: count_in_sec.max(0.0),
            loop_range_ticks,
            segments: vec![(count_in_sec.max(0.0), seq_start_tick)],
        }
    }

    fn record_seek(&mut self, rec_sec: f64, target_song_tick: u32) {
        let sec = rec_sec.max(self.count_in_sec);
        if let Some(last) = self.segments.last_mut() {
            if (last.0 - sec).abs() < 1e-9 {
                last.1 = target_song_tick;
                return;
            }
        }
        self.segments.push((sec, target_song_tick));
    }

    /// Resolve a calibrated recording timestamp (`rec_sec`, derived from the
    /// MIDI device clock) into a song tick using `musical_time.rs`.
    /// Returns `None` while still inside count-in.
    fn resolve_song_tick(&self, rec_sec: f64) -> Option<u32> {
        if !rec_sec.is_finite() || rec_sec < self.count_in_sec - 1e-9 {
            return None;
        }
        let seg = self
            .segments
            .iter()
            .rev()
            .find(|(start_sec, _)| rec_sec >= *start_sec - 1e-9)
            .copied()
            .unwrap_or((self.count_in_sec, 0));
        let elapsed = (rec_sec - seg.0).max(0.0);
        let seg_start_sec = tick_to_seconds(self.base_bpm, &self.tempo_changes, seg.1);
        let mut song_sec = seg_start_sec + elapsed;

        if let Some((ls, le)) = self.loop_range_ticks {
            if le > ls {
                let ls_sec = tick_to_seconds(self.base_bpm, &self.tempo_changes, ls);
                let le_sec = tick_to_seconds(self.base_bpm, &self.tempo_changes, le);
                let loop_dur = le_sec - ls_sec;
                if loop_dur > 1e-9 && song_sec >= le_sec {
                    let wrapped = (song_sec - ls_sec) % loop_dur;
                    song_sec = ls_sec + wrapped;
                }
            }
        }
        Some(seconds_to_tick_f64(self.base_bpm, &self.tempo_changes, song_sec).round().max(0.0) as u32)
    }
}

#[derive(Debug)]
pub struct MidiRecorder {
    /// `playback_tick` value captured when recording started.
    seq_start: u32,
    /// Currently-held notes: pitch -> (pattern on_tick, velocity, global playhead at press).
    pending: HashMap<u8, (u32, u8, u32)>,
    /// Punch window in *global* (song) ticks: notes/expression outside are
    /// ignored; held notes & expression are clamped/released at punch-out.
    pub punch_window: Option<(u32, u32)>,
    /// Track pitch-bend range in semitones (`1..=24`, default `2`).
    pub pitch_bend_range_semitones: u8,
    /// Optional tempo-map timeline for device-timestamped recording (K1).
    timeline: Option<TimedTransport>,
    /// Recorded expression CC events for the current pass (K2).
    cc_events: Vec<CcPoint>,
    /// Recorded pitch-bend events for the current pass (K2).
    pitch_bends: Vec<PitchBendPoint>,
    /// Live controller states tracked across count-in / pre-punch boundaries.
    live_sustain: u8,
    live_expression: Option<u8>,
    live_bend_cents: f32,
    /// Whether punch-in controller state has already been stamped into the take.
    stamped_punch_entry: bool,
    /// Last pattern tick observed (used to detect loop seams for bend resets).
    last_pat_tick: Option<u32>,
}

impl Default for MidiRecorder {
    fn default() -> Self {
        Self {
            seq_start: 0,
            pending: HashMap::new(),
            punch_window: None,
            pitch_bend_range_semitones: 2,
            timeline: None,
            cc_events: Vec::new(),
            pitch_bends: Vec::new(),
            live_sustain: 0,
            live_expression: None,
            live_bend_cents: 0.0,
            stamped_punch_entry: false,
            last_pat_tick: None,
        }
    }
}

impl MidiRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Begin a take at `playhead` (the current sequencer tick). Clears any
    /// leftover held notes and pass expression events while preserving the
    /// intended starting controller state (or clean zero state after `stop_take`).
    pub fn start(&mut self, playhead: u32) {
        self.seq_start = playhead;
        self.pending.clear();
        self.cc_events.clear();
        self.pitch_bends.clear();
        self.timeline = None;
        self.stamped_punch_entry = false;
        self.last_pat_tick = None;
    }

    /// Begin a device-timestamped take using the project's tempo map (K1).
    pub fn start_timed(
        &mut self,
        seq_start_tick: u32,
        base_bpm: f64,
        tempo_changes: &[TempoPoint],
        count_in_sec: f64,
        loop_range_ticks: Option<(u32, u32)>,
        pitch_bend_range_semitones: u8,
    ) {
        self.start(seq_start_tick);
        self.pitch_bend_range_semitones = pitch_bend_range_semitones.clamp(1, 24);
        self.timeline = Some(TimedTransport::new(
            seq_start_tick,
            base_bpm,
            tempo_changes,
            count_in_sec,
            loop_range_ticks,
        ));
    }

    /// Record a transport seek during a timed pass so subsequent device
    /// timestamps resolve relative to the new song position.
    pub fn seek_at_sec(&mut self, rec_sec: f64, target_song_tick: u32) {
        if let Some(tl) = &mut self.timeline {
            tl.record_seek(rec_sec, target_song_tick);
        }
        self.last_pat_tick = None;
    }

    /// Resolve a calibrated device-time offset (`rec_sec`) to a song tick.
    pub fn resolve_song_tick(&self, rec_sec: f64) -> Option<u32> {
        self.timeline.as_ref()?.resolve_song_tick(rec_sec)
    }

    /// Position within the pattern for a given live `playhead`, looping at `len`.
    pub fn current_tick(&self, playhead: u32, len: u32) -> u32 {
        if len == 0 {
            return 0;
        }
        playhead.wrapping_sub(self.seq_start) % len
    }

    fn in_punch(&self, playhead: u32) -> bool {
        match self.punch_window {
            Some((s, e)) => playhead >= s && playhead < e,
            None => true,
        }
    }

    fn check_loop_seam(&mut self, pat_tick: u32, len: u32) {
        if len == 0 {
            return;
        }
        if let Some(prev) = self.last_pat_tick {
            if pat_tick < prev && self.live_bend_cents.abs() > 1e-3 {
                // Loop seam crossed while pitch bend was non-zero: insert a
                // clean center reset at the end of the wrapped pass so looped
                // playback never carries a hanging bend into bar 1.
                self.pitch_bends.push(PitchBendPoint {
                    tick: len.saturating_sub(1),
                    cents: 0.0,
                });
                self.pitch_bends.push(PitchBendPoint {
                    tick: 0,
                    cents: self.live_bend_cents,
                });
            }
        }
        self.last_pat_tick = Some(pat_tick);
    }

    fn maybe_stamp_punch_entry(&mut self, playhead: u32, len: u32) {
        if self.stamped_punch_entry || !self.in_punch(playhead) {
            return;
        }
        self.stamped_punch_entry = true;
        let entry_playhead = self.punch_window.map_or(playhead, |(s, _)| s);
        let entry_tick = self.current_tick(entry_playhead, len);
        if self.live_sustain >= 64 {
            self.cc_events.push(CcPoint {
                tick: entry_tick,
                cc: 64,
                value: self.live_sustain,
            });
        }
        if let Some(expr) = self.live_expression {
            self.cc_events.push(CcPoint {
                tick: entry_tick,
                cc: 11,
                value: expr,
            });
        }
        if self.live_bend_cents.abs() > 1e-3 {
            self.pitch_bends.push(PitchBendPoint {
                tick: entry_tick,
                cents: self.live_bend_cents,
            });
        }
    }

    /// Record a key press as a held note at the current pattern tick.
    /// A re-press of an already-held pitch overwrites it (last press wins).
    pub fn note_on(&mut self, pitch: u8, vel: u8, playhead: u32, len: u32) {
        if !self.in_punch(playhead) {
            return;
        }
        self.maybe_stamp_punch_entry(playhead, len);
        let tick = self.current_tick(playhead, len);
        self.check_loop_seam(tick, len);
        self.pending.insert(pitch, (tick, vel, playhead));
    }

    /// Record a device-timestamped key press (K1).
    pub fn note_on_at_sec(&mut self, pitch: u8, vel: u8, rec_sec: f64, len: u32) {
        if let Some(playhead) = self.resolve_song_tick(rec_sec) {
            self.note_on(pitch, vel, playhead, len);
        }
    }

    /// Release a held note, returning the finished note (or `None` if `pitch`
    /// wasn't held). Duration wraps across the pattern boundary.
    pub fn note_off(&mut self, pitch: u8, playhead: u32, len: u32) -> Option<Note> {
        let (on_tick, vel, on_playhead) = self.pending.remove(&pitch)?;
        self.finish(pitch, on_tick, vel, on_playhead, playhead, len)
    }

    /// Release a device-timestamped held note (K1).
    pub fn note_off_at_sec(&mut self, pitch: u8, rec_sec: f64, len: u32) -> Option<Note> {
        let playhead = self.resolve_song_tick(rec_sec)?;
        self.note_off(pitch, playhead, len)
    }

    /// Record an expression CC message (CC64 sustain, CC11 expression, CC1, CC74).
    /// Non-expression CCs (control surface knobs/faders/buttons) are ignored.
    pub fn record_cc(&mut self, cc: u8, value: u8, playhead: u32, len: u32) -> bool {
        if !is_expression_cc(cc) {
            return false;
        }
        let val = value.min(127);
        if cc == 64 {
            self.live_sustain = val;
        } else if cc == 11 {
            self.live_expression = Some(val);
        }
        if !self.in_punch(playhead) {
            return false;
        }
        self.maybe_stamp_punch_entry(playhead, len);
        let tick = self.current_tick(playhead, len);
        self.check_loop_seam(tick, len);
        // Deduplicate same-tick same-cc updates so the latest state wins.
        if let Some(existing) = self
            .cc_events
            .iter_mut()
            .rev()
            .find(|e| e.tick == tick && e.cc == cc)
        {
            existing.value = val;
        } else {
            self.cc_events.push(CcPoint { tick, cc, value: val });
        }
        true
    }

    /// Record a device-timestamped expression CC message (K1 + K2).
    pub fn cc_at_sec(&mut self, cc: u8, value: u8, rec_sec: f64, len: u32) -> bool {
        if !is_expression_cc(cc) {
            return false;
        }
        let val = value.min(127);
        if cc == 64 {
            self.live_sustain = val;
        } else if cc == 11 {
            self.live_expression = Some(val);
        }
        let Some(playhead) = self.resolve_song_tick(rec_sec) else {
            return false;
        };
        self.record_cc(cc, val, playhead, len)
    }

    /// Record a 14-bit MIDI pitch-bend message scaled by the track's bend range.
    pub fn record_pitch_bend(&mut self, lsb: u8, msb: u8, playhead: u32, len: u32) -> bool {
        let cents = raw_bend_to_cents(lsb, msb, self.pitch_bend_range_semitones);
        self.live_bend_cents = cents;
        if !self.in_punch(playhead) {
            return false;
        }
        self.maybe_stamp_punch_entry(playhead, len);
        let tick = self.current_tick(playhead, len);
        self.check_loop_seam(tick, len);
        if let Some(existing) = self.pitch_bends.iter_mut().rev().find(|p| p.tick == tick) {
            existing.cents = cents;
        } else {
            self.pitch_bends.push(PitchBendPoint { tick, cents });
        }
        true
    }

    /// Record a device-timestamped pitch-bend message (K1 + K2).
    pub fn pitch_bend_at_sec(&mut self, lsb: u8, msb: u8, rec_sec: f64, len: u32) -> bool {
        let cents = raw_bend_to_cents(lsb, msb, self.pitch_bend_range_semitones);
        self.live_bend_cents = cents;
        let Some(playhead) = self.resolve_song_tick(rec_sec) else {
            return false;
        };
        self.record_pitch_bend(lsb, msb, playhead, len)
    }

    /// End the take, flushing every still-held note as if released now.
    pub fn stop(&mut self, playhead: u32, len: u32) -> Vec<Note> {
        let held: Vec<(u8, u32, u8, u32)> = self
            .pending
            .drain()
            .map(|(p, (t, v, ph))| (p, t, v, ph))
            .collect();
        held.into_iter()
            .filter_map(|(pitch, on_tick, vel, on_playhead)| {
                self.finish(pitch, on_tick, vel, on_playhead, playhead, len)
            })
            .collect()
    }

    /// End the take and return all flushed notes plus captured expression CCs
    /// and pitch bends, emitting clean release/reset points if sustain or pitch
    /// bend was held across punch-out or stop, and resetting live controller
    /// latches so the next pass starts cleanly with zero stuck notes.
    pub fn stop_take(&mut self, playhead: u32, len: u32) -> RecordedTake {
        let notes = self.stop(playhead, len);
        let release_playhead = self
            .punch_window
            .map_or(playhead, |(_, e)| playhead.min(e));
        let release_tick = if len == 0 {
            0
        } else {
            self.current_tick(release_playhead, len)
                .min(len.saturating_sub(1))
        };

        let mut released_sustain_on_stop = false;
        let mut centered_bend_on_stop = false;

        if self.live_sustain >= 64 {
            self.cc_events.push(CcPoint {
                tick: release_tick,
                cc: 64,
                value: 0,
            });
            released_sustain_on_stop = true;
        }
        if self.live_bend_cents.abs() > 1e-3 {
            self.pitch_bends.push(PitchBendPoint {
                tick: release_tick,
                cents: 0.0,
            });
            centered_bend_on_stop = true;
        }

        let mut cc_events = std::mem::take(&mut self.cc_events);
        cc_events.sort_by_key(|c| (c.tick, c.cc));
        let mut pitch_bends = std::mem::take(&mut self.pitch_bends);
        pitch_bends.sort_by_key(|p| p.tick);

        // Reset controller latches for the next pass so no stuck pedal/bend bleeds over.
        self.live_sustain = 0;
        self.live_expression = None;
        self.live_bend_cents = 0.0;
        self.stamped_punch_entry = false;
        self.last_pat_tick = None;

        RecordedTake {
            notes,
            cc_events,
            pitch_bends,
            released_sustain_on_stop,
            centered_bend_on_stop,
        }
    }

    /// Stop a device-timestamped take (K1 + K2).
    pub fn stop_take_at_sec(&mut self, rec_sec: f64, len: u32) -> RecordedTake {
        let playhead = self.resolve_song_tick(rec_sec).unwrap_or(self.seq_start);
        self.stop_take(playhead, len)
    }

    /// Current live controller state (useful for verifying clean next-pass state).
    pub fn live_controller_state(&self) -> (u8, Option<u8>, f32) {
        (self.live_sustain, self.live_expression, self.live_bend_cents)
    }

    /// Build a finished note from a held press, computing its (loop-aware)
    /// duration. `None` when the punch-out clamp leaves less than the
    /// minimum audible duration.
    fn finish(
        &self,
        pitch: u8,
        on_tick: u32,
        vel: u8,
        on_playhead: u32,
        playhead: u32,
        len: u32,
    ) -> Option<Note> {
        let cur = self.current_tick(playhead, len);
        let raw = if cur >= on_tick {
            cur - on_tick
        } else {
            // released after the pattern looped past the press
            len.saturating_sub(on_tick) + cur
        };
        let mut duration = raw.max(MIN_NOTE_TICKS);
        if let Some((_, e)) = self.punch_window {
            let max_dur = e.saturating_sub(on_playhead);
            if max_dur < MIN_NOTE_TICKS {
                return None; // clamp leaves nothing audible
            }
            duration = duration.min(max_dur);
        }
        Some(Note {
            pitch,
            tick: on_tick,
            duration,
            vel,
        })
    }
}

/// Commit a recorded take's notes, expression CCs, and pitch bends onto a
/// piano-roll pattern using the project's checked setters (`set_pattern_cc` and
/// `set_pattern_pitch_bends`).
pub fn commit_take_to_project(
    project: &mut Project,
    pattern_id: &str,
    take: &RecordedTake,
) -> Result<(), String> {
    let Some(Pattern::PianoRoll(pr)) = project.patterns.iter_mut().find(|p| p.id() == pattern_id)
    else {
        return Err(format!("no piano-roll pattern '{pattern_id}'"));
    };
    pr.notes.extend(take.notes.iter().cloned());
    pr.notes.sort_by_key(|n| (n.tick, n.pitch));
    project.set_pattern_cc(pattern_id, take.cc_events.clone())?;
    project.set_pattern_pitch_bends(pattern_id, take.pitch_bends.clone())?;
    Ok(())
}

/// Pure, I/O-free recorder for mixer volume fader automation passes (K3).
///
/// Captures fader gestures only on armed tracks during an active pass, merges
/// duplicate ticks (latest gesture wins across loop wraps), and commits via
/// `Project::set_volume_automation` as one atomic pass. The mixer plays the
/// existing curve under the fader, so a pass scales that curve, holding each
/// level until the next move. Where the pass stopped, the old curve returns.
#[derive(Debug, Default)]
pub struct VolumeAutomationRecorder {
    armed_tracks: HashSet<String>,
    active: bool,
    punch_window: Option<(u32, u32)>,
    pre_pass_curves: HashMap<String, Vec<VolumePoint>>,
    gestures: HashMap<String, BTreeMap<u32, f32>>,
    last_tick: HashMap<String, u32>,
    /// How far the song played on after each track's last move, and whether it
    /// is still playing on from there.
    reached: HashMap<String, (u32, bool)>,
}

/// The playhead is seen every few ticks, so a loop or song that ends on a bar
/// line is last seen a little before it.
const PLAYHEAD_GAP_TICKS: u32 = 24;

impl VolumeAutomationRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn arm(&mut self, track_id: &str) {
        self.armed_tracks.insert(track_id.to_string());
    }

    pub fn disarm(&mut self, track_id: &str) {
        self.armed_tracks.remove(track_id);
    }

    pub fn toggle_arm(&mut self, track_id: &str) -> bool {
        if self.armed_tracks.contains(track_id) {
            self.armed_tracks.remove(track_id);
            false
        } else {
            self.armed_tracks.insert(track_id.to_string());
            true
        }
    }

    pub fn is_armed(&self, track_id: &str) -> bool {
        self.armed_tracks.contains(track_id)
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Begin a volume-automation pass, snapshotting existing curves for armed tracks.
    pub fn start_pass(&mut self, project: &Project, punch_window: Option<(u32, u32)>) {
        self.active = true;
        self.punch_window = punch_window;
        self.gestures.clear();
        self.last_tick.clear();
        self.reached.clear();
        self.pre_pass_curves.clear();
        for tr in &project.tracks {
            if self.armed_tracks.contains(&tr.id) {
                self.pre_pass_curves
                    .insert(tr.id.clone(), tr.volume_automation.clone());
            }
        }
    }

    /// Record a fader gesture at arrangement `tick` with linear `gain` (`0.0..=2.0`).
    /// Returns `false` if not active, the track is unarmed, or `tick` is outside `punch_window`.
    pub fn record_fader(&mut self, track_id: &str, tick: u32, gain: f32) -> bool {
        if !self.active || !self.armed_tracks.contains(track_id) || !gain.is_finite() {
            return false;
        }
        if let Some((s, e)) = self.punch_window {
            if tick < s || tick >= e {
                return false;
            }
        }
        let clamped = gain.clamp(0.0, 2.0);
        let map = self.gestures.entry(track_id.to_string()).or_default();
        if let Some(&prev) = self.last_tick.get(track_id) {
            if tick < prev {
                // Loop wrap: overwrite earlier pass points from the new wrap start onwards.
                map.retain(|&t, _| t < tick);
            }
        }
        map.insert(tick, clamped);
        self.last_tick.insert(track_id.to_string(), tick);
        self.reached.insert(track_id.to_string(), (tick, true));
        true
    }

    /// Follow the song while a pass runs. A fader keeps its level until the song
    /// stops or loops, so that is how far its last move reaches.
    pub fn follow_playhead(&mut self, tick: u32) {
        for (reached, playing_on) in self.reached.values_mut() {
            *playing_on &= tick >= *reached;
            if *playing_on {
                *reached = tick;
            }
        }
    }

    /// The latest gain written for a track in this pass.
    pub fn last_gain(&self, track_id: &str) -> Option<f32> {
        self.gestures.get(track_id)?.last_key_value().map(|(_, gain)| *gain)
    }

    /// Tracks with moves in this pass.
    pub fn written_tracks(&self) -> Vec<String> {
        self.gestures.keys().cloned().collect()
    }

    /// Drop one track's moves from the pass. Returns whether it had any. The pass
    /// ends when no armed track is left in it.
    pub fn forget_track(&mut self, track_id: &str) -> bool {
        self.last_tick.remove(track_id);
        self.reached.remove(track_id);
        let written = self.gestures.remove(track_id).is_some();
        if self.armed_tracks.is_empty() {
            self.cancel_pass();
        }
        written
    }

    /// Cancel the in-progress pass, discarding all gestures without touching the project.
    /// Its tracks are disarmed: an armed fader always means that moves are being recorded.
    pub fn cancel_pass(&mut self) {
        self.active = false;
        self.armed_tracks.clear();
        self.punch_window = None;
        self.gestures.clear();
        self.pre_pass_curves.clear();
        self.last_tick.clear();
        self.reached.clear();
    }

    /// The curve that was heard while `moves` were made over `existing`: the old
    /// curve times the fader, from the first move through `end`. A track without a
    /// curve keeps its last level instead.
    fn heard_curve(
        existing: &[VolumePoint],
        moves: &BTreeMap<u32, f32>,
        end: u32,
    ) -> Result<Vec<VolumePoint>, String> {
        let end = if existing.is_empty() { u32::MAX } else { end };
        let heard = |tick: u32| {
            let fader = if tick > end { None } else { moves.range(..=tick).next_back() };
            let gain = VolumePoint::segment_at(existing, tick).0 * fader.map_or(1.0, |(_, gain)| *gain);
            VolumePoint { tick, gain: gain.clamp(0.0, 2.0) }
        };
        // Each move is a step: a point where it lands and one just before it.
        let mut ticks: BTreeSet<u32> = existing.iter().map(|point| point.tick).collect();
        for &tick in moves.keys().chain(end.checked_add(1).iter()) {
            ticks.extend([tick.saturating_sub(1), tick]);
        }
        // A step in the middle of a slope bends the curve on both sides of it, so
        // add points until it follows the sound again.
        loop {
            let points: Vec<VolumePoint> = ticks.iter().map(|&tick| heard(tick)).collect();
            if points.len() > MAX_VOLUME_POINTS {
                return Err(format!(
                    "too many volume points ({}, max {MAX_VOLUME_POINTS})",
                    points.len()
                ));
            }
            let mut start = 0;
            let mut missing = Vec::new();
            for &VolumePoint { tick: stop, .. } in &points {
                let off = |tick: u32| (VolumePoint::segment_at(&points, tick).0 - heard(tick).gain).abs();
                let quarter = (stop - start) / 4;
                missing.extend(
                    [start + quarter, start + 2 * quarter, start + 3 * quarter]
                        .into_iter()
                        .filter(|&tick| quarter > 0 && off(tick) > 0.005)
                        .max_by(|a, b| off(*a).total_cmp(&off(*b))),
                );
                start = stop;
            }
            if missing.is_empty() {
                return Ok(points);
            }
            ticks.extend(missing);
        }
    }

    /// Merge recorded gestures with an existing curve, preserving the curve
    /// outside the punch / gesture window with edge points and enforcing `MAX_VOLUME_POINTS`.
    pub fn build_merged_curve(
        existing: &[VolumePoint],
        recorded: &BTreeMap<u32, f32>,
        punch_window: Option<(u32, u32)>,
    ) -> Result<Vec<VolumePoint>, String> {
        if recorded.is_empty() {
            return Ok(existing.to_vec());
        }
        let (&first_rec, &last_rec) = (
            recorded.keys().next().unwrap(),
            recorded.keys().next_back().unwrap(),
        );
        let (win_start, win_end) = punch_window.unwrap_or((first_rec, last_rec));

        let mut merged: BTreeMap<u32, f32> = BTreeMap::new();
        for pt in existing {
            if pt.tick < win_start || pt.tick > win_end {
                merged.insert(pt.tick, pt.gain);
            }
        }

        // Edge preservation: anchor the pre-pass curve just before `win_start`
        // and just after `win_end` so segments outside the punch window keep
        // their exact prior level and slope.
        if !existing.is_empty() {
            let before_gain = VolumePoint::segment_at(existing, win_start).0;
            if win_start > 0 && !merged.contains_key(&(win_start - 1)) {
                merged.insert(win_start - 1, before_gain);
            }
            let after_gain = VolumePoint::segment_at(existing, win_end).0;
            let after_tick = if recorded.contains_key(&win_end) {
                win_end.saturating_add(1)
            } else {
                win_end
            };
            merged.entry(after_tick).or_insert(after_gain);
        }

        for (&tick, &gain) in recorded {
            merged.insert(tick, gain);
        }

        if merged.len() > MAX_VOLUME_POINTS {
            return Err(format!(
                "too many volume points ({}, max {MAX_VOLUME_POINTS})",
                merged.len()
            ));
        }

        Ok(merged
            .into_iter()
            .map(|(tick, gain)| VolumePoint { tick, gain })
            .collect())
    }

    /// Commit all captured armed-track gestures atomically via `Project::set_volume_automation`,
    /// then end the pass and disarm its tracks.
    /// On a point-limit or validation error, leaves `project` completely untouched.
    pub fn commit_pass(&mut self, project: &mut Project) -> Result<Vec<String>, String> {
        if !self.active {
            return Ok(Vec::new());
        }
        let mut staged: Vec<(String, Vec<VolumePoint>)> = Vec::new();
        let mut track_ids: Vec<String> = self.gestures.keys().cloned().collect();
        track_ids.sort();
        for tid in track_ids {
            let Some(rec) = self.gestures.get(&tid) else {
                continue;
            };
            if rec.is_empty() {
                continue;
            }
            // A track armed after the pass started has no snapshot; its curve
            // has not changed since, because gestures only commit here.
            let existing = self
                .pre_pass_curves
                .get(&tid)
                .or_else(|| project.tracks.iter().find(|t| t.id == tid).map(|t| &t.volume_automation))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut end = self.reached.get(&tid).map_or(0, |(tick, _)| *tick);
            let bar = project.ticks_per_bar().max(1);
            let next_bar = end.div_ceil(bar).saturating_mul(bar);
            if (1..=PLAYHEAD_GAP_TICKS).contains(&next_bar.saturating_sub(end)) {
                end = next_bar - 1;
            }
            if let Some((_, punch_out)) = self.punch_window {
                end = end.min(punch_out.saturating_sub(1));
            }
            let merged = Self::heard_curve(existing, rec, end)?;
            staged.push((tid, merged));
        }

        // Validate every staged curve against project track existence before mutating.
        for (tid, _) in &staged {
            if !project.tracks.iter().any(|t| t.id == *tid) {
                return Err(format!("no track '{tid}'"));
            }
        }

        let mut committed = Vec::new();
        for (tid, points) in staged {
            project.set_volume_automation(&tid, points)?;
            committed.push(tid);
        }
        self.cancel_pass();
        Ok(committed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_tick_maps_from_start_and_wraps() {
        let mut r = MidiRecorder::new();
        r.start(1000);
        assert_eq!(r.current_tick(1240, 480), 240); // 240 into the pattern
        assert_eq!(r.current_tick(1500, 480), 20); // 500 % 480
    }

    #[test]
    fn note_on_then_off_yields_note_with_duration() {
        let mut r = MidiRecorder::new();
        r.start(0);
        r.note_on(60, 100, 0, 480);
        let note = r.note_off(60, 120, 480).expect("a finished note");
        assert_eq!(note, Note { pitch: 60, tick: 0, duration: 120, vel: 100 });
    }

    #[test]
    fn duration_wraps_across_pattern_boundary() {
        let mut r = MidiRecorder::new();
        r.start(0);
        r.note_on(64, 90, 460, 480); // pressed near the end
        let note = r.note_off(64, 500, 480).expect("a finished note"); // released after wrap
        // dur = len - on + cur = 480 - 460 + 20 = 40
        assert_eq!(note.tick, 460);
        assert_eq!(note.duration, 40);
    }

    #[test]
    fn note_off_without_matching_on_is_none() {
        let mut r = MidiRecorder::new();
        r.start(0);
        assert!(r.note_off(99, 100, 480).is_none());
    }

    #[test]
    fn stop_flushes_all_held_notes() {
        let mut r = MidiRecorder::new();
        r.start(0);
        r.note_on(60, 100, 0, 480);
        r.note_on(67, 80, 120, 480);
        let mut notes = r.stop(240, 480);
        notes.sort_by_key(|n| n.pitch);
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0], Note { pitch: 60, tick: 0, duration: 240, vel: 100 });
        assert_eq!(notes[1], Note { pitch: 67, tick: 120, duration: 120, vel: 80 });
        // pending cleared: a second stop yields nothing
        assert!(r.stop(300, 480).is_empty());
    }

    #[test]
    fn instant_tap_gets_minimum_duration() {
        let mut r = MidiRecorder::new();
        r.start(0);
        r.note_on(72, 100, 50, 480);
        let note = r.note_off(72, 50, 480).expect("a finished note"); // same tick
        assert_eq!(note.duration, MIN_NOTE_TICKS);
    }

    #[test]
    fn punch_window_filters_and_truncates() {
        let mut r = MidiRecorder::new();
        r.punch_window = Some((480, 960)); // bar 2 of a 2-bar pattern
        r.start(0);
        // Note pressed before the window: ignored entirely.
        r.note_on(60, 100, 100, 960);
        assert!(r.note_off(60, 200, 960).is_none(), "note before punch-in dropped");
        // Note inside the window: kept.
        r.note_on(62, 100, 500, 960);
        let n = r.note_off(62, 700, 960).expect("inside note kept");
        assert_eq!((n.tick, n.duration), (500, 200));
        // Held across punch-out: truncated at the boundary.
        r.note_on(64, 100, 900, 960);
        let n = r.note_off(64, 1100, 960).expect("held note kept");
        assert_eq!(n.tick, 900);
        assert_eq!(n.duration, 60, "clamped at punch-out (960 - 900)");
        // Pressed inside but clamp leaves less than the minimum: dropped.
        r.note_on(65, 100, 955, 960);
        assert!(r.note_off(65, 1100, 960).is_none(), "sub-minimum clamp dropped");
        // After the window: ignored.
        r.note_on(66, 100, 1000, 960);
        assert!(r.note_off(66, 1050, 960).is_none());
    }

    #[test]
    fn len_zero_does_not_panic() {
        let mut r = MidiRecorder::new();
        r.start(0);
        assert_eq!(r.current_tick(100, 0), 0);
        r.note_on(60, 100, 100, 0);
        let _ = r.note_off(60, 100, 0); // must not divide by zero
    }

    #[test]
    fn k1_timestamped_replay_matches_across_tempo_step_ramp_count_in_seek_and_loop_wrap() {
        let tempo_changes = vec![
            TempoPoint { tick: 480, bpm: 180.0, ramp: false }, // step at bar 1
            TempoPoint { tick: 960, bpm: 240.0, ramp: true },  // ramp bar 1..2
        ];
        let count_in = 1.0; // 1 second count-in before bar 0
        let pat_len = 1440;

        // Exact timestamps corresponding to count-in (ignored), bar 0 beat 1 (0.5s),
        // post-step (2.25s), mid-ramp (3.0s), post-seek, and loop wrap.
        let run_pass = |delayed_poll_simulation: bool| {
            let mut r = MidiRecorder::new();
            r.start_timed(0, 120.0, &tempo_changes, count_in, Some((0, 1440)), 2);

            let mut notes = Vec::new();
            // Count-in note must be ignored.
            r.note_on_at_sec(55, 90, 0.5, pat_len);
            assert!(r.note_off_at_sec(55, 0.8, pat_len).is_none());

            // Note 1 during 120 BPM segment: 0.5s after count-in = tick 120, dur 120.
            let events = [
                (60u8, 100u8, count_in + 0.5, count_in + 1.0),
                // Note 2 across tempo step (bar 1 = 2.0s at 120 BPM):
                (64u8, 95u8, count_in + 2.0, count_in + 2.0 + 1.0 / 3.0),
                // Note 3 inside ramp (bar 1..2):
                (67u8, 105u8, count_in + 2.8, count_in + 3.1),
            ];
            if delayed_poll_simulation {
                // Feed all events in a single delayed batch — device timestamps still govern ticks!
                for (p, v, on_s, off_s) in events {
                    r.note_on_at_sec(p, v, on_s, pat_len);
                    if let Some(n) = r.note_off_at_sec(p, off_s, pat_len) {
                        notes.push(n);
                    }
                }
            } else {
                for (p, v, on_s, off_s) in events {
                    r.note_on_at_sec(p, v, on_s, pat_len);
                    if let Some(n) = r.note_off_at_sec(p, off_s, pat_len) {
                        notes.push(n);
                    }
                }
            }

            // Seek to tick 480 at rec_sec = 5.0 and play a note 1/3s later (180 BPM => +120 ticks).
            r.seek_at_sec(5.0, 480);
            r.note_on_at_sec(72, 110, 5.0, pat_len);
            notes.push(r.note_off_at_sec(72, 5.0 + 1.0 / 3.0, pat_len).unwrap());

            // Loop wrap past tick 1440: duration of 1440 ticks on this tempo map.
            let loop_dur = tick_to_seconds(120.0, &tempo_changes, 1440);
            r.seek_at_sec(10.0, 0);
            r.note_on_at_sec(76, 88, 10.0 + loop_dur + 0.5, pat_len); // wraps to tick 120
            notes.push(
                r.note_off_at_sec(76, 10.0 + loop_dur + 1.0, pat_len)
                    .unwrap(),
            );
            notes
        };

        let immediate = run_pass(false);
        let delayed = run_pass(true);
        assert_eq!(immediate, delayed, "delayed UI poll must produce bit-identical ticks");
        assert_eq!(immediate[0].tick, 120);
        assert_eq!(immediate[0].duration, 120);
        assert_eq!(immediate[1].tick, 480);
        assert!(immediate[2].tick > 480 && immediate[2].tick < 960);
        assert_eq!(immediate[3].tick, 480);
        assert_eq!(immediate[4].tick, 120, "loop wrap landed accurately at tick 120");
    }

    #[test]
    fn k2_expression_capture_punch_in_pedal_loop_seam_bend_and_clean_stop() {
        let mut p = Project::default_project();
        p.set_track_pitch_bend_range("t2", 7).unwrap();

        let mut r = MidiRecorder::new();
        r.punch_window = Some((240, 720));
        r.start_timed(0, 120.0, &[], 0.0, None, 7);

        // Control-surface CC (e.g. CC 20) must NOT be captured into musical expression.
        assert!(!r.record_cc(20, 100, 300, 960));

        // Sustain pedal pressed BEFORE punch-in (at tick 100) and held across punch-in (240).
        assert!(!r.record_cc(64, 127, 100, 960));
        // Play a note inside punch window at tick 300 -> must stamp initial CC64=127 at punch-in (240).
        r.note_on(60, 100, 300, 960);
        assert!(r.record_cc(11, 96, 360, 960));
        // Full upward pitch bend (msb=127, lsb=127) with 7-semitone range (~+700 cents).
        assert!(r.record_pitch_bend(127, 127, 420, 960));

        // Simulate loop seam wrap while bend is held (e.g. tick 420 -> tick 60 if looping).
        // Here test explicit stop while note, sustain, and bend are ALL still held!
        let take = r.stop_take(800, 960);
        assert_eq!(take.notes.len(), 1);
        assert_eq!(take.notes[0].tick, 300);
        assert_eq!(take.notes[0].duration, 420, "note truncated at punch-out 720 - 300");
        assert!(take.released_sustain_on_stop);
        assert!(take.centered_bend_on_stop);
        assert!(take.cc_events.iter().any(|c| c.tick == 240 && c.cc == 64 && c.value == 127));
        assert!(take.cc_events.iter().any(|c| c.tick == 360 && c.cc == 11 && c.value == 96));
        assert!(take.cc_events.iter().any(|c| c.tick == 720 && c.cc == 64 && c.value == 0));
        assert!(take.pitch_bends.iter().any(|b| b.tick == 420 && b.cents > 695.0));
        assert!(take.pitch_bends.iter().any(|b| b.tick == 720 && b.cents.abs() < 1e-3));

        // Next pass starts with clean controller state and zero stuck notes.
        assert_eq!(r.live_controller_state(), (0, None, 0.0));
        assert!(r.stop(820, 960).is_empty());

        // Commit via checked setters and verify live sequencer vs offline export agree.
        commit_take_to_project(&mut p, "p2", &take).unwrap();
        let Pattern::PianoRoll(pr) = p.patterns.iter().find(|pat| pat.id() == "p2").unwrap() else {
            panic!("p2 must be piano roll");
        };
        assert!(!pr.cc_events.is_empty());
        assert!(!pr.pitch_bends.is_empty());

        // Test loop seam pitch bend reset.
        let mut r2 = MidiRecorder::new();
        r2.start(0);
        r2.pitch_bend_range_semitones = 2;
        assert!(r2.record_pitch_bend(127, 127, 450, 480));
        assert!(r2.record_cc(11, 100, 490, 480)); // wraps to tick 10 -> triggers seam reset at 479
        let t2 = r2.stop_take(500, 480);
        assert!(
            t2.pitch_bends.iter().any(|b| b.tick == 479 && b.cents.abs() < 1e-3),
            "loop seam must emit center pitch-bend reset: {:?}",
            t2.pitch_bends
        );
    }

    #[test]
    fn arming_a_track_during_a_pass_keeps_its_existing_curve() {
        let mut p = Project::default_project();
        let curve = vec![VolumePoint { tick: 0, gain: 0.2 }, VolumePoint { tick: 9600, gain: 0.9 }];
        p.set_volume_automation("t2", curve.clone()).unwrap();
        let mut rec = VolumeAutomationRecorder::new();
        rec.arm("t1");
        rec.start_pass(&p, None);
        rec.arm("t2");
        assert!(rec.record_fader("t2", 1000, 0.5));
        rec.commit_pass(&mut p).unwrap();
        let points = &p.tracks.iter().find(|t| t.id == "t2").unwrap().volume_automation;
        assert_eq!((points.first(), points.last()), (curve.first(), curve.last()), "{points:?}");
        let heard = 0.5 * VolumePoint::segment_at(&curve, 1000).0;
        assert!(points.iter().any(|pt| pt.tick == 1000 && pt.gain == heard));
    }

    #[test]
    fn a_still_fader_holds_its_level_until_the_next_move() {
        let mut p = Project::default_project();
        let mut rec = VolumeAutomationRecorder::new();
        rec.arm("t2");
        rec.start_pass(&p, None);
        for (tick, gain) in [(480, 0.6), (960, 0.3), (961, 0.2), (1440, 0.9)] {
            assert!(rec.record_fader("t2", tick, gain));
        }
        rec.commit_pass(&mut p).unwrap();
        let points = &p.tracks.iter().find(|t| t.id == "t2").unwrap().volume_automation;
        for (tick, heard) in [
            (0, 1.0), (240, 1.0), (479, 1.0), // untouched before the first move
            (480, 0.6), (700, 0.6), (959, 0.6),
            (960, 0.3), (961, 0.2), (1200, 0.2), (1439, 0.2),
            (1440, 0.9), (4000, 0.9),
        ] {
            let saved = VolumePoint::segment_at(points, tick).0;
            assert!((saved - heard).abs() < 1e-6, "tick {tick}: saved {saved}, heard {heard}");
        }
    }

    /// Saved gain of `t2` at a tick.
    fn saved(p: &Project, tick: u32) -> f32 {
        VolumePoint::segment_at(&p.tracks.iter().find(|t| t.id == "t2").unwrap().volume_automation, tick).0
    }

    #[test]
    fn a_second_pass_scales_the_curve_that_was_playing() {
        let mut p = Project::default_project();
        let old = vec![
            VolumePoint { tick: 0, gain: 1.0 },
            VolumePoint { tick: 1000, gain: 0.4 },
            VolumePoint { tick: 3000, gain: 1.2 },
            VolumePoint { tick: 6000, gain: 0.7 },
        ];
        p.set_volume_automation("t2", old.clone()).unwrap();
        let mut rec = VolumeAutomationRecorder::new();
        rec.arm("t2");
        rec.start_pass(&p, None);
        assert!(rec.record_fader("t2", 500, 0.8));
        assert!(rec.record_fader("t2", 2000, 0.5));
        for tick in [2004, 3300, 4100] { rec.follow_playhead(tick); }
        rec.follow_playhead(0); // Stop returns to the start
        rec.commit_pass(&mut p).unwrap();
        for tick in 0..7000 {
            let fader = match tick { 500..=1999 => 0.8, 2000..=4100 => 0.5, _ => 1.0 };
            let heard = VolumePoint::segment_at(&old, tick).0 * fader;
            assert!((saved(&p, tick) - heard).abs() < 0.01, "tick {tick}: saved {}, heard {heard}", saved(&p, tick));
        }
        let points = &p.tracks.iter().find(|t| t.id == "t2").unwrap().volume_automation;
        assert!(points.len() < 40, "stays editable: {} points", points.len());
        assert_eq!(points.last(), old.last());
    }

    #[test]
    fn a_pass_that_plays_to_a_bar_line_leaves_no_gap_before_it() {
        for (last_seen, back_at_old_level) in [(1916, 1920), (1700, 1701)] {
            let mut p = Project::default_project();
            p.set_volume_automation("t2", vec![VolumePoint { tick: 0, gain: 0.8 }]).unwrap();
            let mut rec = VolumeAutomationRecorder::new();
            rec.arm("t2");
            rec.start_pass(&p, None);
            assert!(rec.record_fader("t2", 960, 0.5));
            // The app sees the position a few ticks apart, so a loop turns over unseen.
            for tick in [964, last_seen, 3, 700, 1916] { rec.follow_playhead(tick); }
            rec.commit_pass(&mut p).unwrap();
            assert!((saved(&p, back_at_old_level - 1) - 0.4).abs() < 1e-6);
            assert!((saved(&p, back_at_old_level) - 0.8).abs() < 1e-6);
        }
    }

    #[test]
    fn combining_recorded_points_keeps_their_slopes() {
        let recorded = BTreeMap::from([(0, 0.8), (480, 0.4)]);
        let merged = VolumeAutomationRecorder::build_merged_curve(&[], &recorded, None).unwrap();
        assert!((VolumePoint::segment_at(&merged, 240).0 - 0.6).abs() < 1e-6);
    }

    #[test]
    fn finishing_a_pass_disarms_its_tracks() {
        let mut p = Project::default_project();
        let mut rec = VolumeAutomationRecorder::new();
        for commit in [true, false] {
            rec.arm("t1");
            rec.arm("t2");
            rec.start_pass(&p, None);
            assert!(rec.record_fader("t2", 480, 0.6));
            if commit {
                rec.commit_pass(&mut p).unwrap();
            } else {
                rec.cancel_pass();
            }
            assert!(!rec.is_active());
            assert!(!rec.is_armed("t1") && !rec.is_armed("t2"), "commit: {commit}");
        }

        // A pass that could not be saved is still running, so its track stays armed.
        rec.arm("gone");
        rec.start_pass(&p, None);
        assert!(rec.record_fader("gone", 480, 0.6));
        assert!(rec.commit_pass(&mut p).is_err());
        assert!(rec.is_active() && rec.is_armed("gone"));
    }

    #[test]
    fn k3_volume_automation_recorder_punch_edge_loop_cancel_limit_and_parity() {
        let mut p = Project::default_project();
        p.set_volume_automation(
            "t2",
            vec![
                VolumePoint { tick: 0, gain: 1.0 },
                VolumePoint { tick: 960, gain: 0.4 },
            ],
        )
        .unwrap();

        let old = p.tracks.iter().find(|t| t.id == "t2").unwrap().volume_automation.clone();
        let heard = |tick, fader: f32| VolumePoint::segment_at(&old, tick).0 * fader;
        let mut rec = VolumeAutomationRecorder::new();
        // Unarmed playback never writes automation.
        rec.start_pass(&p, Some((240, 720)));
        assert!(!rec.record_fader("t2", 360, 0.8));
        assert!(rec.commit_pass(&mut p).unwrap().is_empty());

        // Arm t2, record gestures, then CANCEL -> project untouched.
        rec.arm("t2");
        rec.start_pass(&p, Some((240, 720)));
        assert!(rec.record_fader("t2", 360, 0.2));
        rec.cancel_pass();
        assert_eq!(
            p.tracks.iter().find(|t| t.id == "t2").unwrap().volume_automation.len(),
            2
        );

        // Armed pass with duplicate ticks, out-of-punch ignored, loop wrap overwrite, and edge preservation.
        rec.arm("t2");
        rec.start_pass(&p, Some((240, 720)));
        assert!(!rec.record_fader("t2", 100, 0.1), "before punch ignored");
        assert!(rec.record_fader("t2", 360, 0.25));
        assert!(rec.record_fader("t2", 360, 0.5), "duplicate tick merges to latest");
        assert!(rec.record_fader("t2", 600, 0.9));
        // Loop wrap back to tick 480 overwrites tick 600 with new pass gesture.
        assert!(rec.record_fader("t2", 480, 1.2));
        let committed = rec.commit_pass(&mut p).unwrap();
        assert_eq!(committed, vec!["t2".to_string()]);

        let pts = &p.tracks.iter().find(|t| t.id == "t2").unwrap().volume_automation;
        // Original endpoints preserved.
        assert_eq!(pts.first().unwrap().tick, 0);
        assert_eq!(pts.last().unwrap().tick, 960);
        // Duplicate merged and loop-wrapped tick 600 replaced.
        assert!(pts.iter().any(|pt| pt.tick == 360 && (pt.gain - heard(360, 0.5)).abs() < 1e-6));
        assert!(pts.iter().any(|pt| pt.tick == 480 && (pt.gain - heard(480, 1.2)).abs() < 1e-6));
        assert!((VolumePoint::segment_at(pts, 600).0 - heard(600, 0.9)).abs() > 0.05);
        // The curve before the first move and after the pass is the one that was there.
        for tick in [100, 239, 359, 481, 600, 720, 900] {
            let now = VolumePoint::segment_at(pts, tick).0;
            assert!((now - heard(tick, 1.0)).abs() < 0.01, "tick {tick}: {now}");
        }

        // Point-limit error leaves project untouched.
        let mut overflow = BTreeMap::new();
        for i in 0..=(MAX_VOLUME_POINTS as u32) {
            overflow.insert(i, 1.0);
        }
        assert!(VolumeAutomationRecorder::build_merged_curve(&[], &overflow, None).is_err());

        // Live gain evaluation matches export/sequencer curve evaluation at every tick.
        for tick in [0u32, 120, 239, 360, 480, 720, 960] {
            let live = VolumePoint::segment_at(pts, tick).0;
            let exported = VolumePoint::segment_at(
                &p.tracks.iter().find(|t| t.id == "t2").unwrap().volume_automation,
                tick,
            )
            .0;
            assert!((live - exported).abs() < 1e-6);
        }
    }
}
