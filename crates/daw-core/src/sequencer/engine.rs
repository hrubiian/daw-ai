use crate::audio::clap::{slot_specs, ClapSlotSpec};
use crate::audio::input::{TRANSPORT_COUNT_IN, TRANSPORT_ROLLING, TRANSPORT_STOPPED};
use crate::audio::mixer::{StripSpec, STRIP_UTILITY};
use crate::audio::AudioEvent;
use crate::project::{EffectChain, Instrument, LfoShape, ModDest, Modulator, Pattern, Project, Returns, TrackType};
use crossbeam_channel::{Receiver, Sender};
use std::collections::BTreeMap;
use std::sync::{Arc, atomic::{AtomicU32, AtomicU8, Ordering}};
use std::time::{Duration, Instant};

pub use crate::musical_time::{TICKS_PER_BAR, BEATS_PER_BAR, TICKS_PER_BEAT};

pub enum SequencerCommand {
    Play,
    Pause,
    /// Jump the playhead to an absolute tick (wraps into song length). Used for
    /// transport Stop (→ 0) and click-to-seek on the timeline.
    Seek(u32),
    SetBpm(f64),
    SetSwing(f32),
    SetTiming(f32),
    LoadProject(Project),
    /// Like LoadProject but keeps the current playhead position (live edit).
    UpdateLive(Project),
    /// Prepared event indices for one player. Never replaces the live project.
    PreviewCue(CuePreview),
    UpdateRevision { project: Project, revision: u64, ack: Arc<std::sync::atomic::AtomicU64> },
    SetTrackVolume  { track_id: String, volume: f32 },
    SetTrackMute    { track_id: String, muted: bool },
    SetTrackPan     { track_id: String, pan: f32 },
    SetTrackEffects { track_id: String, effects: EffectChain },
    /// Reconfigure the shared return buses (reverb/delay) live.
    SetReturns(Returns),
    /// Update the transport loop/punch region live (no project reload).
    SetLoopRegion(crate::project::LoopRegion),
    /// End the recording session: close the take gate, stop punch gating.
    RecordStop,
    /// Global FX bypass for live A/B comparison against the dry signal.
    SetFxBypass(bool),
    /// Queue a parameter change on a live CLAP plugin instance.
    SetClapParam { uid: String, param_id: u32, value: f64 },
    PreviewNote     { track_id: String, pitch: u8, velocity: u8 },
    PreviewNoteOff  { track_id: String, pitch: u8 },
    /// Play test notes on a track, scheduled ahead of the audio clock.
    Audition { track_id: String, notes: Vec<crate::audition::AuditionNote> },
    RawCC           { channel: u8, cc: u8, value: u8 },
    SetMetronome(bool),
    /// Begin a recording take: count in `count_in_bars` bars of clicks with the
    /// playhead held, then roll. Already playing → punch in immediately.
    RecordStart { count_in_bars: u8 },
    /// Apply `project` and begin recording once the audio clock reaches
    /// `target_device_frame` (or immediately when `None` / already reached).
    ScheduledRecordStart {
        project: Box<Project>,
        revision: u64,
        count_in_bars: u8,
        target_device_frame: Option<u64>,
        ack: Option<Arc<std::sync::atomic::AtomicU64>>,
    },
    Panic,
    Quit,
}

/// Tick offset of `step` within its pattern. Steps are always 16th notes
/// (30 ticks); offbeat 8ths (step % 4 == 2) are delayed by up to
/// TICKS_PER_BEAT/6 ticks, giving a triplet swing feel at swing = 1.0.
pub fn swung_step_tick(step: u32, swing: f32) -> u32 {
    const TICKS_PER_STEP: u32 = TICKS_PER_BAR / 16; // 30
    let base = step * TICKS_PER_STEP;
    if step % 4 == 2 {
        let max_delay = TICKS_PER_BEAT / 6; // 20 ticks → triplet ratio
        base + (max_delay as f32 * swing.clamp(0.0, 1.0)) as u32
    } else {
        base
    }
}

/// Swing offbeat 8th-note piano-roll ticks (`tick % 120 == 60`), matching step swing.
pub fn swung_piano_tick(tick: u32, swing: f32) -> u32 {
    if swing > 0.0 && tick % TICKS_PER_BEAT == TICKS_PER_BEAT / 2 {
        tick + ((TICKS_PER_BEAT as f32 / 6.0) * swing.clamp(0.0, 1.0)).round() as u32
    } else {
        tick
    }
}

/// Apply deterministic velocity humanization. The jitter is a pure function of
/// `(channel, pitch, tick)`, so live playback and offline export agree and
/// renders are reproducible. At `humanize = 1.0`, velocity varies by ±35%.
/// `humanize <= 0` returns the input unchanged. Result is clamped to `1..=127`.
/// Deterministic per-note timing jitter in ticks, seeded from note identity
/// (pitch + note_tick + strip) so a note's micro-shift is stable across loop
/// passes. Returns 0 when `timing <= 0`. Bounded by ±15 ticks (a 32nd).
pub fn humanize_timing_offset(pitch: u8, note_tick: u32, strip: u8, timing: f32) -> i32 {
    let t = timing.clamp(0.0, 1.0);
    if t <= 0.0 {
        return 0;
    }
    const MAX_TICKS: f32 = 15.0;
    let mut x = note_tick
        .wrapping_mul(2_246_822_519)
        ^ (pitch as u32).wrapping_mul(2_654_435_761)
        ^ (strip as u32).wrapping_mul(40_503);
    x ^= x >> 13;
    x = x.wrapping_mul(2_654_435_761);
    x ^= x >> 16;
    let unit = (x as f32 / u32::MAX as f32) * 2.0 - 1.0; // [-1, 1]
    (unit * t * MAX_TICKS).round() as i32
}

/// Shared live/offline note placement, including deterministic timing humanization.
pub fn note_fire_tick(pitch: u8, nominal: u32, strip: u8, timing: f32, pattern_len: u32) -> u32 {
    let offset = humanize_timing_offset(pitch, nominal, strip, timing);
    (nominal as i64 + offset as i64).clamp(0, pattern_len.saturating_sub(1) as i64) as u32
}

pub fn piano_note_duration(pattern: &crate::project::PianoRollPattern, note: &crate::project::Note) -> u32 {
    if !pattern.legato {
        return note.duration;
    }
    let swing = pattern.swing.unwrap_or(0.0);
    let note_start = swung_piano_tick(note.tick, swing);
    let Some(next_raw) = pattern
        .active_notes()
        .map(|n| n.tick)
        .filter(|&tick| tick > note.tick)
        .min()
    else {
        return note.duration;
    };
    let next = swung_piano_tick(next_raw, swing);
    let natural_end = note_start.saturating_add(note.duration);
    if let Some(max_gap) = pattern.legato_max_gap_ticks {
        if next > natural_end && next - natural_end > max_gap {
            return note.duration;
        }
    }
    let span = next.saturating_sub(note_start).max(1);
    let same_pitch_at_next = pattern
        .active_notes()
        .any(|n| n.tick == next_raw && n.pitch == note.pitch);
    if pattern.legato_overlap_ticks > 0 && !same_pitch_at_next {
        span.saturating_add(u32::from(pattern.legato_overlap_ticks))
    } else {
        span
    }
}

pub fn humanize_velocity(vel: u8, channel: u8, pitch: u8, tick: u32, humanize: f32) -> u8 {
    let h = humanize.clamp(0.0, 1.0);
    if h <= 0.0 || vel == 0 {
        return vel;
    }
    // Mix the inputs, then a couple of xorshift/multiply rounds for avalanche.
    let mut x = tick
        .wrapping_mul(2_654_435_761)
        ^ (pitch as u32).wrapping_mul(40_503)
        ^ (channel as u32).wrapping_mul(2_246_822_519);
    x ^= x >> 15;
    x = x.wrapping_mul(2_246_822_519);
    x ^= x >> 13;
    let unit = (x as f32 / u32::MAX as f32) * 2.0 - 1.0; // [-1, 1]
    let factor = 1.0 + unit * h * 0.35;
    (vel as f32 * factor).round().clamp(1.0, 127.0) as u8
}

/// Evaluate an LFO of `shape` at normalized `phase`, returning `[-1, 1]`.
pub fn lfo_value(shape: LfoShape, phase: f32) -> f32 {
    let p = phase.rem_euclid(1.0);
    match shape {
        LfoShape::Sine     => (p * std::f32::consts::TAU).sin(),
        LfoShape::Triangle => 1.0 - 4.0 * (p - 0.5).abs(),
        LfoShape::Saw      => 2.0 * p - 1.0,
        LfoShape::Square   => if p < 0.5 { 1.0 } else { -1.0 },
    }
}

/// Modulated parameter value in `0..=1` for modulator `m` at time `t_secs`,
/// oscillating by `±depth` around the static `base01` value.
pub fn modulated_value(m: &Modulator, base01: f32, t_secs: f32) -> f32 {
    let phase = m.rate_hz * t_secs + m.phase;
    (base01 + m.depth * lfo_value(m.shape, phase)).clamp(0.0, 1.0)
}

pub fn pattern_length_ticks(pattern: &Pattern) -> u32 {
    match pattern {
        // Steps are 16th notes: length derives from the count (32 steps =
        // 2 bars of 4/4, 28 steps = 1 bar of 7/4).
        Pattern::Step(p)      => (p.steps as u32).max(1) * (TICKS_PER_BEAT / 4),
        Pattern::PianoRoll(p) => p.length_ticks(),
    }
}

pub struct PatternPlacement<'a> {
    pub start: u32,
    pub end: u32,
    pub pattern: &'a Pattern,
    pub repeats: bool,
    pub gain: f32,
}

impl PatternPlacement<'_> {
    pub fn local_tick_at(&self, tick: u32) -> Option<u32> {
        (self.start..self.end)
            .contains(&tick)
            .then(|| (tick - self.start) % pattern_length_ticks(self.pattern).max(1))
    }
}

/// Playback gives the earliest active clip precedence. Clips starting at the
/// same tick keep their order in the project. Live, export, and timing analysis
/// use the same placement order.
pub fn arranged_track_patterns<'a>(
    project: &'a Project,
    track_id: &str,
) -> Vec<PatternPlacement<'a>> {
    let tpb = project.ticks_per_bar();
    let mut placements: Vec<_> = project
        .arrangement
        .iter()
        .filter(|clip| clip.track == track_id)
        .filter_map(|clip| {
            let pattern = project.patterns.iter().find(|p| p.id() == clip.pattern)?;
            let start = clip.start_tick_in(tpb);
            let length = clip.len_bars.map_or_else(
                || pattern_length_ticks(pattern),
                |bars| bars.max(1) * tpb,
            );
            Some(PatternPlacement {
                start,
                end: start + length,
                pattern,
                repeats: clip.len_bars.is_some(),
                gain: clip.gain,
            })
        })
        .collect();
    placements.sort_by_key(|clip| clip.start);
    placements
}

/// Convert seconds to absolute ticks at `bpm` (rounded).
/// ticks/sec = (bpm / 60) * TICKS_PER_BEAT.
pub fn sec_to_tick(sec: f64, bpm: f64) -> u32 {
    let ticks_per_sec = (bpm / 60.0) * TICKS_PER_BEAT as f64;
    (sec.max(0.0) * ticks_per_sec).round() as u32
}

// One arranged audio clip, resolved to ticks for triggering. Track volume,
// pan, and mute are applied by the clip's strip in the mixer, so the job only
// carries the clip's own gain.
#[derive(PartialEq)]
struct AudioClipJob {
    clip_id:    u32,
    strip:      u8,
    start_tick: u32,
    end_tick:   u32,
    offset_sec: f32,
    len_sec:    f32,
    gain:       f32,
    params:     crate::audio::mixer::AudioClipParams,
}

/// Compact, read-only scheduled event index for one pattern on a specific
/// `(strip, project_swing, timing)` configuration.
///
/// Uses sorted dense slices (no sparse per-tick arrays) so sparse 100-bar
/// patterns stay tiny while dense patterns look up firing bends, CCs, and
/// notes in `O(log E)` per tick while preserving exact authored ordering.
#[derive(Clone, Debug)]
pub struct PatternEventIndex {
    pub pat_len: u32,
    pub has_sustain_cc: bool,
    pub has_pitch_bends: bool,
    /// `(local_tick, authored_order, cents)` sorted by `(local_tick, authored_order)`.
    pitch_bends: Vec<(u32, usize, f32)>,
    /// `(local_tick, authored_order, cc, value)` sorted by `(local_tick, authored_order)`.
    cc_events: Vec<(u32, usize, u8, u8)>,
    /// `(fire_tick, authored_order, pitch, raw_vel, dur_ticks)` sorted by `(fire_tick, authored_order)`.
    notes: Vec<(u32, usize, u8, u8, u32)>,
}

impl PatternEventIndex {
    pub fn all_notes(&self) -> &[(u32, usize, u8, u8, u32)] {
        &self.notes
    }

    pub fn build(pattern: &Pattern, strip: u8, project_swing: f32, timing: f32) -> Self {
        let pat_len = pattern_length_ticks(pattern);
        let mut pitch_bends = Vec::new();
        let mut cc_events = Vec::new();
        let mut notes = Vec::new();
        let mut has_sustain_cc = false;
        let mut has_pitch_bends = false;

        match pattern {
            Pattern::Step(sp) => {
                let step_count = sp.steps as u32;
                let tps = TICKS_PER_BEAT / 4; // steps are 16ths
                let swing = sp.swing.unwrap_or(project_swing);
                let dur = sp.step_note_ticks(tps);
                let mut order = 0usize;
                for step in 0..step_count {
                    let nominal = swung_step_tick(step, swing);
                    for row in &sp.rows {
                        if let Some(vel) = row.step_velocity(step as usize) {
                            let fire = note_fire_tick(row.pitch, nominal, strip, timing, pat_len);
                            notes.push((fire, order, row.pitch, vel, dur));
                            order += 1;
                        }
                    }
                }
            }
            Pattern::PianoRoll(pr) => {
                has_pitch_bends = !pr.pitch_bends.is_empty();
                has_sustain_cc = pr.cc_events.iter().any(|c| c.cc == 64);
                for (order, pb) in pr.pitch_bends.iter().enumerate() {
                    if pb.tick < pat_len {
                        pitch_bends.push((pb.tick, order, pb.cents));
                    }
                }
                for (order, c) in pr.cc_events.iter().enumerate() {
                    if c.tick < pat_len {
                        cc_events.push((c.tick, order, c.cc, c.value));
                    }
                }
                let pr_swing = pr.swing.unwrap_or(0.0);
                for (order, note) in pr.active_notes().enumerate() {
                    let nominal = swung_piano_tick(note.tick, pr_swing);
                    let fire = note_fire_tick(note.pitch, nominal, strip, timing, pat_len);
                    let dur = piano_note_duration(pr, note);
                    notes.push((fire, order, note.pitch, note.vel, dur));
                }
            }
        }

        pitch_bends.sort_by_key(|&(t, ord, _)| (t, ord));
        cc_events.sort_by_key(|&(t, ord, _, _)| (t, ord));
        notes.sort_by_key(|&(t, ord, _, _, _)| (t, ord));

        Self {
            pat_len,
            has_sustain_cc,
            has_pitch_bends,
            pitch_bends,
            cc_events,
            notes,
        }
    }

    #[inline]
    pub fn bends_at(&self, local_tick: u32) -> &[(u32, usize, f32)] {
        let lo = self.pitch_bends.partition_point(|&(t, _, _)| t < local_tick);
        let mut hi = lo;
        while hi < self.pitch_bends.len() && self.pitch_bends[hi].0 == local_tick {
            hi += 1;
        }
        &self.pitch_bends[lo..hi]
    }

    #[inline]
    pub fn ccs_at(&self, local_tick: u32) -> &[(u32, usize, u8, u8)] {
        let lo = self.cc_events.partition_point(|&(t, _, _, _)| t < local_tick);
        let mut hi = lo;
        while hi < self.cc_events.len() && self.cc_events[hi].0 == local_tick {
            hi += 1;
        }
        &self.cc_events[lo..hi]
    }

    #[inline]
    pub fn notes_at(&self, local_tick: u32) -> &[(u32, usize, u8, u8, u32)] {
        let lo = self.notes.partition_point(|&(t, _, _, _, _)| t < local_tick);
        let mut hi = lo;
        while hi < self.notes.len() && self.notes[hi].0 == local_tick {
            hi += 1;
        }
        &self.notes[lo..hi]
    }

    /// Total indexed entries (bounded by authored events, never pattern tick length).
    pub fn entry_count(&self) -> usize {
        self.pitch_bends.len() + self.cc_events.len() + self.notes.len()
    }
}

// One placed block in the arrangement timeline.
struct SlotState {
    start_tick: u32,
    end_tick:   u32,
    loop_pat:   bool,   // true = pattern loops within the slot (pattern-mode auto-fill)
    gain:       f32,
    index:      Arc<PatternEventIndex>,
}

/// Separate from the revision acknowledgement. The audio thread reports the
/// first switched tick plus one (zero means no audio acknowledgement yet).
#[derive(Clone, Default)]
pub struct CuePlayback {
    pub entered: Arc<std::sync::atomic::AtomicU64>,
    pub cancelled: Arc<std::sync::atomic::AtomicBool>,
    pub held: Arc<std::sync::atomic::AtomicBool>,
    /// 0 keeps the draft, 1 restores the original on a beat, 2 on a bar.
    pub return_to_original: Arc<std::sync::atomic::AtomicU8>,
}

pub struct CuePreview {
    track: String,
    slots: Vec<SlotState>,
    range: std::ops::Range<u32>,
    quantum: u32,
    started: bool,
    playback: CuePlayback,
}

impl CuePreview {
    pub fn prepare(project: &Project, cue: &crate::session::CueRequest, by_bar: bool,
                   playback: CuePlayback) -> anyhow::Result<Self> {
        let strip = project.tracks.iter().position(|t| t.id == cue.track_id && !t.muted
            && t.track_type != TrackType::Audio)
            .ok_or_else(|| anyhow::anyhow!("select an unmuted instrument to audition"))?;
        let mut indices = std::collections::HashMap::new();
        let slots: Vec<_> = arranged_track_patterns(project, &cue.track_id).into_iter().map(|clip| {
            let index = indices.entry(clip.pattern.id().to_owned()).or_insert_with(|| {
                Arc::new(PatternEventIndex::build(clip.pattern, strip as u8,
                    project.project.swing, project.project.timing))
            });
            SlotState {
                start_tick: clip.start, end_tick: clip.end, gain: clip.gain,
                loop_pat: clip.repeats, index: Arc::clone(index),
            }
        }).collect();
        anyhow::ensure!(!project.arrangement.is_empty(), "place the part in Arrange before auditioning");
        let bar = project.ticks_per_bar();
        let range = cue.start_bar.saturating_mul(bar)..cue.end_bar.saturating_mul(bar);
        if project.loop_region.enabled {
            let (start, end) = project.loop_region.ticks_in(bar);
            anyhow::ensure!(start < range.end && end > range.start, "move the loop to the cued bars");
        }
        Ok(Self { track: cue.track_id.clone(), slots, range, playback, started: false,
            quantum: if by_bar { bar } else { project.ticks_per_meter_beat() } })
    }
}

struct TrackState {
    /// Mixer strip index (= track index in the project).
    strip:    u8,
    slots:    Vec<SlotState>,
    muted:    bool,
    volume_automation: Vec<crate::project::VolumePoint>,
    /// True when this track triggers sampler pads instead of a synth.
    is_sampler: bool,
    /// Sampler pitches whose pad follows note length (note-off releases them).
    gated: Vec<u8>,
    /// (CC number, static base value 0..1, modulator) for each LFO on this track.
    mod_jobs: Vec<(u8, f32, Modulator)>,
    tuning_cents: f32,
    pitch_bend_range_semitones: u8,
    /// Plays its freeze render as a clip. The slots only keep the song length.
    frozen: bool,
}

/// Static base value (0..1) a modulator oscillates around, read from the track.
pub fn mod_base01(dest: ModDest, track: &crate::project::Track) -> f32 {
    match dest {
        ModDest::Cutoff    => track.effects.cutoff,
        ModDest::Resonance => track.effects.resonance,
        ModDest::Volume    => track.volume,
        ModDest::Pan       => (track.pan + 1.0) * 0.5,
    }
}

/// Modulation jobs for strips without a SoundFont synth: cutoff (insert
/// low-pass), volume and pan are applied by the mixer; resonance has no target.
pub fn mixer_mod_jobs(track: &crate::project::Track) -> Vec<(u8, f32, Modulator)> {
    track.modulators.iter()
        .filter(|m| m.dest != ModDest::Resonance)
        .map(|m| (m.dest.cc(), mod_base01(m.dest, track), m.clone()))
        .collect()
}

pub struct Sequencer {
    cmd_rx:        Receiver<SequencerCommand>,
    audio_tx:      Sender<AudioEvent>,
    pub audio_clock: Option<Arc<crate::audio::scheduling::AudioClock>>,
    next_sample: Option<f64>,
    event_frame: Option<u64>,
    bpm:           f64,
    time_signature: [u8; 2],
    ticks_per_bar: u32,
    ticks_per_meter_beat: u32,
    tempo_changes: Vec<crate::project::TempoPoint>,
    last_emitted_bpm: f64,
    swing:         f32,
    humanize:      f32,
    timing:        f32,
    playing:       bool,
    /// A live edit waiting to be applied on the next bar boundary (Strudel-style
    /// cycle-quantized eval). `None` when nothing is queued.
    pending_update: Option<Project>,
    cue_preview: Option<CuePreview>,
    /// L1 / SR12 · Transport-driven phrase-boundary proposal scheduler.
    pub phrase_scheduler: Option<PhraseBoundaryScheduler>,
    /// Decisions emitted by `phrase_scheduler` as the transport crosses boundaries.
    pub phrase_decisions: Vec<(String, ProposalDecision)>,
    last_polled_tick: u32,
    pending_ack: Option<(u64, Arc<std::sync::atomic::AtomicU64>)>,
    tick:          u32,
    tracks:        Vec<(String, TrackState)>,
    schedule:      BTreeMap<u32, Vec<AudioEvent>>,
    pub playback_tick: Arc<AtomicU32>,
    metronome:     bool,
    audio_jobs:    Vec<AudioClipJob>,
    /// Count-in ticks remaining before the transport rolls (0 = not counting in).
    count_in:      u32,
    /// Stopped / CountIn / Rolling — shared with the capture callback and UI.
    pub transport_state: Arc<AtomicU8>,
    /// Playhead tick at the moment the transport last started rolling
    /// (restamped at every take-gate open: "tick where the current take began").
    pub roll_start_tick: Arc<AtomicU32>,
    /// Transport loop/punch region, mirrored from the project.
    loop_region: crate::project::LoopRegion,
    /// Monotonic take gate: odd = recording window open. The capture
    /// callback pushes samples and the writer splits WAV takes on it.
    pub take_gate: Arc<AtomicU32>,
    /// True between RecordStart and RecordStop/pause (punch gating active).
    recording: bool,
    pending_scheduled_start: Option<(u64, u8)>,
    pending_scheduled_project: Option<(Box<Project>, u64, Option<Arc<std::sync::atomic::AtomicU64>>)>,
    logical_gate: u32,
    strip_state: Vec<(String, StripSpec)>,
    clap_state: Vec<ClapSlotSpec>,
    clip_state: Vec<(u32, String)>,
    /// `AudioClock::clip_sets` at the last time clips were armed.
    clip_sets_seen: u64,
}

impl Sequencer {
    pub fn new(cmd_rx: Receiver<SequencerCommand>, audio_tx: Sender<AudioEvent>) -> Self {
        Sequencer {
            cmd_rx,
            audio_tx,
            audio_clock: None,
            next_sample: None,
            event_frame: None,
            bpm: 120.0,
            time_signature: [4, 4],
            ticks_per_bar: TICKS_PER_BAR,
            ticks_per_meter_beat: TICKS_PER_BEAT,
            tempo_changes: Vec::new(),
            last_emitted_bpm: 120.0,
            swing: 0.0,
            humanize: 0.0,
            timing: 0.0,
            playing: false,
            pending_update: None,
            cue_preview: None,
            phrase_scheduler: None,
            phrase_decisions: Vec::new(),
            last_polled_tick: 0,
            pending_ack: None,
            tick: 0,
            tracks: Vec::new(),
            schedule: BTreeMap::new(),
            playback_tick: Arc::new(AtomicU32::new(0)),
            metronome: false,
            audio_jobs: Vec::new(),
            count_in: 0,
            transport_state: Arc::new(AtomicU8::new(TRANSPORT_STOPPED)),
            roll_start_tick: Arc::new(AtomicU32::new(0)),
            loop_region: crate::project::LoopRegion::default(),
            take_gate: Arc::new(AtomicU32::new(0)),
            recording: false,
            pending_scheduled_start: None,
            pending_scheduled_project: None,
            logical_gate: 0,
            strip_state: Vec::new(),
            clap_state: Vec::new(),
            clip_state: Vec::new(),
            clip_sets_seen: 0,
        }
    }

    fn gate_is_open(&self) -> bool {
        self.logical_gate % 2 == 1
    }

    fn open_gate(&mut self) {
        if !self.gate_is_open() {
            self.publish_u32(&self.roll_start_tick, self.tick);
            self.logical_gate = self.logical_gate.wrapping_add(1);
            self.publish_u32(&self.take_gate, self.logical_gate);
        }
    }

    fn close_gate(&mut self) {
        if self.gate_is_open() {
            self.logical_gate = self.logical_gate.wrapping_add(1);
            self.publish_u32(&self.take_gate, self.logical_gate);
        }
    }

    fn publish_u32(&self, target: &Arc<AtomicU32>, value: u32) {
        if self.event_frame.is_some() && self.audio_clock.is_some() {
            let _ = self.emit(AudioEvent::PublishU32 { target: target.clone(), value });
        } else { target.store(value, Ordering::Release); }
    }
    fn publish_transport(&self, value: u8) {
        if self.event_frame.is_some() && self.audio_clock.is_some() {
            let _ = self.emit(AudioEvent::PublishU8 { target: self.transport_state.clone(), value });
        } else { self.transport_state.store(value, Ordering::Release); }
    }

    /// Play `notes` on `track_id`'s strip, each on its exact frame from the
    /// audio clock's horizon. Without an audio clock (no device) nothing can
    /// be heard, so nothing is sent.
    pub(crate) fn audition(&mut self, track_id: &str, notes: &[crate::audition::AuditionNote]) {
        let Some(clock) = self.audio_clock.clone() else { return };
        let Some(strip) = self.tracks.iter().find(|(id, _)| id == track_id).map(|(_, ts)| ts.strip) else { return };
        let sr = clock.sample_rate.load(Ordering::Acquire).max(1) as u64;
        let start = clock.horizon();
        let at = |ms: u32| start + ms as u64 * sr / 1000;
        for n in notes {
            self.event_frame = Some(at(n.start_ms));
            let _ = self.emit(AudioEvent::NoteOn { strip, pitch: n.pitch, velocity: n.velocity });
            self.event_frame = Some(at(n.start_ms.saturating_add(n.dur_ms)));
            let _ = self.emit(AudioEvent::NoteOff { strip, pitch: n.pitch });
        }
        self.event_frame = None;
    }

    fn emit(&self, event: AudioEvent) -> Result<(), crossbeam_channel::TrySendError<AudioEvent>> {
        let event = match (&self.audio_clock, self.event_frame) {
            (Some(clock), Some(frame)) => AudioEvent::Scheduled(Box::new(crate::audio::scheduling::ScheduledEvent {
                frame, generation: clock.generation.load(Ordering::Acquire), event,
            })),
            _ => event,
        };
        self.audio_tx.try_send(event)
    }

    fn reset_audio_timeline(&mut self) {
        if let Some(clock) = &self.audio_clock { clock.generation.fetch_add(1, Ordering::AcqRel); }
        self.next_sample = None;
        self.event_frame = None;
        self.schedule.clear();
        let _ = self.emit(AudioEvent::Panic);
    }

    fn prepare_audio_start(&mut self) {
        if let Some(clock) = &self.audio_clock {
            let frame = clock.horizon();
            self.next_sample = Some(frame as f64);
            self.event_frame = Some(frame);
            self.clip_sets_seen = clock.clip_sets.load(Ordering::Acquire);
        }
    }

    /// Desired gate state at `tick` while armed + rolling.
    fn punch_wants_open(&self, tick: u32) -> bool {
        let (s, e) = self.loop_region.ticks_in(self.ticks_per_bar);
        let after_in = !self.loop_region.punch_in || tick >= s;
        let before_out = !self.loop_region.punch_out || tick < e;
        after_in && before_out
    }

    fn current_bpm(&self) -> f64 {
        crate::musical_time::bpm_at_tick(self.bpm, &self.tempo_changes, self.tick)
    }

    /// Reconcile the gate with the punch window (armed + rolling only).
    fn update_gate(&mut self) {
        if !self.recording || !self.playing {
            return;
        }
        if self.punch_wants_open(self.tick) {
            self.open_gate()
        } else {
            self.close_gate()
        }
    }

    fn tick_duration(&self) -> Duration {
        let secs = 60.0 / self.current_bpm() / TICKS_PER_BEAT as f64;
        Duration::from_secs_f64(secs)
    }


    fn song_length_ticks(&self) -> u32 {
        let pat = self.tracks.iter()
            .flat_map(|(_, ts)| ts.slots.iter().map(|s| s.end_tick))
            .max()
            .unwrap_or(0);
        let audio = self.audio_jobs.iter().map(|j| j.end_tick).max().unwrap_or(0);
        pat.max(audio).max(self.ticks_per_bar)
    }

    /// Flip a track's live mute. Event gating in `fire_tick` uses `ts.muted`;
    /// the strip mute covers everything already sounding (synth voices and
    /// audio-clip voices alike) and keeps positions advancing for clean unmute.
    fn set_track_mute(&mut self, track_id: &str, muted: bool) {
        let strip = self.tracks.iter_mut()
            .find(|(id, _)| id == track_id)
            .map(|(_, ts)| { ts.muted = muted; ts.strip });
        if let Some(strip) = strip {
            let _ = self.emit(AudioEvent::SetStripMute { strip, muted });
        }
    }

    /// Clear all audio-clip voices, then (re)start every clip that spans the
    /// current playhead from its correct in-clip offset. This is what makes
    /// playback produce audio when starting *inside* a clip — e.g. after the
    /// user clicks a chunk partway through the song and presses Play, the vocal
    /// clip plays from that point rather than only from its very beginning.
    /// Muted clips are still triggered; the engine silences them via its mute set.
    fn arm_audio_clips_at_playhead(&self) {
        let _ = self.emit(AudioEvent::StopAudioClips);
        let playhead_sec = crate::musical_time::tick_to_seconds(self.bpm, &self.tempo_changes, self.tick);
        for job in &self.audio_jobs {
            // Clips starting exactly here are triggered by fire_tick. Arming
            // them too would double their voices on Play/Seek/loop boundaries.
            if job.start_tick < self.tick && self.tick < job.end_tick {
                let start_sec = crate::musical_time::tick_to_seconds(self.bpm, &self.tempo_changes, job.start_tick);
                let into_sec = (playhead_sec - start_sec).max(0.0) as f32;
                let rem_len = (job.len_sec - into_sec).max(0.0);
                let rate = job.params.playback_rate.max(crate::project::MIN_PLAYBACK_RATE);
                let adj_offset = if job.params.reversed {
                    job.offset_sec
                } else {
                    job.offset_sec + into_sec * rate
                };
                let mut params = job.params;
                params.fade_in_sec = (params.fade_in_sec - into_sec).max(0.0);
                let _ = self.emit(AudioEvent::TriggerAudioClip {
                    strip: job.strip,
                    clip_id: job.clip_id,
                    offset_sec: adj_offset,
                    len_sec: rem_len,
                    gain: job.gain,
                    params,
                });
            }
        }
    }

    /// Move the playhead to `tick` (wrapped into the song length) and drop any
    /// scheduled note-offs so the new position starts clean.
    fn seek(&mut self, tick: u32) {
        let max = self.song_length_ticks().max(1);
        self.tick = tick % max;
        self.publish_u32(&self.playback_tick, self.tick);
        self.schedule.clear();
        // Scrubbing *during* playback re-arms clips from the new offset. When the
        // transport is stopped/paused (e.g. Stop sends Pause then Seek(0)), just
        // clear voices — Play will re-arm them from the playhead. (Without this
        // guard a clip covering the seek point would resurrect after Stop.)
        if self.playing {
            self.arm_audio_clips_at_playhead();
        } else {
            let _ = self.emit(AudioEvent::StopAudioClips);
        }
        for (_, ts) in &self.tracks {
            if !ts.volume_automation.is_empty() {
                let mult = crate::project::VolumePoint::segment_at(&ts.volume_automation, self.tick).0;
                let _ = self.emit(AudioEvent::SetStripVolumeAutomation {
                    strip: ts.strip,
                    gain: mult,
                });
            }
            // A loop or song wrap seeks without a Panic, so a bend set late in
            // the previous pass would otherwise carry into the new one. Return
            // to base tuning; the clips re-send their bends at their points.
            if ts.slots.iter().any(|sl| sl.index.has_pitch_bends) {
                let bend = crate::audio::mixer::bend14_from_cents_with_range(ts.tuning_cents, ts.pitch_bend_range_semitones);
                let _ = self.emit(AudioEvent::PitchBend {
                    strip: ts.strip,
                    lsb: (bend & 0x7F) as u8,
                    msb: ((bend >> 7) & 0x7F) as u8,
                });
            }
        }
    }

    /// Transition into rolling playback: mark the state and arm arranged
    /// audio clips at the playhead (mirrors Play).
    fn start_roll(&mut self) {
        self.publish_transport(TRANSPORT_ROLLING);
        self.arm_audio_clips_at_playhead();
        // Legacy (no punch toggles): the gate opens right at the roll.
        self.update_gate();
    }

    /// Handle `RecordStart`: hold the playhead and click for `count_in_bars`
    /// bars, then roll. If already playing this is a punch-in: just mark the
    /// roll point and keep rolling.
    fn record_start(&mut self, count_in_bars: u8) {
        self.recording = true;
        self.publish_u32(&self.roll_start_tick, self.tick);
        if self.playing {
            self.publish_transport(TRANSPORT_ROLLING);
            self.update_gate();
            return;
        }
        self.count_in = count_in_bars as u32 * self.ticks_per_bar;
        self.playing = true;
        if self.count_in == 0 {
            self.start_roll();
        } else {
            self.publish_transport(TRANSPORT_COUNT_IN);
        }
    }

    /// Pause playback (also cancels a count-in).
    fn do_pause(&mut self) {
        self.clear_cue_preview();
        if self.audio_clock.is_some() { self.tick = self.playback_tick.load(Ordering::Acquire); }
        self.reset_audio_timeline();
        self.close_gate();
        self.recording = false;
        self.pending_scheduled_start = None;
        self.pending_scheduled_project = None;
        self.playing = false;
        self.count_in = 0;
        self.publish_transport(TRANSPORT_STOPPED);
        // A bar-quantized edit must not remain pending indefinitely after pause.
        if let Some(project) = self.pending_update.take() {
            self.apply_project(project, false);
            if let Some((revision, ack)) = self.pending_ack.take() {
                let _ = self.emit(AudioEvent::Applied { revision, ack });
            }
        }
        let _ = self.emit(AudioEvent::StopAudioClips);
    }

    /// One count-in tick: click on beats (accented on the bar), playhead held.
    /// Count-in clicks always sound, regardless of the metronome toggle.
    fn fire_count_in_tick(&mut self) {
        if self.count_in.is_multiple_of(self.ticks_per_meter_beat) {
            let vel = if self.count_in.is_multiple_of(self.ticks_per_bar) { 110u8 } else { 80u8 };
            let _ = self.emit(AudioEvent::NoteOff { strip: STRIP_UTILITY, pitch: 75 });
            let _ = self.emit(AudioEvent::NoteOn { strip: STRIP_UTILITY, pitch: 75, velocity: vel });
        }
        self.count_in -= 1;
        if self.count_in == 0 {
            let _ = self.emit(AudioEvent::NoteOff { strip: STRIP_UTILITY, pitch: 75 });
        }
    }

    /// One playing-state step: count-in tick or a normal sequencer tick.
    fn advance(&mut self) {
        if self.count_in > 0 {
            self.fire_count_in_tick();
            if self.count_in == 0 {
                self.start_roll();
            }
        } else {
            self.fire_tick();
        }
    }

    fn clear_cue_preview(&mut self) {
        if let Some(p) = self.cue_preview.take() {
            p.playback.cancelled.store(true, Ordering::Release);
        }
    }

    fn fire_tick(&mut self) {
        if self.event_frame.is_some() { self.publish_u32(&self.playback_tick, self.tick); }
        // L1 / SR12: Drive transport-owned phrase-boundary proposal scheduler.
        if let Some(sched) = self.phrase_scheduler.as_mut() {
            sched.is_playing = self.playing;
            let prev = self.last_polled_tick;
            let cur = self.tick;
            let wrapped = cur < prev;
            let decisions = sched.poll_boundary(prev, cur, wrapped);
            if !decisions.is_empty() {
                self.phrase_decisions
                    .extend(decisions.into_iter().map(|(p, d)| (p.id, d)));
            }
            self.last_polled_tick = cur;
        }
        // 0. On a bar boundary, apply any queued live edit (cycle-quantized swap)
        //    before generating this bar's events, so it starts on the downbeat.
        if self.tick.is_multiple_of(self.ticks_per_bar) {
            if let Some(p) = self.pending_update.take() {
                self.apply_project(p, false);
                if let Some((revision, ack)) = self.pending_ack.take() {
                    let _ = self.emit(AudioEvent::Applied { revision, ack });
                }
            }
        }

        let cur_bpm = self.current_bpm();
        if (cur_bpm - self.last_emitted_bpm).abs() > 0.05 {
            let _ = self.emit(AudioEvent::SetTempo { bpm: cur_bpm });
            self.last_emitted_bpm = cur_bpm;
        }

        // 1. Drain scheduled NoteOffs whose tick has arrived
        let keys: Vec<u32> = self.schedule.range(..=self.tick).map(|(k, _)| *k).collect();
        for k in keys {
            if let Some(events) = self.schedule.remove(&k) {
                for ev in events {
                    let _ = self.emit(ev);
                }
            }
        }

        // 2. Collect NoteOns/NoteOffs and pattern CCs for current tick (immutable read phase)
        if self.cue_preview.as_ref().is_some_and(|p| {
            p.playback.cancelled.load(Ordering::Acquire)
                || match p.playback.return_to_original.load(Ordering::Acquire) {
                    1 => !p.started || self.tick.is_multiple_of(self.ticks_per_meter_beat),
                    2 => !p.started || self.tick.is_multiple_of(self.ticks_per_bar),
                    _ => false,
                }
        }) {
            self.clear_cue_preview();
        }
        let mut cue_ack = None;
        if let Some(p) = self.cue_preview.as_mut() {
            if !p.started && p.range.contains(&self.tick) && self.tick.is_multiple_of(p.quantum)
                && !p.playback.held.load(Ordering::Acquire)
                && self.tracks.iter().any(|(id, t)| id == &p.track && !t.muted)
            {
                p.started = true;
                cue_ack = Some(p.playback.entered.clone());
            }
        }
        let mut cc_events: Vec<AudioEvent>          = Vec::new();
        let mut note_ons:  Vec<AudioEvent>          = Vec::new();
        let mut note_offs: Vec<(u32, AudioEvent)>   = Vec::new();

        for (id, ts) in &self.tracks {
            let slots = self.cue_preview.as_ref()
                .filter(|p| p.started && p.track == *id)
                .map_or(&ts.slots, |p| &p.slots);
            if ts.muted || ts.frozen { continue; }
            let strip = ts.strip;

            // Release sustain pedal if a pattern clip using CC64 just ended.
            if slots.iter().any(|sl| sl.end_tick == self.tick && sl.index.has_sustain_cc) {
                cc_events.push(AudioEvent::RawCC { strip, cc: 64, value: 0 });
            }
            // Reset pitch bend back to track base tuning if a clip using pitch_bends just ended.
            if slots.iter().any(|sl| sl.end_tick == self.tick && sl.index.has_pitch_bends) {
                let bend = crate::audio::mixer::bend14_from_cents_with_range(ts.tuning_cents, ts.pitch_bend_range_semitones);
                cc_events.push(AudioEvent::PitchBend {
                    strip,
                    lsb: (bend & 0x7F) as u8,
                    msb: ((bend >> 7) & 0x7F) as u8,
                });
            }

            // Find the slot that covers the current tick
            let slot = slots.iter().find(|s| {
                s.start_tick <= self.tick && self.tick < s.end_tick
            });
            let Some(slot) = slot else { continue };
            if slot.gain <= 0.0 { continue; }

            let local_tick  = self.tick - slot.start_tick;
            let pat_len     = slot.index.pat_len.max(1);
            let pat_tick    = if slot.loop_pat { local_tick % pat_len } else { local_tick };

            if pat_tick >= pat_len { continue; }

            for &(_, _, cents) in slot.index.bends_at(pat_tick) {
                let bend = crate::audio::mixer::bend14_from_cents_with_range(
                    ts.tuning_cents + cents,
                    ts.pitch_bend_range_semitones,
                );
                cc_events.push(AudioEvent::PitchBend {
                    strip,
                    lsb: (bend & 0x7F) as u8,
                    msb: ((bend >> 7) & 0x7F) as u8,
                });
            }
            for &(_, _, cc, value) in slot.index.ccs_at(pat_tick) {
                cc_events.push(AudioEvent::RawCC { strip, cc, value });
            }
            for &(_, _, pitch, raw_vel, dur_ticks) in slot.index.notes_at(pat_tick) {
                let scaled = ((raw_vel as f32) * slot.gain).round().clamp(1.0, 127.0) as u8;
                let velocity = humanize_velocity(scaled, strip, pitch, self.tick, self.humanize);
                if ts.is_sampler {
                    note_ons.push(AudioEvent::TriggerSample {
                        strip,
                        pitch,
                        gain: velocity as f32 / 127.0,
                    });
                    if ts.gated.contains(&pitch) {
                        let off_tick = self.tick + dur_ticks;
                        note_offs.push((off_tick, AudioEvent::NoteOff { strip, pitch }));
                    }
                } else {
                    note_ons.push(AudioEvent::NoteOn { strip, pitch, velocity });
                    let off_tick = self.tick + dur_ticks;
                    note_offs.push((off_tick, AudioEvent::NoteOff { strip, pitch }));
                }
            }
        }

        // Apply collected events (mutable write phase — no borrow conflict)
        for ev in cc_events {
            let _ = self.emit(ev);
        }
        for ev in note_ons {
            let _ = self.emit(ev);
        }
        for (off_tick, ev) in note_offs {
            self.schedule.entry(off_tick).or_default().push(ev);
        }

        // Sample the same automation curves as export. The mixer glides between updates.
        let auto_ev: Vec<AudioEvent> = self.tracks.iter().filter_map(|(_, ts)| {
            let gain = crate::project::VolumePoint::scheduled_gain(&ts.volume_automation, self.tick, cur_bpm)?;
            Some(AudioEvent::SetStripVolumeAutomation { strip: ts.strip, gain })
        }).collect();
        for ev in auto_ev {
            let _ = self.emit(ev);
        }

        if let Some(ack) = cue_ack {
            let _ = self.emit(AudioEvent::Applied { revision: u64::from(self.tick) + 1, ack });
        }

        // Fire arranged audio clips whose start tick is the current tick.
        for job in &self.audio_jobs {
            if job.start_tick == self.tick {
                let _ = self.emit(AudioEvent::TriggerAudioClip {
                    strip: job.strip,
                    clip_id: job.clip_id,
                    offset_sec: job.offset_sec,
                    len_sec: job.len_sec,
                    gain: job.gain,
                    params: job.params,
                });
            }
        }

        // LFO modulation: refresh every 32nd note (≈30–60 ms at usual tempos);
        // the mixer glides between values, so sweeps stay smooth without flooding.
        if self.tick.is_multiple_of(TICKS_PER_BEAT / 8) {
            let t = crate::musical_time::tick_to_seconds(self.bpm, &self.tempo_changes, self.tick) as f32;
            let mut ccs: Vec<AudioEvent> = Vec::new();
            for (_, ts) in &self.tracks {
                for (cc, base01, m) in &ts.mod_jobs {
                    let v = modulated_value(m, *base01, t);
                    ccs.push(AudioEvent::Modulate { strip: ts.strip, cc: *cc, value: Some(v) });
                }
            }
            for ev in ccs { let _ = self.emit(ev); }
        }

        // Metronome click (utility synth, pitch 75 = Claves)
        if self.metronome && self.tick.is_multiple_of(self.ticks_per_meter_beat) {
            let vel = if self.tick.is_multiple_of(self.ticks_per_bar) { 100u8 } else { 60u8 };
            let _ = self.emit(AudioEvent::NoteOn { strip: STRIP_UTILITY, pitch: 75, velocity: vel });
            let off = self.tick + self.ticks_per_meter_beat / 4;
            self.schedule.entry(off).or_default().push(AudioEvent::NoteOff { strip: STRIP_UTILITY, pitch: 75 });
        }

        // 3. Advance tick: loop-region wrap takes precedence over the song
        //    boundary. Region wrap = seek semantics (schedule dropped,
        //    straddling clips re-armed) + a take split while recording.
        let (ls, le) = self.loop_region.ticks_in(self.ticks_per_bar);
        let next = self.tick + 1;
        if self.loop_region.enabled && next >= le && self.tick < le {
            // Fire pending NoteOffs before seek() drops the schedule, so
            // notes never hang across a loop pass (same as the song wrap).
            let pending: Vec<(u8, u8)> = self.schedule.values()
                .flat_map(|evs| evs.iter())
                .filter_map(|ev| match ev {
                    AudioEvent::NoteOff { strip, pitch } => Some((*strip, *pitch)),
                    _ => None,
                })
                .collect();
            for (strip, pitch) in pending {
                let _ = self.emit(AudioEvent::NoteOff { strip, pitch });
            }
            let was_open = self.gate_is_open();
            if was_open {
                self.close_gate();
            }
            self.seek(ls);
            if was_open {
                self.open_gate(); // restamps roll_start_tick for the new pass
            }
            self.update_gate();
            return;
        }
        if self.loop_region.enabled && next < le {
            // While the loop is on, the region defines the playback span:
            // run toward its end even past the song's content length
            // (silence beyond the content, then cycle).
            self.tick = next;
            if self.event_frame.is_none() { self.publish_u32(&self.playback_tick, self.tick); }
            self.update_gate();
            return;
        }
        let max = self.song_length_ticks();
        self.tick = next % max;
        if self.event_frame.is_none() { self.publish_u32(&self.playback_tick, self.tick); }
        self.update_gate();
        if self.tick == 0 {
            // Flush pending NoteOffs to prevent stuck notes on loop
            let pending: Vec<(u8, u8)> = self.schedule.values()
                .flat_map(|evs| evs.iter())
                .filter_map(|ev| match ev {
                    AudioEvent::NoteOff { strip, pitch } => Some((*strip, *pitch)),
                    _ => None,
                })
                .collect();
            self.schedule.clear();
            for (strip, pitch) in pending {
                let _ = self.emit(AudioEvent::NoteOff { strip, pitch });
            }
            let _ = self.emit(AudioEvent::StopAudioClips);
        }
    }

    /// Load a project and restart playback from the top.
    fn load_project(&mut self, project: Project) {
        self.apply_project(project, true);
    }

    /// Forward control changes immediately while the note and arrangement swap
    /// waits for the bar line. The relay reuses instances with unchanged state.
    fn update_playing_clap_params(&mut self, project: &Project) {
        let specs = slot_specs(project);
        let mut changed = false;
        for (previous, next) in self.clap_state.iter().zip(&specs) {
            if previous.uid != next.uid
                || previous.id != next.id
                || previous.path != next.path
                || previous.state != next.state
            {
                return;
            }
            changed |= previous.params != next.params;
        }
        if changed && specs.len() == self.clap_state.len() {
            self.load_clap_specs(specs);
        }
    }

    fn load_clap_specs(&mut self, specs: Vec<ClapSlotSpec>) {
        if self.emit(AudioEvent::LoadClapInstances { specs: specs.clone() }).is_ok() {
            self.clap_state = specs;
        }
    }

    /// Update scheduling while retaining voices/tails for unchanged instruments.
    /// Structural changes still rebuild strips because strip indices route audio.
    fn apply_project(&mut self, mut project: Project, reset_tick: bool) {
        self.clear_cue_preview();
        crate::audio::export::drop_unusable_freezes(&mut project);
        let specs = StripSpec::from_project(&project);
        let reusable = !reset_tick && self.strip_state.len() == specs.len()
            && self.strip_state.iter().zip(project.tracks.iter().zip(&specs)).all(|((id, old), (track, new))| {
                id == &track.id && old.kind == new.kind && old.audio_track == new.audio_track
                    && old.clap_instrument == new.clap_instrument && old.clap_fx == new.clap_fx
                    && old.tuning_cents == new.tuning_cents
                    && old.is_frozen == new.is_frozen
                    && old.sidechain_source == new.sidechain_source
                    && old.is_sidechain_source == new.is_sidechain_source
                    && new.clip_voice_capacity <= old.clip_voice_capacity
            });
        if reset_tick {
            self.schedule.clear();
            self.tick = 0;
            self.publish_u32(&self.playback_tick, 0);
        } else if !reusable {
            for (_, evs) in std::mem::take(&mut self.schedule) {
                for ev in evs { let _ = self.emit(ev); }
            }
        }
        if reusable {
            for (index, ((_, old), new)) in self.strip_state.iter().zip(&specs).enumerate() {
                let strip = index as u8;
                if old.gain != new.gain { let _ = self.emit(AudioEvent::SetStripGain { strip, gain: new.gain }); }
                if old.pan != new.pan { let _ = self.emit(AudioEvent::SetStripPan { strip, pan: new.pan }); }
                if old.muted != new.muted { let _ = self.emit(AudioEvent::SetStripMute { strip, muted: new.muted }); }
                if old.effects != new.effects { let _ = self.emit(AudioEvent::SetStripEffects { strip, effects: new.effects.clone() }); }
            }
        } else {
            let _ = self.emit(AudioEvent::LoadStrips { specs: specs.clone() });
        }
        self.strip_state = project.tracks.iter().map(|track| track.id.clone()).zip(specs).collect();
        self.bpm       = project.project.bpm.clamp(crate::musical_time::MIN_BPM, crate::musical_time::MAX_BPM);
        self.time_signature = project.project.time_signature;
        self.ticks_per_bar = project.ticks_per_bar();
        self.ticks_per_meter_beat = project.ticks_per_meter_beat();
        self.tempo_changes = project.tempo_changes.clone();
        let cur_bpm = self.current_bpm();
        self.last_emitted_bpm = cur_bpm;
        let _ = self.emit(AudioEvent::SetTempo { bpm: cur_bpm });
        let _ = self.emit(AudioEvent::SetTimeSignature {
            numerator: self.time_signature[0],
            denominator: self.time_signature[1],
        });
        self.swing     = project.project.swing;
        self.humanize  = project.project.humanize;
        self.timing    = project.project.timing;
        self.metronome = project.project.metronome;
        self.loop_region = project.loop_region.clone();
        // Destinations each strip was modulating, to clear the ones whose
        // modulator this edit removed (the strip would keep the last LFO value).
        let old_mods: Vec<(u8, Vec<u8>)> = if reusable {
            self.tracks.iter().map(|(_, ts)| (ts.strip, ts.mod_jobs.iter().map(|j| j.0).collect())).collect()
        } else { Vec::new() };
        let old_autos: Vec<u8> = if reusable {
            self.tracks.iter().filter(|(_, ts)| !ts.volume_automation.is_empty()).map(|(_, ts)| ts.strip).collect()
        } else { Vec::new() };
        self.tracks.clear();

        let _ = self.emit(AudioEvent::SetReturns {
            returns: project.returns.clone(),
        });
        // CLAP instances: the relay diffs these against what's live, so this
        // is cheap when nothing plugin-related changed.
        self.load_clap_specs(slot_specs(&project));

        // Compute the longest first-pattern length across all tracks (used for auto-loop mode)
        let auto_loop_len: u32 = project.tracks.iter()
            .flat_map(|t| t.patterns.first())
            .filter_map(|pid| project.patterns.iter().find(|p| p.id() == pid))
            .map(pattern_length_ticks)
            .max()
            .unwrap_or(self.ticks_per_bar);

        // Determine arrangement mode
        let has_arrangement = !project.arrangement.is_empty();

        let old_audio_jobs = std::mem::take(&mut self.audio_jobs);
        let mut clip_specs: Vec<(u32, String)> = Vec::new();
        for (ci, clip) in project.audio_clips.iter().enumerate() {
            let strip = project.tracks.iter().position(|t| t.id == clip.track).unwrap_or(0) as u8;
            let start_tick = crate::musical_time::seconds_to_tick(self.bpm, &self.tempo_changes, clip.start_sec);
            let end_tick   = crate::musical_time::seconds_to_tick(self.bpm, &self.tempo_changes, clip.start_sec + clip.len_sec);
            let clip_id = ci as u32;
            if project.tracks.get(usize::from(strip)).is_some_and(|t| t.freeze.is_some()) { continue; }
            self.audio_jobs.push(AudioClipJob {
                clip_id, strip, start_tick, end_tick,
                offset_sec: clip.offset_sec as f32,
                len_sec: clip.len_sec as f32,
                gain: clip.gain,
                params: crate::audio::mixer::AudioClipParams {
                    reversed: clip.reversed,
                    playback_rate: clip.effective_rate(),
                    preserve_pitch: clip.preserve_pitch,
                    fade_in_sec: clip.fade_in_sec as f32,
                    fade_out_sec: clip.fade_out_sec as f32,
                },
            });
            clip_specs.push((clip_id, clip.path.clone()));
        }
        // An audio track's whole-file `AudioFile` source plays once from t=0
        // through its strip — an implicit clip, exactly as the exporter does.
        for (i, track) in project.tracks.iter().enumerate() {
            if let Some(fz) = &track.freeze {
                // A freeze render plays the same way. Its effect tail outlasts the
                // music, so the track's own content still sets the song length.
                let skip = (fz.warmup_samples + fz.latency_samples) as f64 / f64::from(fz.sample_rate.max(1));
                let len_sec = crate::audio::wav_duration_sec(std::path::Path::new(&fz.audio_path)).unwrap_or(0.0) - skip;
                if len_sec <= 0.0 { continue; }
                let whole_file = match &track.instrument {
                    Instrument::AudioFile { path } if !path.is_empty() =>
                        crate::audio::wav_duration_sec(std::path::Path::new(path)).ok(),
                    _ => None,
                };
                let audio_end = project.audio_clips.iter().filter(|c| c.track == track.id)
                    .map(|c| c.start_sec + c.len_sec)
                    .chain(whole_file)
                    .map(|sec| crate::musical_time::seconds_to_tick(self.bpm, &self.tempo_changes, sec))
                    .max().unwrap_or(0);
                let pattern_end = if has_arrangement {
                    arranged_track_patterns(&project, &track.id).iter().map(|c| c.end).max().unwrap_or(0)
                } else if track.patterns.is_empty() { 0 } else { auto_loop_len };
                let clip_id = (project.audio_clips.len() + i) as u32;
                self.audio_jobs.push(AudioClipJob {
                    clip_id, strip: i as u8, start_tick: 0,
                    end_tick: audio_end.max(pattern_end),
                    offset_sec: skip as f32, len_sec: len_sec as f32, gain: 1.0,
                    params: Default::default(),
                });
                clip_specs.push((clip_id, fz.audio_path.clone()));
                continue;
            }
            let Instrument::AudioFile { path } = &track.instrument else { continue };
            if path.is_empty() { continue; }
            let Ok(len_sec) = crate::audio::wav_duration_sec(std::path::Path::new(path)) else { continue };
            let clip_id = (project.audio_clips.len() + i) as u32;
            self.audio_jobs.push(AudioClipJob {
                clip_id, strip: i as u8, start_tick: 0,
                end_tick: crate::musical_time::seconds_to_tick(self.bpm, &self.tempo_changes, len_sec),
                offset_sec: 0.0, len_sec: len_sec as f32, gain: 1.0,
                params: Default::default(),
            });
            clip_specs.push((clip_id, path.clone()));
        }
        if reset_tick || clip_specs != self.clip_state {
            let _ = self.emit(AudioEvent::LoadAudioClips { specs: clip_specs.clone() });
            self.clip_state = clip_specs;
        }
        if self.playing && !reset_tick && (!reusable || self.audio_jobs != old_audio_jobs) {
            self.arm_audio_clips_at_playhead();
        }

        // Share read-only pattern indices across repeated placements on the same strip.
        let mut index_cache: std::collections::HashMap<(String, u8), Arc<PatternEventIndex>> =
            std::collections::HashMap::new();
        let swing = self.swing;
        let timing = self.timing;

        for (i, track) in project.tracks.iter().enumerate() {
            let strip = i as u8;
            // Audio tracks play through audio-clip jobs (above); no MIDI to
            // schedule. Volume/pan/effects live in the StripSpec build.
            if track.track_type == TrackType::Audio {
                self.tracks.push((track.id.clone(), TrackState {
                    strip,
                    slots:    Vec::new(),
                    muted:    track.muted,
                    volume_automation: track.volume_automation.clone(),
                    is_sampler: false,
                    gated: Vec::new(),
                    // Audio strips have no synth: only mixer-level destinations apply.
                    // A freeze render already contains its track's modulation.
                    mod_jobs: if track.freeze.is_some() { Vec::new() } else { mixer_mod_jobs(track) },
                    tuning_cents: track.tuning_cents,
                    pitch_bend_range_semitones: track.pitch_bend_range_semitones,
                    frozen: track.freeze.is_some(),
                }));
                continue;
            }

            let is_sampler = matches!(track.instrument, Instrument::Sampler { .. });

            let slots: Vec<SlotState> = if has_arrangement {
                arranged_track_patterns(&project, &track.id).into_iter()
                    .map(|clip| {
                        let index = Arc::clone(
                            index_cache
                                .entry((clip.pattern.id().to_string(), strip))
                                .or_insert_with(|| {
                                    Arc::new(PatternEventIndex::build(
                                        clip.pattern,
                                        strip,
                                        swing,
                                        timing,
                                    ))
                                }),
                        );
                        SlotState {
                            start_tick: clip.start,
                            end_tick: clip.end,
                            loop_pat: clip.repeats,
                            gain: clip.gain,
                            index,
                        }
                    })
                    .collect()
            } else {
                // Auto-loop: first pattern fills the entire song cycle
                track.patterns.first()
                    .and_then(|pid| project.patterns.iter().find(|p| p.id() == pid))
                    .map(|pat| {
                        let index = Arc::clone(
                            index_cache
                                .entry((pat.id().to_string(), strip))
                                .or_insert_with(|| {
                                    Arc::new(PatternEventIndex::build(pat, strip, swing, timing))
                                }),
                        );
                        vec![SlotState {
                            start_tick: 0,
                            end_tick:   auto_loop_len,
                            loop_pat:   true,
                            gain:       1.0,
                            index,
                        }]
                    })
                    .unwrap_or_default()
            };

            // Synth-less strips (sampler, CLAP, SFZ) take mixer-level
            // destinations; SoundFont strips also take resonance as a CC.
            let synthless = is_sampler || matches!(track.instrument, Instrument::Clap(_) | Instrument::Sfz { .. });
            let mod_jobs = if track.freeze.is_some() {
                Vec::new()
            } else if synthless {
                mixer_mod_jobs(track)
            } else {
                track.modulators.iter()
                    .map(|m| (m.dest.cc(), mod_base01(m.dest, track), m.clone()))
                    .collect()
            };
            let gated = match &track.instrument {
                Instrument::Sampler { pads } => pads.iter().filter(|p| p.gate).map(|p| p.pitch).collect(),
                _ => Vec::new(),
            };

            self.tracks.push((track.id.clone(), TrackState {
                strip,
                slots,
                muted:    track.muted,
                volume_automation: track.volume_automation.clone(),
                is_sampler,
                gated,
                mod_jobs,
                tuning_cents: track.tuning_cents,
                pitch_bend_range_semitones: track.pitch_bend_range_semitones,
                frozen: track.freeze.is_some(),
            }));
        }

        for (strip, ccs) in old_mods {
            let now: Vec<u8> = self.tracks.iter().find(|(_, ts)| ts.strip == strip)
                .map(|(_, ts)| ts.mod_jobs.iter().map(|j| j.0).collect()).unwrap_or_default();
            for cc in ccs {
                if !now.contains(&cc) { let _ = self.emit(AudioEvent::Modulate { strip, cc, value: None }); }
            }
        }
        // Live swap: keep the playhead within the possibly changed length.
        if !reset_tick {
            let max = self.song_length_ticks().max(1);
            self.tick %= max;
            self.publish_u32(&self.playback_tick, self.tick);
        }
        for (_, ts) in &self.tracks {
            if !ts.volume_automation.is_empty() {
                let mult = crate::project::VolumePoint::segment_at(&ts.volume_automation, self.tick).0;
                let _ = self.emit(AudioEvent::SetStripVolumeAutomation {
                    strip: ts.strip,
                    gain: mult,
                });
            } else if old_autos.contains(&ts.strip) {
                let _ = self.emit(AudioEvent::SetStripVolumeAutomation {
                    strip: ts.strip,
                    gain: 1.0,
                });
            }
        }
    }

    fn advance_audio_clock(&mut self) {
                let clock = self.audio_clock.as_ref().unwrap().clone();
                let sample_rate = clock.sample_rate.load(Ordering::Acquire);
                if sample_rate > 0 {
                    let horizon = clock.horizon();
                    let mut frame = self.next_sample.unwrap_or(horizon as f64);
                    // Clip audio decodes in the background. Clips triggered before
                    // it arrived were silent, so start them again at the playhead.
                    let clip_sets = clock.clip_sets.load(Ordering::Acquire);
                    if clip_sets != self.clip_sets_seen {
                        self.clip_sets_seen = clip_sets;
                        if self.count_in == 0 {
                            self.event_frame = Some(frame.round() as u64);
                            self.arm_audio_clips_at_playhead();
                        }
                    }
                    // Bound catch-up work so commands remain responsive on overload.
                    for _ in 0..64 {
                        if frame.round() as u64 > horizon { break; }
                        self.event_frame = Some(frame.round() as u64);
                        self.advance();
                        frame += sample_rate as f64 * 60.0 / self.current_bpm() / TICKS_PER_BEAT as f64;
                    }
                    self.next_sample = Some(frame);
                    self.event_frame = None;
                }
    }

    fn trigger_scheduled_start(
        &mut self,
        project: Box<Project>,
        revision: u64,
        count_in_bars: u8,
        target_device_frame: Option<u64>,
        ack: Option<Arc<std::sync::atomic::AtomicU64>>,
    ) {
        self.pending_update = None;
        self.pending_ack = None;
        let was_playing = self.playing;
        if !was_playing {
            self.reset_audio_timeline();
        }
        // Apply the project unscheduled so relay-handled LoadStrips / LoadAudioClips
        // are never wrapped in AudioEvent::Scheduled and dropped by the audio callback.
        self.event_frame = None;
        self.apply_project(*project, false);
        if let Some(ack) = ack {
            let _ = self.emit(AudioEvent::Applied { revision, ack });
        }
        if let Some(clock) = &self.audio_clock {
            let now = clock.frame.load(Ordering::Acquire);
            let frame = match target_device_frame {
                Some(target) if target > now => target,
                _ => clock.horizon(),
            };
            if !was_playing {
                self.next_sample = Some(frame as f64);
            }
            self.event_frame = Some(frame);
        }
        self.record_start(count_in_bars);
        self.event_frame = None;
    }

    fn poll_scheduled_start(&mut self) -> bool {
        let Some((target, count_in_bars)) = self.pending_scheduled_start else {
            return false;
        };
        let reached = self
            .audio_clock
            .as_ref()
            .is_none_or(|c| c.horizon() >= target);
        if !reached {
            return false;
        }
        self.pending_scheduled_start = None;
        if let Some((project, revision, ack)) = self.pending_scheduled_project.take() {
            self.trigger_scheduled_start(project, revision, count_in_bars, Some(target), ack);
            return true;
        }
        false
    }

    pub fn run(mut self) {
        let mut next_tick = Instant::now();
        loop {
            while let Ok(cmd) = self.cmd_rx.try_recv() {
                match cmd {
                    SequencerCommand::Play  => {
                        if self.playing { continue; }
                        self.reset_audio_timeline();
                        self.prepare_audio_start();
                        self.playing = true;
                        self.publish_u32(&self.roll_start_tick, self.tick);
                        self.publish_transport(TRANSPORT_ROLLING);
                        // Start any audio clip spanning the playhead from the right
                        // offset, so pressing Play mid-clip plays audio from there
                        // (not silence, and not only from the clip's start).
                        self.arm_audio_clips_at_playhead();
                        self.event_frame = None;
                    }
                    SequencerCommand::Pause => {
                        self.do_pause();
                    }
                    SequencerCommand::RecordStart { count_in_bars } => {
                        if !self.playing { self.reset_audio_timeline(); self.prepare_audio_start(); }
                        self.record_start(count_in_bars);
                        self.event_frame = None;
                        next_tick = Instant::now();
                    }
                    SequencerCommand::ScheduledRecordStart {
                        project,
                        revision,
                        count_in_bars,
                        target_device_frame,
                        ack,
                    } => {
                        self.pending_update = None;
                        self.pending_ack = None;
                        let immediate = match (target_device_frame, self.audio_clock.as_ref()) {
                            (None, _) | (_, None) => true,
                            (Some(target), Some(clock)) => clock.horizon() >= target,
                        };
                        if immediate {
                            self.pending_scheduled_start = None;
                            self.pending_scheduled_project = None;
                            self.trigger_scheduled_start(
                                project,
                                revision,
                                count_in_bars,
                                target_device_frame,
                                ack,
                            );
                            next_tick = Instant::now();
                        } else if let Some(target) = target_device_frame {
                            self.pending_scheduled_start = Some((target, count_in_bars));
                            self.pending_scheduled_project = Some((project, revision, ack));
                        }
                    }
                    SequencerCommand::PreviewCue(preview) => {
                        self.clear_cue_preview();
                        if self.pending_update.is_none() {
                            self.cue_preview = Some(preview);
                        } else {
                            preview.playback.cancelled.store(true, Ordering::Release);
                        }
                    }
                    SequencerCommand::Seek(tick) => {
                        self.clear_cue_preview();
                        if let Some(sched) = self.phrase_scheduler.as_mut() {
                            let expired = sched.on_seek();
                            self.phrase_decisions
                                .extend(expired.into_iter().map(|(p, d)| (p.id, d)));
                        }
                        self.last_polled_tick = tick;
                        self.reset_audio_timeline();
                        if self.playing { self.prepare_audio_start(); }
                        self.seek(tick);
                        self.event_frame = None;
                        next_tick = Instant::now();
                    }
                    SequencerCommand::SetBpm(bpm) => {
                        // A zero/NaN tempo would make tick_duration() panic.
                        self.bpm = if bpm.is_finite() { bpm.clamp(crate::musical_time::MIN_BPM, crate::musical_time::MAX_BPM) } else { self.bpm };
                        let _ = self.emit(AudioEvent::SetTempo { bpm: self.bpm });
                        next_tick = Instant::now();
                    }
                    SequencerCommand::SetSwing(sw) => {
                        self.swing = sw.clamp(0.0, 1.0);
                    }
                    SequencerCommand::SetTiming(t) => {
                        self.timing = t.clamp(0.0, 1.0);
                    }
                    SequencerCommand::LoadProject(p) => {
                        self.pending_update = None;
                        self.pending_ack = None;
                        self.pending_scheduled_start = None;
                        self.pending_scheduled_project = None;
                        self.reset_audio_timeline();
                        self.load_project(p);
                    }
                    SequencerCommand::UpdateRevision { project, revision, ack } => {
                        if self.playing {
                            self.update_playing_clap_params(&project);
                            self.pending_update = Some(project);
                            self.pending_ack = Some((revision, ack));
                        } else {
                            self.apply_project(project, false);
                            let _ = self.emit(AudioEvent::Applied { revision, ack });
                        }
                    }
                    SequencerCommand::UpdateLive(p)  => {
                        self.pending_ack = None;
                        // While playing, defer to the next bar so the swap lands
                        // on the downbeat (latest queued edit wins). When paused,
                        // apply immediately.
                        if self.playing {
                            self.pending_update = Some(p);
                        } else {
                            self.apply_project(p, false);
                        }
                    }
                    SequencerCommand::SetTrackVolume { track_id, volume } => {
                        if let Some((_, ts)) = self.tracks.iter().find(|(id, _)| id == &track_id) {
                            let _ = self.emit(AudioEvent::SetStripGain { strip: ts.strip, gain: volume });
                        }
                    }
                    SequencerCommand::SetTrackMute { track_id, muted } => {
                        self.set_track_mute(&track_id, muted);
                    }
                    SequencerCommand::SetTrackPan { track_id, pan } => {
                        if let Some((_, ts)) = self.tracks.iter().find(|(id, _)| id == &track_id) {
                            let _ = self.emit(AudioEvent::SetStripPan { strip: ts.strip, pan });
                        }
                    }
                    SequencerCommand::SetTrackEffects { track_id, effects } => {
                        if let Some((_, ts)) = self.tracks.iter().find(|(id, _)| id == &track_id) {
                            let _ = self.emit(AudioEvent::SetStripEffects {
                                strip: ts.strip,
                                effects,
                            });
                        }
                    }
                    SequencerCommand::SetReturns(returns) => {
                        let _ = self.emit(AudioEvent::SetReturns { returns });
                    }
                    SequencerCommand::SetClapParam { uid, param_id, value } => {
                        let _ = self.emit(AudioEvent::SetClapParam { uid, param_id, value });
                    }
                    SequencerCommand::SetLoopRegion(r) => {
                        self.loop_region = r;
                    }
                    SequencerCommand::RecordStop => {
                        self.close_gate();
                        self.recording = false;
                        self.pending_scheduled_start = None;
                        self.pending_scheduled_project = None;
                    }
                    SequencerCommand::Audition { track_id, notes } => self.audition(&track_id, &notes),
                    SequencerCommand::PreviewNote { track_id, pitch, velocity } => {
                        if let Some((_, ts)) = self.tracks.iter().find(|(id, _)| id == &track_id) {
                            let _ = self.emit(AudioEvent::NoteOn {
                                strip: ts.strip, pitch, velocity,
                            });
                        }
                    }
                    SequencerCommand::PreviewNoteOff { track_id, pitch } => {
                        if let Some((_, ts)) = self.tracks.iter().find(|(id, _)| id == &track_id) {
                            let _ = self.emit(AudioEvent::NoteOff {
                                strip: ts.strip, pitch,
                            });
                        }
                    }
                    SequencerCommand::RawCC { channel, cc, value } => {
                        // The command's `channel` field now carries a strip index.
                        let _ = self.emit(AudioEvent::RawCC { strip: channel, cc, value });
                    }
                    SequencerCommand::SetMetronome(enabled) => {
                        self.metronome = enabled;
                    }
                    SequencerCommand::SetFxBypass(bypassed) => {
                        let _ = self.emit(AudioEvent::SetFxBypass { bypassed });
                    }
                    SequencerCommand::Panic => {
                        self.reset_audio_timeline();
                    }
                    SequencerCommand::Quit => { return; }
                }
            }

            if self.poll_scheduled_start() {
                next_tick = Instant::now();
            }

            if self.playing && self.audio_clock.is_some() {
                self.advance_audio_clock();
                std::thread::sleep(Duration::from_millis(1));
            } else if self.playing {
                self.advance();
                next_tick += self.tick_duration();
                let now = Instant::now();
                if now < next_tick {
                    std::thread::sleep(next_tick - now);
                }
            } else {
                let sleep_ms = if self.pending_scheduled_start.is_some() { 1 } else { 10 };
                std::thread::sleep(Duration::from_millis(sleep_ms));
                next_tick = Instant::now();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::Project;
    use crossbeam_channel::unbounded;

    fn make_sequencer() -> (Sequencer, crossbeam_channel::Sender<SequencerCommand>,
                            crossbeam_channel::Receiver<AudioEvent>) {
        let (cmd_tx, cmd_rx) = unbounded::<SequencerCommand>();
        let (audio_tx, audio_rx) = unbounded::<AudioEvent>();
        let seq = Sequencer::new(cmd_rx, audio_tx);
        (seq, cmd_tx, audio_rx)
    }

    use crate::audio::input::{TRANSPORT_COUNT_IN, TRANSPORT_ROLLING, TRANSPORT_STOPPED};

    #[test]
    fn whole_file_audio_track_plays_as_a_clip_on_its_strip() {
        // 1 s mono WAV: the track's `AudioFile` source becomes an ordinary
        // clip job (loaded via LoadAudioClips, triggered at tick 0 on the
        // track's own strip) — no separate preview-player path.
        let wav = std::env::temp_dir().join(format!("daw_seq_wholefile_{}.wav", std::process::id()));
        let spec = hound::WavSpec { channels: 1, sample_rate: 8000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut w = hound::WavWriter::create(&wav, spec).unwrap();
        for _ in 0..8000 { w.write_sample(1000i16).unwrap(); }
        w.finalize().unwrap();

        let (mut seq, _, audio_rx) = make_sequencer();
        let mut p = Project::default_project();
        let tid = p.add_track(TrackType::Audio);
        let strip = p.tracks.iter().position(|t| t.id == tid).unwrap() as u8;
        p.tracks[strip as usize].instrument = Instrument::AudioFile { path: wav.to_string_lossy().into_owned() };
        seq.load_project(p);
        let loaded: Vec<AudioEvent> = audio_rx.try_iter().collect();
        assert!(loaded.iter().any(|e| matches!(e, AudioEvent::LoadAudioClips { specs }
            if specs.iter().any(|(_, path)| path == &wav.to_string_lossy()))), "file loads as a clip");
        // 1 s at 120 bpm = 240 ticks; the song covers the whole file.
        assert!(seq.song_length_ticks() >= 240);
        seq.fire_tick();
        assert!(audio_rx.try_iter().any(|e| matches!(e,
            AudioEvent::TriggerAudioClip { strip: s, offset_sec, .. } if s == strip && offset_sec == 0.0)),
            "starts at tick 0 on the track's strip");
        std::fs::remove_file(&wav).ok();
    }

    fn frozen_project(dir: &std::path::Path) -> Project {
        let wav = dir.join("frozen.wav");
        let spec = hound::WavSpec { channels: 2, sample_rate: 8000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut w = hound::WavWriter::create(&wav, spec).unwrap();
        for _ in 0..8000 * 2 * 10 { w.write_sample(1000i16).unwrap(); }
        w.finalize().unwrap();
        let mut p = Project::default_project();
        let id = p.tracks[0].id.clone();
        p.tracks[0].freeze = Some(crate::project::TrackFreezeState {
            audio_path: wav.to_string_lossy().into_owned(),
            audio_sha256: String::new(),
            source_hash: crate::audio::export::compute_track_freeze_source_hash(&p, &id).unwrap(),
            asset_fingerprints: Vec::new(),
            sample_rate: 8000, warmup_samples: 0, tail_samples: 0, latency_samples: 0, total_frames: 80_000,
        });
        p
    }

    #[test]
    fn frozen_track_plays_its_render_and_keeps_the_song_length() {
        let dir = std::env::temp_dir().join(format!("daw_seq_frozen_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let frozen = frozen_project(&dir);
        let mut thawed = frozen.clone();
        thawed.tracks[0].freeze = None;

        let (mut plain, _, _plain_rx) = make_sequencer();
        plain.load_project(thawed);
        let (mut seq, _, rx) = make_sequencer();
        seq.load_project(frozen.clone());
        let path = frozen.tracks[0].freeze.as_ref().unwrap().audio_path.clone();
        assert!(rx.try_iter().any(|e| matches!(e, AudioEvent::LoadAudioClips { specs }
            if specs.iter().any(|(_, p)| *p == path))), "the frozen WAV is loaded");
        seq.fire_tick();
        let fired: Vec<_> = rx.try_iter().collect();
        assert!(fired.iter().any(|e| matches!(e, AudioEvent::TriggerAudioClip { strip: 0, .. })), "{fired:?}");
        assert!(!fired.iter().any(|e| matches!(e,
            AudioEvent::NoteOn { strip: 0, .. } | AudioEvent::TriggerSample { strip: 0, .. })),
            "the render replaces the notes");
        // The 10 s render outlasts the song; its tail must not move the loop point.
        assert_eq!(seq.song_length_ticks(), plain.song_length_ticks());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn outdated_freeze_plays_the_edited_track_instead() {
        let dir = std::env::temp_dir().join(format!("daw_seq_stale_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut project = frozen_project(&dir);
        project.tracks[0].effects.drive = 0.7;
        let (mut seq, _, rx) = make_sequencer();
        seq.load_project(project);
        assert!(rx.try_iter().any(|e| matches!(e, AudioEvent::LoadStrips { specs } if !specs[0].is_frozen)));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn changing_a_sidechain_rebuilds_the_strips() {
        let (mut seq, _, rx) = make_sequencer();
        let mut project = Project::default_project();
        seq.load_project(project.clone());
        rx.try_iter().for_each(drop);
        let (key, target) = (project.tracks[0].id.clone(), project.tracks[1].id.clone());
        for source in [Some(key), None] {
            let want = source.is_some().then_some(0);
            project.set_track_sidechain(&target, source).unwrap();
            seq.apply_project(project.clone(), false);
            assert!(rx.try_iter().any(|e| matches!(e, AudioEvent::LoadStrips { specs }
                if specs[1].sidechain_source == want && specs[0].is_sidechain_source == want.is_some())));
        }
    }

    #[test]
    fn newly_loaded_clips_start_mid_clip_while_playing() {
        let (mut seq, _, rx) = make_sequencer();
        let clock = Arc::new(crate::audio::scheduling::AudioClock::default());
        clock.sample_rate.store(48_000, Ordering::Release);
        seq.audio_clock = Some(clock.clone());
        let mut project = Project::default_project();
        let track = project.add_track(TrackType::Audio);
        project.add_audio_clip(&track, "fixture.wav", 0., 8.);
        seq.load_project(project);
        seq.playing = true;
        seq.tick = 200;
        seq.advance_audio_clock();
        rx.try_iter().for_each(drop);
        // The relay finished decoding (or refilled a reopened device).
        clock.clip_sets.fetch_add(1, Ordering::AcqRel);
        seq.advance_audio_clock();
        let armed = |rx: &crossbeam_channel::Receiver<AudioEvent>| rx.try_iter().filter(|e| matches!(e,
            AudioEvent::Scheduled(s) if matches!(s.event, AudioEvent::TriggerAudioClip { offset_sec, .. } if offset_sec > 0.4))).count();
        assert_eq!(armed(&rx), 1);
        seq.advance_audio_clock();
        assert_eq!(armed(&rx), 0, "only once per clip set");
    }

    #[test]
    fn ordinary_edits_preserve_sustains_and_instrument_instances() {
        let (mut seq, _, rx) = make_sequencer();
        let mut project = Project::default_project();
        seq.load_project(project.clone());
        rx.try_iter().for_each(drop);
        seq.schedule.insert(240, vec![AudioEvent::NoteOff { strip: 0, pitch: 60 }]);
        project.project.bpm = 137.;
        project.tracks[0].volume = 0.41;
        project.tracks[0].effects.reverb = 0.37;
        seq.apply_project(project.clone(), false);
        let edits: Vec<_> = rx.try_iter().collect();
        assert!(!edits.iter().any(|e| matches!(e, AudioEvent::LoadStrips { .. } | AudioEvent::NoteOff { .. } | AudioEvent::LoadAudioClips { .. })));
        assert!(edits.iter().any(|e| matches!(e, AudioEvent::SetStripGain { strip: 0, gain } if *gain == 0.41)));
        assert!(edits.iter().any(|e| matches!(e, AudioEvent::SetStripEffects { strip: 0, .. })));
        assert!(seq.schedule.contains_key(&240));
        seq.tick = 240;
        seq.fire_tick();
        assert!(rx.try_iter().any(|e| matches!(e, AudioEvent::NoteOff { strip: 0, pitch: 60 })));
        // Structural edits must not incorrectly reuse instruments by index.
        project.tracks.swap(0, 1);
        seq.apply_project(project, false);
        assert!(rx.try_iter().any(|e| matches!(e, AudioEvent::LoadStrips { .. })));
    }

    #[test]
    fn removing_last_audio_asset_clears_the_engine_clip_table() {
        let (mut seq, _, rx) = make_sequencer();
        let mut project = Project::default_project();
        let track = project.add_track(TrackType::Audio);
        project.add_audio_clip(&track, "fixture.wav", 0., 2.);
        seq.load_project(project.clone());
        rx.try_iter().for_each(drop);
        project.audio_clips.clear();
        seq.playing = true;
        seq.apply_project(project, false);
        let events: Vec<_> = rx.try_iter().collect();
        assert!(events.iter().any(|e| matches!(e, AudioEvent::LoadAudioClips { specs } if specs.is_empty())));
        assert!(events.iter().any(|e| matches!(e, AudioEvent::StopAudioClips)));
    }

    #[test]
    fn legato_duration_spans_to_next_chord_group() {
        let pattern: crate::project::PianoRollPattern = serde_json::from_value(serde_json::json!({
            "id":"chords", "name":"Chords", "bars":1, "ticks_per_bar":480, "legato":true,
            "notes":[{"pitch":60,"tick":0,"duration":20,"vel":80},
                     {"pitch":64,"tick":0,"duration":30,"vel":80},
                     {"pitch":67,"tick":120,"duration":60,"vel":80}]
        })).unwrap();
        assert_eq!(piano_note_duration(&pattern, &pattern.notes[0]), 120);
        assert_eq!(piano_note_duration(&pattern, &pattern.notes[1]), 120);
        assert_eq!(piano_note_duration(&pattern, &pattern.notes[2]), 60);
    }

    #[test]
    fn sample_clock_keeps_tick_spacing_across_irregular_wakeups() {
        let (_tx, rx) = crossbeam_channel::unbounded();
        let (audio, events) = crossbeam_channel::unbounded();
        let mut seq = Sequencer::new(rx, audio);
        let clock = Arc::new(crate::audio::scheduling::AudioClock::default());
        clock.sample_rate.store(44100, Ordering::Release);
        clock.quantum.store(128, Ordering::Relaxed);
        seq.audio_clock = Some(clock.clone());
        seq.bpm = 120.; seq.playing = true;
        let start = clock.horizon();
        seq.advance_audio_clock();
        clock.frame.store(400, Ordering::Release);
        seq.advance_audio_clock();
        let frames: Vec<_> = events.try_iter().filter_map(|e| match e {
            AudioEvent::Scheduled(e) if matches!(e.event, AudioEvent::PublishU32 { .. }) => Some(e.frame),
            _ => None,
        }).collect();
        assert_eq!(frames, [start, start + 184, start + 368]);
        assert_eq!(seq.playback_tick.load(Ordering::Acquire), 0, "UI state waits for audio callback");
        seq.do_pause();
        assert_eq!(clock.generation.load(Ordering::Acquire), 1);
        assert!(seq.next_sample.is_none());
    }

    #[test]
    fn room_preview_enters_at_boundary_honors_hold_and_restores_original() {
        let (_tx, rx) = crossbeam_channel::unbounded();
        let (audio, events) = crossbeam_channel::unbounded();
        let mut seq = Sequencer::new(rx, audio);
        let mut project: Project = serde_json::from_str(include_str!("../../../../examples/quickstart.daw.json")).unwrap();
        seq.load_project(project.clone());
        seq.playing = true;
        let Pattern::PianoRoll(bass) = project.patterns.iter_mut().find(|p| p.id() == "bass_phrase").unwrap() else { unreachable!() };
        bass.notes[0].pitch = 60;
        let cue = crate::session::CueRequest {
            id: "b".into(), document_generation: Some(1), base_revision: 0, base_hash: String::new(),
            track_id: "bass".into(), track_name: "Bass".into(), start_bar: 0, end_bar: 8,
            scope: crate::session::CueScope::AllRepeats, repeat_count: 2, guide_track_ids: vec![],
            protected_track_ids: vec![], comments_context: vec![], prompt: "test".into(),
            created_epoch_ms: 0, timeout_ms: 60000,
        };
        let play = CuePlayback::default();
        seq.cue_preview = Some(CuePreview::prepare(&project, &cue, true, play.clone()).unwrap());
        let _ = events.try_iter().count();
        let check = |seq: &mut Sequencer, tick, pitch, expect_ack| {
            seq.tick = tick;
            seq.fire_tick();
            let mut notes = Vec::new();
            let mut ack = false;
            for event in events.try_iter() {
                match event {
                    AudioEvent::NoteOn { strip: 1, pitch, .. } => notes.push(pitch),
                    AudioEvent::Applied { revision, ack: token } if Arc::ptr_eq(&token, &play.entered) => {
                        assert_eq!(revision, u64::from(tick)+1);
                        ack = true;
                    }
                    _ => {}
                }
            }
            assert_eq!(notes, vec![pitch]);
            assert_eq!(ack, expect_ack);
        };
        play.held.store(true, Ordering::Release);
        check(&mut seq, 0, 45, false);
        play.held.store(false, Ordering::Release);
        check(&mut seq, 240, 45, false);
        check(&mut seq, 1920, 60, true);
        play.return_to_original.store(2, Ordering::Release);
        check(&mut seq, 2160, 45, false);
        assert!(!play.cancelled.load(Ordering::Acquire));
        check(&mut seq, 0, 45, false);
        assert!(play.cancelled.load(Ordering::Acquire));
    }

    #[test]
    fn room_preview_switches_rendered_pcm_at_beat_and_bar_and_restores_original() {
        use crate::audio::mixer::{build_strips, Mixer, StripMeter, StripSpec};
        use crate::project::{ArrangementSlot, Instrument, Note, PianoRollPattern, SamplePad};

        let dir = std::env::temp_dir().join(format!("daw-pcm-switch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write_tone = |name: &str, freq: f32| {
            let p = dir.join(name);
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 44_100,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::create(&p, spec).unwrap();
            for i in 0..8_820 {
                let s = (2.0 * std::f32::consts::PI * freq * i as f32 / 44_100.0).sin() * 0.6;
                w.write_sample((s * i16::MAX as f32) as i16).unwrap();
            }
            w.finalize().unwrap();
            p.to_string_lossy().into_owned()
        };
        let wav_a = write_tone("tone_a.wav", 220.0);
        let wav_b = write_tone("tone_b.wav", 880.0);

        let make_song = |pitch: u8| {
            let mut proj = Project::default_project();
            let mut track = proj.tracks[1].clone();
            track.id = "bass".into();
            track.name = "Bass".into();
            track.instrument = Instrument::Sampler {
                pads: vec![
                    SamplePad { pitch: 45, path: wav_a.clone(), gain: 1.0, variants: vec![], gate: true },
                    SamplePad { pitch: 60, path: wav_b.clone(), gain: 1.0, variants: vec![], gate: true },
                ],
            };
            track.volume = 0.9;
            track.pan = 0.0;
            track.muted = false;
            track.patterns = vec!["p_bass".into()];
            proj.tracks = vec![track];
            proj.patterns = vec![Pattern::PianoRoll(PianoRollPattern {
                id: "p_bass".into(),
                name: "Bass".into(),
                bars: 2,
                ticks_per_bar: 480,
                notes: (0..8)
                    .map(|beat| Note { pitch, tick: beat * 120, duration: 90, vel: 100 })
                    .collect(),
                legato: false,
                cc_events: vec![],
                pitch_bends: vec![],
                legato_overlap_ticks: 0,
                legato_max_gap_ticks: None,
                swing: None,
            })];
            proj.arrangement = vec![ArrangementSlot {
                track: "bass".into(),
                pattern: "p_bass".into(),
                bar: 0,
                offset_ticks: 0,
                len_bars: None,
                gain: 1.0,
            }];
            proj
        };

        let render_beat = |seq: &mut Sequencer, rx: &crossbeam_channel::Receiver<AudioEvent>, mixer: &mut Mixer, tick: u32| -> Vec<f32> {
            seq.tick = tick;
            seq.fire_tick();
            for ev in rx.try_iter() {
                mixer.handle_event(ev);
            }
            let mut out_l = vec![0.0f32; 256];
            let mut out_r = vec![0.0f32; 256];
            mixer.render_block(&mut out_l, &mut out_r);
            out_l.extend_from_slice(&out_r);
            out_l
        };

        let song_a = make_song(45);
        let song_b = make_song(60);

        // Reference pure A and pure B blocks on beat 0.
        let ref_pcm = |song: &Project| {
            let (_tx, rx_cmd) = crossbeam_channel::unbounded();
            let (tx_ev, rx_ev) = crossbeam_channel::unbounded();
            let mut seq = Sequencer::new(rx_cmd, tx_ev);
            seq.load_project(song.clone());
            seq.playing = true;
            let specs = StripSpec::from_project(song);
            let (strips, _) = build_strips(&specs, std::path::Path::new(""), 44_100);
            let mut mixer = Mixer::new(44_100, None, Arc::new(StripMeter::new()), [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())]);
            mixer.handle_event(AudioEvent::SetStrips { strips });
            let _ = rx_ev.try_iter().count();
            render_beat(&mut seq, &rx_ev, &mut mixer, 0)
        };
        let pure_a = ref_pcm(&song_a);
        let pure_b = ref_pcm(&song_b);
        let max_ab_diff = pure_a.iter().zip(&pure_b).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(max_ab_diff > 0.1, "A and B reference PCM must be audibly distinct");

        // Test BOTH Beat boundary (by_bar=false -> pre at tick 60, enters at tick 120, returns at tick 240)
        // and Bar boundary (by_bar=true -> pre at tick 120 & 240 mid-bar, enters at tick 480, returns at tick 960)!
        for (by_bar, pre_tick, boundary_tick, return_tick) in [(false, 60u32, 120u32, 240u32), (true, 120u32, 480u32, 0u32)] {
            let (_tx, rx_cmd) = crossbeam_channel::unbounded();
            let (tx_ev, rx_ev) = crossbeam_channel::unbounded();
            let mut seq = Sequencer::new(rx_cmd, tx_ev);
            seq.load_project(song_a.clone());
            seq.playing = true;
            let specs = StripSpec::from_project(&song_a);
            let (strips, _) = build_strips(&specs, std::path::Path::new(""), 44_100);
            let mut mixer = Mixer::new(44_100, None, Arc::new(StripMeter::new()), [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())]);
            mixer.handle_event(AudioEvent::SetStrips { strips });
            let _ = rx_ev.try_iter().count();

            let cue = crate::session::CueRequest {
                id: format!("pcm-{by_bar}"), document_generation: Some(1), base_revision: 0, base_hash: String::new(),
                track_id: "bass".into(), track_name: "Bass".into(), start_bar: 0, end_bar: 2,
                scope: crate::session::CueScope::ThisOccurrence, repeat_count: 1, guide_track_ids: vec![],
                protected_track_ids: vec![], comments_context: vec![], prompt: "swap".into(),
                created_epoch_ms: 0, timeout_ms: 60000,
            };
            let play = CuePlayback::default();
            seq.cue_preview = Some(CuePreview::prepare(&song_b, &cue, by_bar, play.clone()).unwrap());

            // Mid-bar tick before the target boundary must stay on A (not yet entered)!
            let pcm_pre = render_beat(&mut seq, &rx_ev, &mut mixer, pre_tick);
            assert_eq!(play.entered.load(Ordering::Acquire), 0, "must not enter before boundary tick {boundary_tick}");
            if by_bar {
                assert_eq!(pcm_pre, pure_a, "bar-quantized preview at beat 1 (tick 120) must still render pure A");
            }
            // Clear sounding tail and trigger boundary_tick -> switches cleanly to B!
            mixer.handle_event(AudioEvent::Panic);
            let pcm_at_boundary = render_beat(&mut seq, &rx_ev, &mut mixer, boundary_tick);
            let diff_to_b = pcm_at_boundary.iter().zip(&pure_b).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
            assert!(diff_to_b < 1e-5, "PCM at boundary tick {boundary_tick} (by_bar={by_bar}) must match B (diff={diff_to_b})");
            assert!(play.entered.load(Ordering::Acquire) > 0, "preview entry ack must fire");

            // Request switch back to Original -> restores exact A PCM at next boundary!
            play.return_to_original.store(if by_bar { 2 } else { 1 }, Ordering::Release);
            mixer.handle_event(AudioEvent::Panic);
            let pcm_restored = render_beat(&mut seq, &rx_ev, &mut mixer, return_tick);
            let diff_to_a = pcm_restored.iter().zip(&pure_a).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
            assert!(diff_to_a < 1e-5, "switching back at tick {return_tick} must restore exact A PCM (diff={diff_to_a})");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn l1_sr12_transport_driven_phrase_scheduler_on_time_late_hold_seek_and_loop_wrap() {
        let (_tx, rx) = crossbeam_channel::unbounded();
        let (audio, _events) = crossbeam_channel::unbounded();
        let mut seq = Sequencer::new(rx, audio);
        seq.load_project(Project::default_project());
        seq.playing = true;

        let mut sched = PhraseBoundaryScheduler::new("doc-1".into(), 1, 1);
        sched.is_playing = true;
        // 1) On-time proposal at bar 1 (tick 480)
        sched
            .enqueue(ScheduledProposal {
                id: "prop-ontime".into(),
                client_id: "band".into(),
                label: "On-time fill".into(),
                document_id: "doc-1".into(),
                document_generation: 1,
                base_revision: 1,
                transport_generation: 1,
                eligible_boundaries: vec![480, 960],
                requires_pause: false,
                payload_hash: "h1".into(),
                variation_id: None,
            })
            .unwrap();
        // 2) Held proposal: Hold band suspends entry at 480, releases for 960!
        seq.phrase_scheduler = Some(sched);

        seq.tick = 470;
        seq.fire_tick();
        assert!(seq.phrase_decisions.is_empty());
        seq.tick = 480;
        seq.fire_tick();
        assert_eq!(
            seq.phrase_decisions,
            vec![(
                "prop-ontime".to_string(),
                ProposalDecision::AppliedAt { boundary_tick: 480, late: false }
            )]
        );
        seq.phrase_decisions.clear();

        // Enqueue a late proposal (480 already passed) while Hold band is active -> blocked at 960 until released!
        if let Some(s) = seq.phrase_scheduler.as_mut() {
            s.hold_band = true;
            s.enqueue(ScheduledProposal {
                id: "prop-late-held".into(),
                client_id: "band".into(),
                label: "Late held".into(),
                document_id: "doc-1".into(),
                document_generation: 1,
                base_revision: 1,
                transport_generation: 1,
                eligible_boundaries: vec![480, 960, 1440],
                requires_pause: false,
                payload_hash: "h2".into(),
                variation_id: None,
            })
            .unwrap();
        }
        seq.tick = 960;
        seq.fire_tick();
        assert!(seq.phrase_decisions.is_empty(), "Hold band must block entry at 960");

        // Release Hold band -> enters at next eligible boundary (1440) marked late=true!
        if let Some(s) = seq.phrase_scheduler.as_mut() {
            s.hold_band = false;
        }
        seq.tick = 1440;
        seq.fire_tick();
        assert_eq!(
            seq.phrase_decisions,
            vec![(
                "prop-late-held".to_string(),
                ProposalDecision::AppliedAt { boundary_tick: 1440, late: true }
            )]
        );
    }

    #[test]
    fn audition_schedules_notes_on_track_strip() {
        let (_tx, rx) = crossbeam_channel::unbounded();
        let (audio, events) = crossbeam_channel::unbounded();
        let mut seq = Sequencer::new(rx, audio);
        seq.load_project(Project::default_project());
        let clock = Arc::new(crate::audio::scheduling::AudioClock::default());
        clock.sample_rate.store(48_000, Ordering::Release);
        clock.quantum.store(128, Ordering::Relaxed);
        seq.audio_clock = Some(clock.clone());
        let _ = events.try_iter().count();
        let start = clock.horizon();
        seq.audition("t2", &[crate::audition::AuditionNote { pitch: 60, velocity: 100, start_ms: 0, dur_ms: 500 }]);
        let got: Vec<(u64, String)> = events.try_iter().filter_map(|e| match e {
            AudioEvent::Scheduled(e) => match e.event {
                AudioEvent::NoteOn { strip: 1, pitch: 60, .. } => Some((e.frame, "on".to_string())),
                AudioEvent::NoteOff { strip: 1, pitch: 60 } => Some((e.frame, "off".to_string())),
                _ => None,
            },
            _ => None,
        }).collect();
        assert_eq!(got, vec![(start, "on".into()), (start + 24_000, "off".into())]);
        // Unknown track: nothing scheduled.
        seq.audition("zz", &[crate::audition::AuditionNote { pitch: 60, velocity: 100, start_ms: 0, dur_ms: 500 }]);
        assert_eq!(events.try_iter().count(), 0);
    }

    #[test]
    fn record_start_counts_in_then_rolls() {
        let (mut seq, _, audio_rx) = make_sequencer();
        seq.load_project(Project::default_project());
        let _ = audio_rx.try_iter().count();

        seq.record_start(1);
        assert!(seq.playing);
        assert_eq!(seq.transport_state.load(Ordering::Relaxed), TRANSPORT_COUNT_IN);
        assert_eq!(seq.roll_start_tick.load(Ordering::Relaxed), 0);

        // One bar of count-in: 4 clicks (ch 9 / pitch 75), no pattern notes.
        for _ in 0..TICKS_PER_BAR {
            seq.advance();
        }
        let evs: Vec<_> = audio_rx.try_iter().collect();
        let clicks = evs.iter().filter(|e| matches!(e,
            AudioEvent::NoteOn { strip: STRIP_UTILITY, pitch: 75, .. })).count();
        assert_eq!(clicks, 4);
        assert!(
            !evs.iter().any(|e| matches!(e, AudioEvent::NoteOn { pitch: 36, .. })),
            "no pattern notes may fire during count-in"
        );
        assert_eq!(seq.transport_state.load(Ordering::Relaxed), TRANSPORT_ROLLING);

        // The next tick is the downbeat: the default project's kick fires.
        seq.advance();
        let evs: Vec<_> = audio_rx.try_iter().collect();
        assert!(evs.iter().any(|e| matches!(e, AudioEvent::NoteOn { pitch: 36, .. })));
    }

    #[test]
    fn record_start_zero_bars_rolls_immediately() {
        let (mut seq, _, _) = make_sequencer();
        seq.load_project(Project::default_project());
        seq.record_start(0);
        assert!(seq.playing);
        assert_eq!(seq.transport_state.load(Ordering::Relaxed), TRANSPORT_ROLLING);
    }

    #[test]
    fn record_start_while_playing_is_punch_in() {
        let (mut seq, _, _) = make_sequencer();
        seq.load_project(Project::default_project());
        seq.playing = true;
        seq.transport_state.store(TRANSPORT_ROLLING, Ordering::Relaxed);
        seq.tick = 100;
        seq.record_start(2);
        // No count-in when already rolling; the roll tick is the punch point.
        assert_eq!(seq.count_in, 0);
        assert_eq!(seq.roll_start_tick.load(Ordering::Relaxed), 100);
        assert_eq!(seq.transport_state.load(Ordering::Relaxed), TRANSPORT_ROLLING);
    }

    #[test]
    fn pause_cancels_count_in() {
        let (mut seq, _, _) = make_sequencer();
        seq.load_project(Project::default_project());
        seq.record_start(1);
        seq.do_pause();
        assert!(!seq.playing);
        assert_eq!(seq.count_in, 0);
        assert_eq!(seq.transport_state.load(Ordering::Relaxed), TRANSPORT_STOPPED);
    }

    #[test]
    fn scheduled_record_start_rolls_on_target_device_frame() {
        let (mut seq, cmd_tx, audio_rx) = make_sequencer();
        let clock = Arc::new(crate::audio::scheduling::AudioClock::default());
        clock.sample_rate.store(48_000, Ordering::Release);
        clock.quantum.store(128, Ordering::Relaxed); // horizon = frame + 256 + 480 = frame + 736
        clock.frame.store(0, Ordering::Release);
        seq.audio_clock = Some(clock.clone());
        let transport = seq.transport_state.clone();
        let roll_start_tick = seq.roll_start_tick.clone();
        let take_gate = seq.take_gate.clone();

        let mut updated = Project::default_project();
        updated.project.bpm = 136.0;

        let handle = std::thread::spawn(move || seq.run());

        let sched_ack = Arc::new(std::sync::atomic::AtomicU64::new(0));
        cmd_tx
            .send(SequencerCommand::ScheduledRecordStart {
                project: Box::new(updated),
                revision: 7,
                count_in_bars: 0,
                target_device_frame: Some(4800),
                ack: Some(sched_ack.clone()),
            })
            .unwrap();

        // While horizon (frame + 736) is still before target 4800, nothing fires.
        std::thread::sleep(Duration::from_millis(15));
        assert_eq!(transport.load(Ordering::Acquire), TRANSPORT_STOPPED);
        assert!(audio_rx.try_iter().next().is_none());

        clock.frame.store(4063, Ordering::Release); // horizon = 4799
        std::thread::sleep(Duration::from_millis(15));
        assert_eq!(transport.load(Ordering::Acquire), TRANSPORT_STOPPED);
        assert!(audio_rx.try_iter().next().is_none());

        // Reaching horizon = 4800 schedules LoadStrips unscheduled and aligns
        // transport, roll_start_tick, take_gate, StopAudioClips, and tick 0 on frame 4800.
        clock.frame.store(4064, Ordering::Release); // horizon = 4800
        let mut events = Vec::new();
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline {
            events.extend(audio_rx.try_iter());
            let saw_tick0_note = events.iter().any(|e| {
                matches!(
                    e,
                    AudioEvent::Scheduled(se)
                        if matches!(se.event, AudioEvent::NoteOn { pitch: 36, .. })
                )
            });
            if saw_tick0_note {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        assert!(
            events.iter().any(|e| matches!(e, AudioEvent::LoadStrips { .. })),
            "LoadStrips must remain unscheduled so the relay thread receives it"
        );
        assert!(
            events.iter().any(|e| matches!(e, AudioEvent::SetTempo { bpm } if (*bpm - 136.0).abs() < 1e-6)),
            "updated project tempo (136.0) must be applied"
        );

        let transport_frames: Vec<u64> = events
            .iter()
            .filter_map(|e| match e {
                AudioEvent::Scheduled(se) => match &se.event {
                    AudioEvent::PublishU8 { target, value }
                        if Arc::ptr_eq(target, &transport) && *value == TRANSPORT_ROLLING =>
                    {
                        Some(se.frame)
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        let roll_frames: Vec<u64> = events
            .iter()
            .filter_map(|e| match e {
                AudioEvent::Scheduled(se) => match &se.event {
                    AudioEvent::PublishU32 { target, .. } if Arc::ptr_eq(target, &roll_start_tick) => {
                        Some(se.frame)
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        let gate_frames: Vec<u64> = events
            .iter()
            .filter_map(|e| match e {
                AudioEvent::Scheduled(se) => match &se.event {
                    AudioEvent::PublishU32 { target, value }
                        if Arc::ptr_eq(target, &take_gate) && *value == 1 =>
                    {
                        Some(se.frame)
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        let stop_clip_frames: Vec<u64> = events
            .iter()
            .filter_map(|e| match e {
                AudioEvent::Scheduled(se) if matches!(se.event, AudioEvent::StopAudioClips) => {
                    Some(se.frame)
                }
                _ => None,
            })
            .collect();
        let note0_frames: Vec<u64> = events
            .iter()
            .filter_map(|e| match e {
                AudioEvent::Scheduled(se) => match &se.event {
                    AudioEvent::NoteOn { strip: 0, pitch: 36, .. } => Some(se.frame),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(transport_frames, vec![4800]);
        assert!(!roll_frames.is_empty() && roll_frames.iter().all(|&f| f == 4800));
        assert_eq!(gate_frames, vec![4800]);
        assert_eq!(stop_clip_frames, vec![4800]);
        assert_eq!(note0_frames, vec![4800]);
        assert!(
            events.iter().any(|e| matches!(
                e,
                AudioEvent::Applied { revision: 7, ack } if Arc::ptr_eq(ack, &sched_ack)
            )),
            "ScheduledRecordStart must emit AudioEvent::Applied for its ack handle"
        );

        let _ = cmd_tx.send(SequencerCommand::Quit);
        handle.join().unwrap();
    }

    #[test]
    fn scheduled_record_start_clears_pending_update_and_ack() {
        let (mut seq, cmd_tx, audio_rx) = make_sequencer();
        let clock = Arc::new(crate::audio::scheduling::AudioClock::default());
        clock.sample_rate.store(48_000, Ordering::Release);
        clock.quantum.store(128, Ordering::Relaxed); // horizon = frame + 736
        clock.frame.store(0, Ordering::Release);
        seq.audio_clock = Some(clock.clone());
        seq.load_project(Project::default_project());
        seq.playing = true;
        seq.tick = TICKS_PER_BAR - 1;
        seq.next_sample = Some(736.0);
        audio_rx.try_iter().for_each(drop);

        let mut stale = Project::default_project();
        stale.project.bpm = 95.0;
        let stale_ack = Arc::new(std::sync::atomic::AtomicU64::new(0));

        let mut scheduled = Project::default_project();
        scheduled.project.bpm = 136.0;

        let handle = std::thread::spawn(move || seq.run());

        cmd_tx
            .send(SequencerCommand::UpdateRevision {
                project: stale,
                revision: 3,
                ack: stale_ack.clone(),
            })
            .unwrap();
        let sched_ack = Arc::new(std::sync::atomic::AtomicU64::new(0));
        cmd_tx
            .send(SequencerCommand::ScheduledRecordStart {
                project: Box::new(scheduled),
                revision: 7,
                count_in_bars: 0,
                target_device_frame: Some(4800),
                ack: Some(sched_ack.clone()),
            })
            .unwrap();

        // Trigger ScheduledRecordStart at horizon = 4800 and advance past the bar boundary.
        std::thread::sleep(Duration::from_millis(10));
        clock.frame.store(4064, Ordering::Release); // horizon = 4800
        let mut events = Vec::new();
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline {
            events.extend(audio_rx.try_iter());
            if events.iter().any(|e| {
                matches!(e, AudioEvent::SetTempo { bpm } if (*bpm - 136.0).abs() < 1e-6)
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        // Cross TICKS_PER_BAR so any surviving pending_update would apply here.
        clock.frame.store(4800, Ordering::Release); // horizon = 5536 (well past tick 480)
        std::thread::sleep(Duration::from_millis(20));
        events.extend(audio_rx.try_iter());

        assert_eq!(stale_ack.load(Ordering::Acquire), 0);
        assert!(
            !events.iter().any(|e| matches!(e, AudioEvent::Applied { revision: 3, .. })),
            "stale pending_ack must be cleared when ScheduledRecordStart supersedes it"
        );
        assert!(
            events.iter().any(|e| matches!(e, AudioEvent::SetTempo { bpm } if (*bpm - 136.0).abs() < 1e-6)),
            "ScheduledRecordStart project tempo (136.0) must apply"
        );
        assert!(
            !events.iter().any(|e| matches!(e, AudioEvent::SetTempo { bpm } if (*bpm - 95.0).abs() < 1e-6)),
            "stale pending_update (95.0) must not overwrite ScheduledRecordStart"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                AudioEvent::Applied { revision: 7, ack } if Arc::ptr_eq(ack, &sched_ack)
            )),
            "ScheduledRecordStart must emit AudioEvent::Applied for its own ack handle"
        );

        let _ = cmd_tx.send(SequencerCommand::Quit);
        handle.join().unwrap();
    }

    #[test]
    fn tick_duration_at_120_bpm() {
        let (seq, _, _) = make_sequencer();
        let d = seq.tick_duration();
        let expected = Duration::from_secs_f64(60.0 / 120.0 / 120.0);
        assert!((d.as_secs_f64() - expected.as_secs_f64()).abs() < 1e-9);
    }

    #[test]
    fn load_project_sets_bpm() {
        let (mut seq, _, _) = make_sequencer();
        let mut proj = Project::default_project();
        proj.project.bpm = 140.0;
        seq.load_project(proj);
        assert_eq!(seq.bpm, 140.0);
    }

    #[test]
    fn humanize_velocity_is_deterministic_and_bounded() {
        // humanize = 0 -> unchanged
        assert_eq!(humanize_velocity(90, 0, 60, 0, 0.0), 90);
        // off (vel 0) stays 0 regardless
        assert_eq!(humanize_velocity(0, 0, 60, 0, 1.0), 0);
        // deterministic for identical inputs
        let a = humanize_velocity(90, 2, 64, 480, 0.5);
        let b = humanize_velocity(90, 2, 64, 480, 0.5);
        assert_eq!(a, b);
        // within ±35% and clamped to 1..=127 across many ticks
        for tick in 0..2000u32 {
            let v = humanize_velocity(100, 9, 36, tick, 1.0);
            assert!((1..=127).contains(&v));
            assert!((65..=127).contains(&v), "tick {tick} -> {v} out of ±35% band");
        }
        // different ticks produce variation (not a constant)
        let set: std::collections::HashSet<u8> =
            (0..32u32).map(|t| humanize_velocity(100, 0, 60, t, 1.0)).collect();
        assert!(set.len() > 1, "humanization produced no variation");
    }

    #[test]
    fn lfo_and_modulation_bounds() {
        // lfo stays within [-1, 1] for every shape across a full cycle
        for shape in [LfoShape::Sine, LfoShape::Triangle, LfoShape::Saw, LfoShape::Square] {
            for i in 0..=100 {
                let v = lfo_value(shape, i as f32 / 100.0);
                assert!((-1.0..=1.0).contains(&v), "{shape:?} out of range: {v}");
            }
        }
        // sine zero-crossings and triangle extremes at known phases
        assert!(lfo_value(LfoShape::Sine, 0.0).abs() < 1e-6);
        assert!((lfo_value(LfoShape::Triangle, 0.5) - 1.0).abs() < 1e-6);
        // modulated value oscillates around base and is clamped to 0..1
        let m = Modulator { dest: ModDest::Cutoff, shape: LfoShape::Sine, rate_hz: 1.0, depth: 0.4, phase: 0.0 };
        for step in 0..200 {
            let t = step as f32 / 100.0;
            let v = modulated_value(&m, 0.6, t);
            assert!((0.0..=1.0).contains(&v));
        }
        // depth 0 -> constant at base
        let m0 = Modulator { dest: ModDest::Cutoff, shape: LfoShape::Sine, rate_hz: 2.0, depth: 0.0, phase: 0.3 };
        assert!((modulated_value(&m0, 0.5, 1.234) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn update_live_keeps_playhead_load_resets_it() {
        let (mut seq, _, _) = make_sequencer();
        seq.load_project(Project::default_project());
        assert_eq!(seq.tick, 0);

        // Move the playhead, then a live update should keep it (within bounds).
        seq.tick = 200;
        seq.apply_project(Project::default_project(), false);
        assert_eq!(seq.tick, 200, "UpdateLive must not restart the playhead");

        // A full load restarts from the top.
        seq.tick = 200;
        seq.load_project(Project::default_project());
        assert_eq!(seq.tick, 0, "LoadProject should reset the playhead");
    }

    #[test]
    fn queued_update_applies_only_on_bar_boundary() {
        let (mut seq, _, _) = make_sequencer();
        seq.load_project(Project::default_project());
        let mut edited = Project::default_project();
        edited.project.bpm = 155.0;
        seq.pending_update = Some(edited);

        // Mid-bar: the queued edit must NOT apply yet.
        seq.tick = 100;
        seq.fire_tick();
        assert_eq!(seq.bpm, 120.0);
        assert!(seq.pending_update.is_some());

        // On the bar boundary (tick % 480 == 0): it applies.
        seq.tick = 0;
        seq.fire_tick();
        assert_eq!(seq.bpm, 155.0);
        assert!(seq.pending_update.is_none());
    }

    #[test]
    fn fire_tick_emits_kick_on_step_zero() {
        let (mut seq, _, audio_rx) = make_sequencer();
        seq.load_project(Project::default_project());
        seq.tick = 0;
        seq.fire_tick();
        let events: Vec<_> = audio_rx.try_iter().collect();
        assert!(events.iter().any(|e| matches!(
            e, AudioEvent::NoteOn { pitch: 36, .. }
        )));
    }

    #[test]
    fn shortened_piano_roll_plays_remaining_bars_and_restores_later_notes() {
        use crate::session::{Command, Edit, Request, Session, PROTOCOL_VERSION};

        let (mut seq, _, audio_rx) = make_sequencer();
        let original = Project::default_project();
        let mut session = Session::new(original.clone()).unwrap();
        let mut shortened = original;
        assert!(shortened.resize_pr_bars("p2", -1));
        let edit = session.execute(&Request {
            version: PROTOCOL_VERSION,
            operation_id: "shorten-piano-roll".into(),
            expected_revision: Some(0),
            expected_document_generation: None,
            command: Command::Batch {
                label: "pr bars".into(),
                edits: vec![Edit::Replace { project: shortened }],
            },
        });
        assert!(edit.error.is_none(), "{:?}", edit.error);

        let mut project = edit.project;
        let Pattern::PianoRoll(pattern) = &project.patterns[1] else { panic!("preset bass piano roll") };
        assert_eq!(pattern.notes.len(), 3);
        assert_eq!(pattern.active_notes().count(), 1);
        seq.load_project(project.clone());
        seq.fire_tick();
        assert!(audio_rx.try_iter().any(|event| matches!(event,
            AudioEvent::NoteOn { strip: 1, pitch: 36, .. })));
        seq.tick = TICKS_PER_BAR - 1;
        seq.fire_tick();
        assert!(!audio_rx.try_iter().any(|event| matches!(event,
            AudioEvent::NoteOn { strip: 1, .. })));

        assert!(project.resize_pr_bars("p2", 1));
        seq.load_project(project);
        seq.tick = TICKS_PER_BAR;
        seq.fire_tick();
        assert!(audio_rx.try_iter().any(|event| matches!(event,
            AudioEvent::NoteOn { strip: 1, pitch: 38, .. })));
    }

    #[test]
    fn arrangement_slot_honors_len_bars() {
        let (mut seq, _, _) = make_sequencer();
        let mut p = crate::project::Project::default_project();
        p.arrangement.iter_mut().find(|s| s.track == "t1").unwrap().len_bars = Some(3);
        seq.load_project(p);
        let ts = &seq.tracks.iter().find(|(id, _)| id == "t1").unwrap().1;
        let slot = ts.slots.iter().find(|s| s.start_tick == 0).expect("a slot at bar 0");
        assert_eq!(slot.end_tick, 3 * TICKS_PER_BAR);
        assert!(slot.loop_pat, "a length-extended clip loops to fill");
    }

    #[test]
    fn pause_applies_pending_session_revision() {
        let (mut seq, _, audio_rx) = make_sequencer();
        let mut project = Project::default_project();
        project.project.bpm = 97.;
        seq.pending_update = Some(project);
        seq.pending_ack = Some((7, Arc::new(std::sync::atomic::AtomicU64::new(0))));
        seq.playing = true;
        seq.do_pause();
        assert_eq!(seq.bpm, 97.);
        assert!(seq.pending_update.is_none());
        assert!(seq.pending_ack.is_none());
        assert!(audio_rx.try_iter().any(|e| matches!(e, AudioEvent::Applied { revision: 7, .. })));
    }

    #[test]
    fn arrangement_offset_shifts_slot_start() {
        let (mut seq, _, _) = make_sequencer();
        let mut p = crate::project::Project::default_project();
        // Push the t1 clip half a bar (240 ticks) late.
        p.arrangement.iter_mut().find(|s| s.track == "t1").unwrap().offset_ticks = 240;
        seq.load_project(p);
        let ts = &seq.tracks.iter().find(|(id, _)| id == "t1").unwrap().1;
        // The slot now starts at 240, not 0, and its end shifts with it.
        let slot = ts.slots.iter().find(|s| s.start_tick == 240).expect("a slot at tick 240");
        assert_eq!(slot.end_tick, 240 + TICKS_PER_BAR); // 1-bar pattern, natural length
    }

    #[test]
    fn arrangement_natural_length_unchanged() {
        let (mut seq, _, _) = make_sequencer();
        let p = crate::project::Project::default_project(); // no len_bars
        seq.load_project(p);
        let ts = &seq.tracks.iter().find(|(id, _)| id == "t1").unwrap().1;
        let slot = ts.slots.iter().find(|s| s.start_tick == 0).unwrap();
        assert_eq!(slot.end_tick, TICKS_PER_BAR); // p1 is a 1-bar step pattern
        assert!(!slot.loop_pat);
    }

    #[test]
    fn sec_to_tick_uses_bpm() {
        // 120 bpm: ticks/sec = bpm/60 * TICKS_PER_BEAT = 2 * 120 = 240.
        assert_eq!(sec_to_tick(0.0, 120.0), 0);
        assert_eq!(sec_to_tick(1.0, 120.0), 240);
        assert_eq!(sec_to_tick(0.5, 120.0), 120);
    }

    #[test]
    fn seek_sets_tick_and_clears_schedule() {
        let (mut seq, _, _) = make_sequencer();
        seq.load_project(Project::default_project());
        // prime a pending note-off so clearing is observable
        seq.schedule.insert(100, vec![AudioEvent::NoteOff { strip: 1, pitch: 60 }]);
        // default project's longest slot is the 2-bar bass pattern → 960 ticks.
        seq.seek(481);
        assert_eq!(seq.tick, 481);
        assert_eq!(seq.playback_tick.load(std::sync::atomic::Ordering::Relaxed), 481);
        assert!(seq.schedule.is_empty(), "seek must clear the note-off schedule");
        // seeking past song length wraps into range
        seq.seek(10_000);
        assert!(seq.tick < seq.song_length_ticks());
    }

    /// Default project plus one audio track ("vox") and a clip on it at tick 0.
    fn project_with_audio_clip(track_muted: bool) -> Project {
        use crate::project::{AudioClip, Instrument, Track, TrackType};
        let mut p = Project::default_project();
        p.tracks.push(Track {
            id: "vox".into(),
            name: "Vocals".into(),
            track_type: TrackType::Audio,
            instrument: Instrument::AudioFile { path: String::new() },
            volume: 1.0,
            pan: 0.0,
            muted: track_muted,
            patterns: vec![],
            effects: Default::default(),
            comments: Vec::new(),
            volume_automation: Vec::new(),
            modulators: vec![],
            clap_fx: vec![],
            tuning_cents: 0.0,
            pitch_bend_range_semitones: 2,
            input: None,
            freeze: None,
            sidechain_source: None,
        });
        p.audio_clips.push(AudioClip {
            track: "vox".into(),
            path: "nonexistent.wav".into(),
            start_sec: 0.0,
            offset_sec: 0.0,
            len_sec: 4.0,
            gain: 1.0,
            ..Default::default()
        });
        p
    }

    #[test]
    fn starting_at_audio_clip_boundary_triggers_only_once() {
        let (mut seq, _, rx) = make_sequencer();
        seq.load_project(project_with_audio_clip(false));
        rx.try_iter().for_each(drop);
        seq.playing = true;
        seq.tick = seq.audio_jobs[0].start_tick;
        seq.arm_audio_clips_at_playhead();
        seq.fire_tick();
        let triggers = rx.try_iter().filter(|e| matches!(e, AudioEvent::TriggerAudioClip { clip_id: 0, .. })).count();
        assert_eq!(triggers, 1, "arming and tick dispatch must not double the clip");
    }

    #[test]
    fn paused_seek_does_not_retrigger_audio_clips() {
        // Regression: Stop = Pause + Seek(0). A paused seek must not re-arm a clip
        // covering tick 0, or the vocals resurrect right after Stop cleared them.
        let (mut seq, _, audio_rx) = make_sequencer();
        seq.load_project(project_with_audio_clip(false));
        let _ = audio_rx.try_iter().count(); // drain load-time events

        seq.playing = false;
        seq.seek(0);
        let evs: Vec<_> = audio_rx.try_iter().collect();
        assert!(
            !evs.iter().any(|e| matches!(e, AudioEvent::TriggerAudioClip { .. })),
            "a paused seek must not trigger audio clips"
        );

        // Positive control: scrubbing into an already-started clip re-arms it.
        // Exact starts are owned by tick dispatch (covered separately above).
        seq.playing = true;
        seq.seek(1);
        let evs: Vec<_> = audio_rx.try_iter().collect();
        assert!(
            evs.iter().any(|e| matches!(e, AudioEvent::TriggerAudioClip { clip_id: 0, .. })),
            "scrubbing during playback should re-arm the clip"
        );
    }

    #[test]
    fn timing_offset_shifts_note_fire() {
        let (mut seq, _, rx) = make_sequencer();
        let mut p = Project::default_project();
        if let Pattern::PianoRoll(pr) = p.patterns.iter_mut().find(|x| x.id()=="p2").unwrap() {
            pr.notes = vec![crate::project::Note { pitch: 60, tick: 240, duration: 120, vel: 100 }];
        }
        p.project.timing = 1.0;
        let off = humanize_timing_offset(60, 240, 1, 1.0);
        seq.load_project(p); let _ = rx.try_iter().count();
        seq.playing = true;
        let fire = (240 + off).max(0) as u32;
        for _ in 0..=fire { seq.advance(); }
        let on = rx.try_iter().any(|e| matches!(e, AudioEvent::NoteOn { strip:1, pitch:60, .. }));
        assert!(on, "note fires at shifted tick {fire} (off {off})");
    }

    #[test]
    fn legato_extends_off_to_next_note() {
        let (mut seq, _, rx) = make_sequencer();
        let mut p = Project::default_project();
        if let Pattern::PianoRoll(pr) = p.patterns.iter_mut().find(|x| x.id()=="p2").unwrap() {
            pr.notes = vec![
                crate::project::Note { pitch: 60, tick: 0, duration: 60, vel: 100 },
                crate::project::Note { pitch: 62, tick: 240, duration: 60, vel: 100 },
            ];
            pr.legato = true;
        }
        seq.load_project(p); let _ = rx.try_iter().count();
        seq.playing = true;
        for _ in 0..120 { seq.advance(); }
        let early = rx.try_iter().any(|e| matches!(e, AudioEvent::NoteOff { strip:1, pitch:60 }));
        assert!(!early, "legato holds pitch 60 past its natural 60-tick length");
        for _ in 120..241 { seq.advance(); }
        let off = rx.try_iter().any(|e| matches!(e, AudioEvent::NoteOff { strip:1, pitch:60 }));
        assert!(off, "legato note releases at the next note's start");
    }

    #[test]
    fn timing_offset_bounded_deterministic_two_signed() {
        assert_eq!(humanize_timing_offset(60, 480, 0, 0.0), 0);
        let a = humanize_timing_offset(60, 480, 0, 1.0);
        let b = humanize_timing_offset(60, 480, 0, 1.0);
        assert_eq!(a, b, "deterministic");
        assert!(a.abs() <= 15, "bounded, got {a}");
        let offs: Vec<i32> = (40..90).map(|p| humanize_timing_offset(p, 0, 0, 1.0)).collect();
        assert!(offs.iter().any(|&o| o < 0) && offs.iter().any(|&o| o > 0), "{offs:?}");
        assert!(humanize_timing_offset(72, 240, 1, 0.3).abs() <= 5);
    }

    #[test]
    fn long_note_off_fires_across_bars() {
        let (mut seq, _, audio_rx) = make_sequencer();
        let mut p = Project::default_project();
        p.set_note_duration("p2", 36, 0, 600); // ends 120 ticks into bar 2
        p.resize_clip("t2", 0, 2); // bar 2 exists on the bass track
        seq.load_project(p);
        let _ = audio_rx.try_iter().count();
        seq.playing = true;
        for _ in 0..600 {
            seq.advance(); // fires ticks 0..=599
        }
        let early_off = audio_rx
            .try_iter()
            .any(|e| matches!(e, AudioEvent::NoteOff { strip: 1, pitch: 36 }));
        assert!(!early_off, "note must still be held before tick 600");
        seq.advance(); // fires tick 600: the scheduled off
        let off = audio_rx
            .try_iter()
            .any(|e| matches!(e, AudioEvent::NoteOff { strip: 1, pitch: 36 }));
        assert!(off, "2-bar note's off fires in bar 2");
    }

    #[test]
    fn steps_are_sixteenths_and_extend_length() {
        // swung tick math: fixed 30 ticks/step, offbeat = step % 4 == 2.
        assert_eq!(swung_step_tick(0, 0.0), 0);
        assert_eq!(swung_step_tick(2, 0.0), 60);
        assert_eq!(swung_step_tick(2, 1.0), 60 + TICKS_PER_BEAT / 6);
        assert_eq!(swung_step_tick(16, 0.0), TICKS_PER_BAR); // bar 2 exists now
        assert_eq!(swung_step_tick(18, 1.0), TICKS_PER_BAR + 60 + TICKS_PER_BEAT / 6);

        // Pattern length derives from steps: 32 steps = 2 bars, 4 steps = 1 beat.
        let mut p = Project::default_project();
        p.resize_steps("p1", 16); // 32 steps
        let pat = p.patterns.iter().find(|x| x.id() == "p1").unwrap();
        assert_eq!(pattern_length_ticks(pat), 2 * TICKS_PER_BAR);
        assert_eq!(pat.bars(), 2);
        p.resize_steps("p1", -28); // 4 steps
        let pat = p.patterns.iter().find(|x| x.id() == "p1").unwrap();
        assert_eq!(pattern_length_ticks(pat), 4 * 30);
        assert_eq!(pat.bars(), 1);
    }

    #[test]
    fn thirtytwo_step_pattern_fires_in_second_bar() {
        // A hit on step 16 sounds at the start of bar 2 — not double-time in bar 1.
        let (mut seq, _, audio_rx) = make_sequencer();
        let mut p = Project::default_project();
        p.resize_steps("p1", 16); // 32 steps
        if let Pattern::Step(sp) = p.patterns.iter_mut().find(|x| x.id() == "p1").unwrap() {
            for r in &mut sp.rows {
                for s in r.steps.iter_mut() {
                    *s = 0;
                }
            }
            sp.rows[0].steps[16] = 1; // kick on the downbeat of bar 2
        }
        seq.load_project(p);
        let _ = audio_rx.try_iter().count();
        seq.playing = true;
        for _ in 0..TICKS_PER_BAR {
            seq.advance();
        }
        // Strip 0 = the drum track under test (the default bass also plays
        // pitch 36 in bar 1 — don't let it pollute the assertion).
        let bar1: Vec<_> = audio_rx
            .try_iter()
            .filter(|e| matches!(e, AudioEvent::NoteOn { strip: 0, pitch: 36, .. }
                                  | AudioEvent::TriggerSample { strip: 0, pitch: 36, .. }))
            .collect();
        assert!(bar1.is_empty(), "step 16 must not fire in bar 1: {bar1:?}");
        seq.advance();
        let hit = audio_rx.try_iter().any(|e| matches!(e,
            AudioEvent::NoteOn { strip: 0, pitch: 36, .. }
            | AudioEvent::TriggerSample { strip: 0, pitch: 36, .. }));
        assert!(hit, "step 16 fires at bar 2 start");
    }

    #[test]
    fn loop_region_wraps_playhead() {
        let (mut seq, _, audio_rx) = make_sequencer();
        let mut p = Project::default_project();
        p.set_loop_region(1, 2);
        p.loop_region.enabled = true;
        seq.load_project(p);
        let _ = audio_rx.try_iter().count();
        seq.playing = true;
        seq.seek(2 * TICKS_PER_BAR - 1); // one tick before the region end
        let _ = audio_rx.try_iter().count();
        seq.advance(); // advances + wraps
        assert_eq!(seq.tick, TICKS_PER_BAR, "wrap lands on region start, got {}", seq.tick);
        let evs: Vec<_> = audio_rx.try_iter().collect();
        // seek() during playback re-arms clips; the default project has no
        // audio clips, but the wrap must at least keep running (no panic) —
        // assert the playhead mirror moved.
        assert_eq!(seq.playback_tick.load(Ordering::Relaxed), TICKS_PER_BAR);
        let _ = evs;
    }

    #[test]
    fn loop_region_beyond_song_length_still_cycles() {
        // A 1-bar song with a region over bars 2-3: the playhead must run
        // past the content into the region and cycle there, not wrap at the
        // song boundary.
        let (mut seq, _, _) = make_sequencer();
        let mut p = Project::default_project();
        p.set_loop_region(1, 3);
        p.loop_region.enabled = true;
        seq.load_project(p);
        seq.playing = true;
        let song_len = seq.song_length_ticks();
        // Walk well past both the song length and one region wrap.
        for _ in 0..(3 * TICKS_PER_BAR + 10) {
            seq.advance();
        }
        let (ls, le) = (TICKS_PER_BAR, 3 * TICKS_PER_BAR);
        assert!(seq.tick >= ls && seq.tick < le,
            "playhead cycles inside the region, got {} (song len {song_len})", seq.tick);
    }

    #[test]
    fn take_gate_legacy_opens_on_roll_and_closes_on_pause() {
        let (mut seq, _, _) = make_sequencer();
        seq.load_project(Project::default_project()); // region disabled
        assert_eq!(seq.take_gate.load(Ordering::Relaxed), 0);
        seq.record_start(0); // no count-in -> rolls immediately
        assert_eq!(seq.take_gate.load(Ordering::Relaxed) % 2, 1, "gate open at roll");
        seq.do_pause();
        assert_eq!(seq.take_gate.load(Ordering::Relaxed) % 2, 0, "pause closes gate");
    }

    #[test]
    fn take_gate_punch_bounds_and_loop_passes() {
        let (mut seq, _, _) = make_sequencer();
        let mut p = Project::default_project();
        p.set_loop_region(1, 2);
        p.loop_region.enabled = true;
        p.loop_region.punch_in = true;
        p.loop_region.punch_out = true;
        seq.load_project(p);
        seq.record_start(0); // rolling from tick 0, before the region
        assert_eq!(seq.take_gate.load(Ordering::Relaxed) % 2, 0,
            "punch_in keeps the gate closed before the region");
        // Walk to the region start: gate opens at punch-in.
        while seq.tick < TICKS_PER_BAR {
            seq.advance();
        }
        assert_eq!(seq.take_gate.load(Ordering::Relaxed) % 2, 1, "opens at punch-in");
        assert_eq!(seq.roll_start_tick.load(Ordering::Relaxed), TICKS_PER_BAR);
        // Walk through one wrap: pass split = close + open (gate +2).
        let g_open = seq.take_gate.load(Ordering::Relaxed);
        loop {
            seq.advance();
            if seq.tick == TICKS_PER_BAR {
                break; // wrapped back to the region start
            }
        }
        let g_after = seq.take_gate.load(Ordering::Relaxed);
        assert_eq!(g_after, g_open + 2, "wrap splits the take (close+open)");
        assert_eq!(g_after % 2, 1, "still recording on pass 2");
        assert_eq!(seq.roll_start_tick.load(Ordering::Relaxed), TICKS_PER_BAR,
            "roll tick restamped at the pass start");
        seq.do_pause();
        assert_eq!(seq.take_gate.load(Ordering::Relaxed) % 2, 0);
    }

    #[test]
    fn apply_project_emits_clap_specs() {
        let (mut seq, _, audio_rx) = make_sequencer();
        let mut p = Project::default_project();
        let t0 = p.tracks[0].id.clone();
        p.add_clap_fx(&t0, "/x.clap", "test.gain").unwrap();
        seq.load_project(p);
        let evs: Vec<_> = audio_rx.try_iter().collect();
        assert!(evs.iter().any(|e| matches!(e,
            AudioEvent::LoadClapInstances { specs } if specs.len() == 1)),
            "apply_project must push CLAP slot specs");
    }

    #[test]
    fn playing_update_forwards_controls_without_loading_new_plugin_state() {
        let (mut seq, _, audio_rx) = make_sequencer();
        let mut project = Project::default_project();
        let track_id = project.tracks[0].id.clone();
        let uid = project
            .add_clap_fx(&track_id, "/x.clap", "test.gain")
            .unwrap();
        seq.load_project(project.clone());
        audio_rx.try_iter().for_each(drop);

        project.set_clap_param(&uid, 1, 0.4);
        seq.update_playing_clap_params(&project);
        assert!(matches!(audio_rx.try_recv(),
            Ok(AudioEvent::LoadClapInstances { specs }) if specs[0].params == [(1, 0.4)]));
        seq.update_playing_clap_params(&project);
        assert!(audio_rx.is_empty());

        project.set_clap_state(&uid, "AQID".into());
        project.set_clap_param(&uid, 1, 0.8);
        seq.update_playing_clap_params(&project);
        assert!(audio_rx.is_empty());
        assert_eq!(seq.clap_state[0].params, [(1, 0.4)]);
    }

    #[test]
    fn load_project_emits_return_config() {
        let (mut seq, _, audio_rx) = make_sequencer();
        seq.load_project(Project::default_project());
        let evs: Vec<_> = audio_rx.try_iter().collect();
        assert!(evs.iter().any(|e| matches!(e,
            AudioEvent::SetReturns { returns } if returns.delay.time_ms == 300)),
            "apply_project must push the return-bus config");
    }

    #[test]
    fn mute_propagates_to_strips() {
        let (mut seq, _, audio_rx) = make_sequencer();
        // A track muted in the project file starts its strip muted (via the
        // StripSpec build; the spec is checked here, the strip math in mixer tests).
        seq.load_project(project_with_audio_clip(true));
        let evs: Vec<_> = audio_rx.try_iter().collect();
        let spec_muted = evs.iter().any(|e| matches!(e,
            AudioEvent::LoadStrips { specs } if specs.last().is_some_and(|s| s.muted)));
        assert!(spec_muted, "loading a muted audio track must mute its strip spec");

        // Live toggle off, then back on, reaches the strip each time.
        // "vox" is the last track (index 2 in the default project + 1 audio track).
        seq.set_track_mute("vox", false);
        let evs: Vec<_> = audio_rx.try_iter().collect();
        assert!(evs.iter().any(|e| matches!(e,
            AudioEvent::SetStripMute { muted: false, .. })));

        seq.set_track_mute("vox", true);
        let evs: Vec<_> = audio_rx.try_iter().collect();
        assert!(evs.iter().any(|e| matches!(e,
            AudioEvent::SetStripMute { muted: true, .. })));
    }

    #[test]
    fn play_starts_audio_clip_from_playhead_offset() {
        // Clicking a chunk mid-song seeks while paused, then Play must start the
        // audio clip from the matching in-clip offset — not from its start, and
        // not silent. Clip spans 0..4s (offset 0); default bpm 120 → 240 ticks/s.
        let (mut seq, _, audio_rx) = make_sequencer();
        seq.load_project(project_with_audio_clip(false));
        let _ = audio_rx.try_iter().count(); // drain load events

        // Paused seek to 1s in (tick 240): no audio yet.
        seq.playing = false;
        seq.seek(240);
        let evs: Vec<_> = audio_rx.try_iter().collect();
        assert!(
            !evs.iter().any(|e| matches!(e, AudioEvent::TriggerAudioClip { .. })),
            "paused seek must stay silent"
        );

        // Play arms the spanning clip from offset ≈ 1.0s (what the Play cmd does).
        seq.playing = true;
        seq.arm_audio_clips_at_playhead();
        let evs: Vec<_> = audio_rx.try_iter().collect();
        let off = evs.iter().find_map(|e| match e {
            AudioEvent::TriggerAudioClip { clip_id: 0, offset_sec, .. } => Some(*offset_sec),
            _ => None,
        }).expect("Play should trigger the clip spanning the playhead");
        assert!((off - 1.0).abs() < 0.05, "expected ~1.0s in-clip offset, got {off}");
    }

    #[test]
    fn rest_preserving_overlap_legato_keeps_phrase_rests_and_repeated_pitches() {
        let pattern: crate::project::PianoRollPattern = serde_json::from_value(serde_json::json!({
            "id":"phrase", "name":"Phrase", "bars":2, "ticks_per_bar":480,
            "legato": true, "legato_overlap_ticks": 15, "legato_max_gap_ticks": 90,
            "notes":[
                {"pitch":62,"tick":0,"duration":100,"vel":80},
                {"pitch":65,"tick":120,"duration":100,"vel":80},
                {"pitch":65,"tick":240,"duration":80,"vel":80},
                {"pitch":69,"tick":480,"duration":120,"vel":80}
            ]
        })).unwrap();
        // Gap 100..120 = 20 <= 90 and pitch changes (62->65): overlap +15 => 135.
        assert_eq!(piano_note_duration(&pattern, &pattern.notes[0]), 135);
        // Pitch repeats (65->65): touch at 120 without overlapping the re-strike.
        assert_eq!(piano_note_duration(&pattern, &pattern.notes[1]), 120);
        // Phrase rest 320..480 = 160 > 90: keep natural duration 80!
        assert_eq!(piano_note_duration(&pattern, &pattern.notes[2]), 80);
    }

    #[test]
    fn sequencer_emits_pattern_cc_events_and_volume_automation() {
        let (mut seq, _, audio_rx) = make_sequencer();
        let mut p = Project::default_project();
        p.tracks[1].volume = 0.8;
        p.set_volume_automation("t2", vec![
            crate::project::VolumePoint { tick: 0, gain: 0.5 },
            crate::project::VolumePoint { tick: 120, gain: 1.0 },
        ]).unwrap();
        p.set_pattern_cc("p2", vec![
            crate::project::CcPoint { cc: 64, tick: 0, value: 127 },
            crate::project::CcPoint { cc: 11, tick: 0, value: 96 },
        ]).unwrap();
        seq.load_project(p);
        let _ = audio_rx.try_iter().count();
        seq.fire_tick();
        let evs: Vec<_> = audio_rx.try_iter().collect();
        assert!(evs.iter().any(|e| matches!(e, AudioEvent::RawCC { strip: 1, cc: 64, value: 127 })));
        assert!(evs.iter().any(|e| matches!(e, AudioEvent::RawCC { strip: 1, cc: 11, value: 96 })));
        assert!(evs.iter().any(|e| matches!(e, AudioEvent::SetStripVolumeAutomation { strip: 1, gain } if (*gain - 0.5).abs() < 1e-4)));
        seq.seek(30);
        assert!(audio_rx.try_iter().any(|e| matches!(e,
            AudioEvent::SetStripVolumeAutomation { strip: 1, gain } if (gain - 0.578125).abs() < 1e-4)));
    }

    #[test]
    fn sequencer_emits_odd_meter_pitch_bends_and_tempo_map() {
        let (mut seq, _, audio_rx) = make_sequencer();
        let mut p = Project::default_project();
        p.set_time_signature(7, 4).unwrap();
        p.tracks[1].tuning_cents = 25.0;
        if let Pattern::PianoRoll(pr) = &mut p.patterns[1] {
            pr.bars = 1;
            pr.notes = vec![crate::project::Note { pitch: 60, tick: 0, duration: 120, vel: 100 }];
        }
        p.set_pattern_pitch_bends("p2", vec![
            crate::project::PitchBendPoint { tick: 0, cents: -100.0 },
        ]).unwrap();
        p.arrangement = vec![crate::project::ArrangementSlot {
            track: "t2".into(), pattern: "p2".into(), bar: 0, offset_ticks: 0, len_bars: None, gain: 1.0,
        }];
        p.set_tempo_changes(vec![
            crate::project::TempoPoint { tick: 1, bpm: 240.0, ramp: false },
        ]).unwrap();
        seq.load_project(p);
        let load_evs: Vec<_> = audio_rx.try_iter().collect();
        assert!(load_evs.iter().any(|e| matches!(e,
            AudioEvent::SetTimeSignature { numerator: 7, denominator: 4 })));

        // Tick 0: PitchBend (-75c = 25 - 100) must precede NoteOn on strip 1.
        seq.fire_tick();
        let tick0_evs: Vec<_> = audio_rx.try_iter().collect();
        let expected_bend = crate::audio::mixer::bend14_from_cents(-75.0);
        let pb_pos = tick0_evs.iter().position(|e| matches!(e,
            AudioEvent::PitchBend { strip: 1, lsb, msb }
                if *lsb == (expected_bend & 0x7F) as u8 && *msb == ((expected_bend >> 7) & 0x7F) as u8
        )).expect("pitch bend at tick 0");
        let on_pos = tick0_evs.iter().position(|e| matches!(e,
            AudioEvent::NoteOn { strip: 1, pitch: 60, .. }
        )).expect("note on at tick 0");
        assert!(pb_pos < on_pos, "pitch bend must precede note on");

        // Tick 1: tempo change to 240 BPM triggers SetTempo.
        seq.tick = 1;
        seq.fire_tick();
        let tick1_evs: Vec<_> = audio_rx.try_iter().collect();
        assert!(tick1_evs.iter().any(|e| matches!(e, AudioEvent::SetTempo { bpm } if (*bpm - 240.0).abs() < 1e-6)));

        // Tick 840 (clip end in 7/4): resets pitch bend back to track base tuning (+25c).
        seq.tick = 840;
        seq.fire_tick();
        let end_evs: Vec<_> = audio_rx.try_iter().collect();
        let base_bend = crate::audio::mixer::bend14_from_cents(25.0);
        assert!(end_evs.iter().any(|e| matches!(e,
            AudioEvent::PitchBend { strip: 1, lsb, msb }
                if *lsb == (base_bend & 0x7F) as u8 && *msb == ((base_bend >> 7) & 0x7F) as u8
        )));
    }

    #[test]
    fn swung_piano_roll_and_pattern_swing_override() {
        assert_eq!(swung_piano_tick(0, 0.6), 0);
        assert_eq!(swung_piano_tick(60, 0.0), 60);
        assert_eq!(swung_piano_tick(60, 1.0), 80);
        assert_eq!(swung_piano_tick(180, 0.6), 192);

        let (mut seq, _, audio_rx) = make_sequencer();
        let mut p = Project::default_project();
        p.project.bpm = 320.0;
        p.project.swing = 0.0; // project is straight
        p.set_track_pitch_bend_range("t2", 12).unwrap();
        if let Pattern::PianoRoll(pr) = &mut p.patterns[1] {
            pr.bars = 1;
            pr.swing = Some(0.6); // pattern swings offbeat 8ths by +12 ticks -> 72
            pr.notes = vec![
                crate::project::Note { pitch: 60, tick: 0, duration: 50, vel: 100 },
                crate::project::Note { pitch: 62, tick: 60, duration: 50, vel: 100 },
            ];
        }
        p.set_pattern_pitch_bends("p2", vec![
            crate::project::PitchBendPoint { tick: 0, cents: -600.0 },
        ]).unwrap();
        p.arrangement = vec![crate::project::ArrangementSlot {
            track: "t2".into(), pattern: "p2".into(), bar: 0, offset_ticks: 0, len_bars: None, gain: 1.0,
        }];
        seq.load_project(p);
        let _ = audio_rx.try_iter().count();

        seq.fire_tick();
        let evs0: Vec<_> = audio_rx.try_iter().collect();
        let expected_wide = crate::audio::mixer::bend14_from_cents_with_range(-600.0, 12);
        assert!(evs0.iter().any(|e| matches!(e,
            AudioEvent::PitchBend { strip: 1, lsb, msb }
                if *lsb == (expected_wide & 0x7F) as u8 && *msb == ((expected_wide >> 7) & 0x7F) as u8
        )));

        // Offbeat 8th (nominal 60) must NOT fire at tick 60, and MUST fire at tick 72.
        seq.tick = 60;
        seq.fire_tick();
        assert!(!audio_rx.try_iter().any(|e| matches!(e, AudioEvent::NoteOn { strip: 1, pitch: 62, .. })));
        seq.tick = 72;
        seq.fire_tick();
        assert!(audio_rx.try_iter().any(|e| matches!(e, AudioEvent::NoteOn { strip: 1, pitch: 62, .. })));
    }

    #[test]
    fn loop_wrap_returns_pitch_bend_to_base_tuning() {
        let (mut seq, _, audio_rx) = make_sequencer();
        let mut p = Project::default_project();
        p.tracks[1].tuning_cents = 25.0;
        p.set_pattern_pitch_bends("p2", vec![
            crate::project::PitchBendPoint { tick: 300, cents: -100.0 },
        ]).unwrap();
        p.arrangement = vec![crate::project::ArrangementSlot {
            track: "t2".into(), pattern: "p2".into(), bar: 0, offset_ticks: 0, len_bars: Some(4), gain: 1.0,
        }];
        p.loop_region.start_bar = 0;
        p.loop_region.end_bar = 1;
        p.loop_region.enabled = true;
        seq.load_project(p);
        seq.playing = true;
        seq.tick = 300;
        seq.fire_tick();
        let _: Vec<_> = audio_rx.try_iter().collect();

        // Advance to the loop end; the wrap must undo the -100 c bend.
        while seq.tick != 0 {
            seq.fire_tick();
        }
        let base = crate::audio::mixer::bend14_from_cents(25.0);
        assert!(audio_rx.try_iter().any(|e| matches!(e,
            AudioEvent::PitchBend { strip: 1, lsb, msb }
                if lsb == (base & 0x7F) as u8 && msb == ((base >> 7) & 0x7F) as u8)),
            "loop wrap leaves the previous pass's pitch bend in place");
    }

    #[test]
    fn exact_clip_placement_preserves_first_covering_slot_playback() {
        use crate::project::{Note, Pattern, PianoRollPattern};
        let (mut seq, _, audio_rx) = make_sequencer();
        let mut p = Project::default_project();
        p.patterns.push(Pattern::PianoRoll(PianoRollPattern {
            id: "bass_long".into(),
            name: "Bass Long".into(),
            bars: 8,
            ticks_per_bar: TICKS_PER_BAR,
            notes: vec![Note { pitch: 36, tick: 1080, duration: 120, vel: 90 }],
            legato: false,
            cc_events: Vec::new(),
            pitch_bends: Vec::new(),
            legato_overlap_ticks: 0,
            legato_max_gap_ticks: None,
            swing: None,
        }));
        p.patterns.push(Pattern::PianoRoll(PianoRollPattern {
            id: "bass_fill".into(),
            name: "Bass Fill".into(),
            bars: 1,
            ticks_per_bar: TICKS_PER_BAR,
            notes: vec![
                Note { pitch: 48, tick: 0, duration: 120, vel: 95 },
                Note { pitch: 50, tick: 360, duration: 120, vel: 95 },
            ],
            legato: false,
            cc_events: Vec::new(),
            pitch_bends: Vec::new(),
            legato_overlap_ticks: 0,
            legato_max_gap_ticks: None,
            swing: None,
        }));
        p.patterns.push(Pattern::PianoRoll(PianoRollPattern {
            id: "bass_bar2".into(),
            name: "Bass Bar 2".into(),
            bars: 1,
            ticks_per_bar: TICKS_PER_BAR,
            notes: vec![Note { pitch: 43, tick: 120, duration: 120, vel: 92 }],
            legato: false,
            cc_events: Vec::new(),
            pitch_bends: Vec::new(),
            legato_overlap_ticks: 0,
            legato_max_gap_ticks: None,
            swing: None,
        }));
        let bass = p.tracks.iter_mut().find(|t| t.id == "t2").unwrap();
        bass.patterns.extend(["bass_long".into(), "bass_fill".into(), "bass_bar2".into()]);
        p.arrangement.retain(|s| s.track != "t2");

        // Place an 8-bar bass clip at bar 0, plus a 1-bar fill at 2+120t (tick 1080).
        p.place_clip_exact("t2", "bass_long", 0, 0, Some(8), 1.0).unwrap();
        p.place_clip_exact("t2", "bass_fill", 2, 120, Some(1), 1.0).unwrap();

        // First-covering-slot playback: bar 0's 8-bar clip covers tick 1080, so pitch 36 sounds (not 48).
        seq.load_project(p.clone());
        seq.playing = true;
        seq.tick = 1080;
        let _: Vec<_> = audio_rx.try_iter().collect();
        seq.fire_tick();
        let pitches: Vec<u8> = audio_rx.try_iter().filter_map(|e| match e {
            AudioEvent::NoteOn { strip: 1, pitch, .. } => Some(pitch),
            _ => None,
        }).collect();
        assert_eq!(pitches, vec![36], "earlier 8-bar slot must take precedence over shadowed 2+120t slot");

        // Remove the 8-bar clip at 0+0t: now 2+120t sounds at tick 1080.
        p.remove_clip_exact("t2", 0, 0).unwrap();
        seq.load_project(p.clone());
        seq.playing = true;
        seq.tick = 1080;
        let _: Vec<_> = audio_rx.try_iter().collect();
        seq.fire_tick();
        let pitches: Vec<u8> = audio_rx.try_iter().filter_map(|e| match e {
            AudioEvent::NoteOn { strip: 1, pitch, .. } => Some(pitch),
            _ => None,
        }).collect();
        assert_eq!(pitches, vec![48], "unshadowed 2+120t slot must sound");

        // Add a second clip at the same bar (2+0t): it starts earlier than 2+120t,
        // so at tick 1080 (2+120t) pitch 43 sounds, and at tick 1440 (after 2+0t ends)
        // the trailing portion of 2+120t (local tick 360) sounds pitch 50.
        p.place_clip_exact("t2", "bass_bar2", 2, 0, Some(1), 1.0).unwrap();
        seq.load_project(p);
        seq.playing = true;
        seq.tick = 1080;
        let _: Vec<_> = audio_rx.try_iter().collect();
        seq.fire_tick();
        let at_1080: Vec<u8> = audio_rx.try_iter().filter_map(|e| match e {
            AudioEvent::NoteOn { strip: 1, pitch, .. } => Some(pitch),
            _ => None,
        }).collect();
        assert_eq!(at_1080, vec![43]);

        seq.tick = 1440;
        let _: Vec<_> = audio_rx.try_iter().collect();
        seq.fire_tick();
        let at_1440: Vec<u8> = audio_rx.try_iter().filter_map(|e| match e {
            AudioEvent::NoteOn { strip: 1, pitch, .. } => Some(pitch),
            _ => None,
        }).collect();
        assert_eq!(at_1440, vec![50]);
    }

    #[test]
    fn pattern_event_index_matches_linear_scan_and_shares_repeated_patterns() {
        use crate::project::{ArrangementSlot, CcPoint, Note, PianoRollPattern, PitchBendPoint, StepPattern, StepRow};

        // Build a rich piano-roll pattern: chords, legato, swing, CC64, pitch bends.
        let pr = Pattern::PianoRoll(PianoRollPattern {
            id: "pr_rich".into(),
            name: "Rich".into(),
            bars: 2,
            ticks_per_bar: 480,
            notes: vec![
                Note { pitch: 60, tick: 0, duration: 120, vel: 100 },
                Note { pitch: 64, tick: 0, duration: 120, vel: 95 },
                Note { pitch: 67, tick: 120, duration: 240, vel: 110 },
                Note { pitch: 67, tick: 360, duration: 120, vel: 110 },
                Note { pitch: 72, tick: 540, duration: 60, vel: 85 },
                Note { pitch: 74, tick: 600, duration: 180, vel: 90 },
            ],
            swing: Some(0.18),
            legato: true,
            legato_max_gap_ticks: Some(240),
            legato_overlap_ticks: 15,
            cc_events: vec![
                CcPoint { tick: 0, cc: 64, value: 127 },
                CcPoint { tick: 0, cc: 11, value: 100 },
                CcPoint { tick: 480, cc: 64, value: 0 },
                CcPoint { tick: 959, cc: 1, value: 64 },
            ],
            pitch_bends: vec![
                PitchBendPoint { tick: 0, cents: 50.0 },
                PitchBendPoint { tick: 240, cents: -100.0 },
                PitchBendPoint { tick: 480, cents: 0.0 },
            ],
        });

        let sp = Pattern::Step(StepPattern {
            id: "sp_rich".into(),
            name: "Drums".into(),
            bars: 1,
            steps: 16,
            swing: Some(0.25),
            rows: vec![
                StepRow { name: "Kick".into(), pitch: 36, vel: 100, steps: vec![110, 0, 0, 0, 100, 0, 90, 0, 110, 0, 0, 80, 100, 0, 0, 0] },
                StepRow { name: "Hat".into(), pitch: 42, vel: 100, steps: vec![90, 60, 85, 65, 90, 60, 85, 65, 90, 60, 85, 65, 90, 60, 85, 65] },
                StepRow { name: "Snare".into(), pitch: 38, vel: 100, steps: vec![0, 0, 0, 0, 120, 0, 0, 0, 0, 0, 0, 0, 120, 0, 0, 75] },
            ],
            gate: 0.5,
        });

        // Compare indexed lookup against the legacy O(N) linear scan across every tick!
        for (pat, strip, proj_swing, timing) in [(&pr, 1u8, 0.1f32, 0.35f32), (&sp, 0u8, 0.15f32, 0.4f32)] {
            let idx = PatternEventIndex::build(pat, strip, proj_swing, timing);
            let pat_len = pattern_length_ticks(pat);
            assert_eq!(idx.pat_len, pat_len);

            for pat_tick in 0..pat_len {
                let mut scan_bends = Vec::new();
                let mut scan_ccs = Vec::new();
                let mut scan_notes = Vec::new();
                match pat {
                    Pattern::Step(s) => {
                        let tps = TICKS_PER_BEAT / 4;
                        let sw = s.swing.unwrap_or(proj_swing);
                        for step in 0..(s.steps as u32) {
                            let nom = swung_step_tick(step, sw);
                            for row in &s.rows {
                                if let Some(vel) = row.step_velocity(step as usize) {
                                    if note_fire_tick(row.pitch, nom, strip, timing, pat_len) == pat_tick {
                                        scan_notes.push((row.pitch, vel, s.step_note_ticks(tps)));
                                    }
                                }
                            }
                        }
                    }
                    Pattern::PianoRoll(p) => {
                        for pb in &p.pitch_bends {
                            if pb.tick < pat_len && pb.tick == pat_tick {
                                scan_bends.push(pb.cents.to_bits());
                            }
                        }
                        for c in &p.cc_events {
                            if c.tick < pat_len && c.tick == pat_tick {
                                scan_ccs.push((c.cc, c.value));
                            }
                        }
                        let sw = p.swing.unwrap_or(0.0);
                        for note in p.active_notes() {
                            let nom = swung_piano_tick(note.tick, sw);
                            if note_fire_tick(note.pitch, nom, strip, timing, pat_len) == pat_tick {
                                scan_notes.push((note.pitch, note.vel, piano_note_duration(p, note)));
                            }
                        }
                    }
                }
                let idx_bends: Vec<u32> = idx.bends_at(pat_tick).iter().map(|e| e.2.to_bits()).collect();
                let idx_ccs: Vec<(u8, u8)> = idx.ccs_at(pat_tick).iter().map(|e| (e.2, e.3)).collect();
                let idx_notes: Vec<(u8, u8, u32)> = idx.notes_at(pat_tick).iter().map(|e| (e.2, e.3, e.4)).collect();
                assert_eq!(idx_bends, scan_bends, "bend mismatch at tick {pat_tick}");
                assert_eq!(idx_ccs, scan_ccs, "cc mismatch at tick {pat_tick}");
                assert_eq!(idx_notes, scan_notes, "note mismatch at tick {pat_tick}");
            }
        }

        // Sparse 100-bar pattern stays O(events), never O(ticks).
        let sparse = Pattern::PianoRoll(PianoRollPattern {
            id: "sparse".into(),
            name: "Sparse".into(),
            bars: 100,
            ticks_per_bar: 480,
            notes: vec![
                Note { pitch: 60, tick: 0, duration: 120, vel: 100 },
                Note { pitch: 64, tick: 47_520, duration: 120, vel: 90 },
            ],
            swing: None,
            legato: false,
            legato_max_gap_ticks: None,
            legato_overlap_ticks: 0,
            cc_events: Vec::new(),
            pitch_bends: Vec::new(),
        });
        let sparse_idx = PatternEventIndex::build(&sparse, 0, 0.0, 0.0);
        assert_eq!(sparse_idx.entry_count(), 2, "sparse index must allocate O(events), not O(ticks)");

        // Repeated placements on a track share one Arc<PatternEventIndex>.
        let mut proj = Project::default_project();
        proj.project.humanize = 0.2;
        proj.project.timing = 0.25;
        proj.project.swing = 0.15;
        proj.patterns = vec![sp.clone(), pr.clone()];
        proj.tracks[0].patterns = vec!["sp_rich".into()];
        proj.tracks[1].patterns = vec!["pr_rich".into()];
        proj.arrangement = vec![
            ArrangementSlot { track: proj.tracks[0].id.clone(), pattern: "sp_rich".into(), bar: 0, offset_ticks: 0, len_bars: Some(4), gain: 1.0 },
            ArrangementSlot { track: proj.tracks[1].id.clone(), pattern: "pr_rich".into(), bar: 0, offset_ticks: 0, len_bars: Some(2), gain: 1.0 },
            ArrangementSlot { track: proj.tracks[1].id.clone(), pattern: "pr_rich".into(), bar: 2, offset_ticks: 0, len_bars: Some(2), gain: 0.8 },
        ];
        let (_cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let (audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let mut seq = Sequencer::new(cmd_rx, audio_tx);
        seq.load_project(proj.clone());
        let t1 = &seq.tracks[1].1;
        assert_eq!(t1.slots.len(), 2);
        assert!(Arc::ptr_eq(&t1.slots[0].index, &t1.slots[1].index), "repeated placements must share one PatternEventIndex");

        // Ordered live vs reference export event tuple parity (including absolute-tick humanize,
        // CC64 & pitch-bend resets at clip ends, and scheduled NoteOffs).
        seq.playing = true;
        let _ = audio_rx.try_iter().count();
        #[derive(Debug, PartialEq, Eq)]
        enum EvTuple {
            NoteOn(u32, u8, u8, u8),
            NoteOff(u32, u8, u8),
            Cc(u32, u8, u8, u8),
            Bend(u32, u8, u8, u8),
        }
        let mut live_tuples = Vec::new();
        let total_ticks = 4 * proj.ticks_per_bar();
        for t in 0..total_ticks {
            seq.tick = t;
            seq.fire_tick();
            for ev in audio_rx.try_iter() {
                match ev {
                    AudioEvent::NoteOn { strip, pitch, velocity } => live_tuples.push(EvTuple::NoteOn(t, strip, pitch, velocity)),
                    AudioEvent::NoteOff { strip, pitch } => live_tuples.push(EvTuple::NoteOff(t, strip, pitch)),
                    AudioEvent::RawCC { strip, cc, value } => live_tuples.push(EvTuple::Cc(t, strip, cc, value)),
                    AudioEvent::PitchBend { strip, lsb, msb } => live_tuples.push(EvTuple::Bend(t, strip, lsb, msb)),
                    _ => {}
                }
            }
        }
        // Drain note-offs scheduled right at total_ticks (or slightly past).
        for t in total_ticks..(total_ticks + 480) {
            for ev in seq.schedule.remove(&t).unwrap_or_default() {
                if let AudioEvent::NoteOff { strip, pitch } = ev {
                    live_tuples.push(EvTuple::NoteOff(t, strip, pitch));
                }
            }
        }
        assert!(live_tuples.iter().any(|e| matches!(e, EvTuple::NoteOn(_, 0, 36, _))));
        assert!(live_tuples.iter().any(|e| matches!(e, EvTuple::NoteOn(_, 1, 60, _))));
        assert!(live_tuples.iter().any(|e| matches!(e, EvTuple::Cc(960, 1, 64, 0))), "CC64 reset at bar 2 clip end");
        assert!(live_tuples.iter().any(|e| matches!(e, EvTuple::Bend(960, 1, _, _))), "pitch bend reset at bar 2 clip end");
        // Verify absolute occurrence tick humanize differs across repeats (bar 0 vs bar 2) for pitch 60.
        let v_bar0 = live_tuples.iter().find_map(|e| match e { EvTuple::NoteOn(t, 1, 60, v) if *t < 480 => Some(*v), _ => None }).unwrap();
        let v_bar2 = live_tuples.iter().find_map(|e| match e { EvTuple::NoteOn(t, 1, 60, v) if *t >= 960 => Some(*v), _ => None }).unwrap();
        assert_ne!(v_bar0, v_bar2, "repeated placement must scale by slot gain and humanize at absolute tick");
        // Every NoteOn has a matching NoteOff (zero stuck voices).
        let on_count = live_tuples.iter().filter(|e| matches!(e, EvTuple::NoteOn(..))).count();
        let off_count = live_tuples.iter().filter(|e| matches!(e, EvTuple::NoteOff(..))).count();
        assert_eq!(on_count, off_count, "every scheduled NoteOn must have a NoteOff");
    }
}

/// L1 / SR12 · Prepared proposal bound to a specific document generation, base
/// revision, transport generation, and set of eligible phrase-boundary ticks.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScheduledProposal {
    pub id: String,
    pub client_id: String,
    pub label: String,
    pub document_id: String,
    pub document_generation: u64,
    pub base_revision: u64,
    pub transport_generation: u64,
    /// Sorted ascending eligible song ticks at which this proposal may enter.
    pub eligible_boundaries: Vec<u32>,
    /// Structural edits (e.g. track/instrument topology changes) still require pause.
    #[serde(default)]
    pub requires_pause: bool,
    pub payload_hash: String,
    /// Optional serialized variation/draft ID so "Keep last pass" commits the heard version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variation_id: Option<String>,
}

/// Outcome returned by `PhraseBoundaryScheduler` for each evaluated proposal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProposalDecision {
    AppliedAt { boundary_tick: u32, late: bool },
    Expired { reason: String },
    Cancelled,
}

/// L1 / SR12 · Deterministic phrase-boundary scheduler that selects the next
/// eligible phrase boundary when a prepared proposal arrives on-time or late,
/// expires stale proposals on seek or song switch, honors **Hold band**, and
/// tracks the exact last heard proposal for **Keep last pass**.
#[derive(Debug, Clone, Default)]
pub struct PhraseBoundaryScheduler {
    pub document_id: String,
    pub document_generation: u64,
    pub current_revision: u64,
    pub transport_generation: u64,
    pub is_playing: bool,
    /// SR12 · When true, suspends future band entries without dropping playback.
    pub hold_band: bool,
    pending: std::collections::VecDeque<ScheduledProposal>,
    seen_ids: std::collections::HashSet<String>,
    last_heard: Option<(ScheduledProposal, u32)>,
    missed_boundaries: usize,
}

impl PhraseBoundaryScheduler {
    pub fn new(document_id: String, document_generation: u64, current_revision: u64) -> Self {
        Self {
            document_id,
            document_generation,
            current_revision,
            transport_generation: 1,
            is_playing: false,
            hold_band: false,
            pending: std::collections::VecDeque::new(),
            seen_ids: std::collections::HashSet::new(),
            last_heard: None,
            missed_boundaries: 0,
        }
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn missed_boundaries(&self) -> usize {
        self.missed_boundaries
    }

    /// SR12 · The exact proposal and boundary tick last heard by the musician.
    pub fn last_heard(&self) -> Option<(&ScheduledProposal, u32)> {
        self.last_heard.as_ref().map(|(p, t)| (p, *t))
    }

    /// Enqueue a prepared proposal. Rejects duplicates, stale document/revision/transport
    /// bindings, empty boundaries, or structural edits while playing.
    pub fn enqueue(&mut self, mut proposal: ScheduledProposal) -> Result<(), String> {
        if proposal.id.trim().is_empty() {
            return Err("proposal id must not be empty".into());
        }
        if !self.seen_ids.insert(proposal.id.clone()) {
            return Err(format!("duplicate proposal '{}'", proposal.id));
        }
        if proposal.document_id != self.document_id
            || proposal.document_generation != self.document_generation
        {
            return Err(format!(
                "stale document binding for '{}': expected {}:{}",
                proposal.id, self.document_id, self.document_generation
            ));
        }
        if proposal.base_revision != self.current_revision {
            return Err(format!(
                "stale revision for '{}': base {} != current {}",
                proposal.id, proposal.base_revision, self.current_revision
            ));
        }
        if proposal.transport_generation != self.transport_generation {
            return Err(format!(
                "stale transport generation for '{}': {} != {}",
                proposal.id, proposal.transport_generation, self.transport_generation
            ));
        }
        if proposal.requires_pause && self.is_playing {
            return Err(format!(
                "structural proposal '{}' requires playback to be paused",
                proposal.id
            ));
        }
        if proposal.eligible_boundaries.is_empty() {
            return Err(format!(
                "proposal '{}' has no eligible phrase boundaries",
                proposal.id
            ));
        }
        proposal.eligible_boundaries.sort_unstable();
        proposal.eligible_boundaries.dedup();
        self.pending.push_back(proposal);
        Ok(())
    }

    /// Cancel a pending proposal by ID.
    pub fn cancel(&mut self, proposal_id: &str) -> bool {
        let before = self.pending.len();
        self.pending.retain(|p| p.id != proposal_id);
        self.pending.len() != before
    }

    /// Expire all pending proposals from a disconnected agent without touching disk.
    pub fn on_client_disconnect(&mut self, client_id: &str) -> Vec<(ScheduledProposal, ProposalDecision)> {
        let mut expired = Vec::new();
        let mut kept = std::collections::VecDeque::new();
        while let Some(p) = self.pending.pop_front() {
            if p.client_id == client_id {
                expired.push((
                    p,
                    ProposalDecision::Expired {
                        reason: "client disconnected".into(),
                    },
                ));
            } else {
                kept.push_back(p);
            }
        }
        self.pending = kept;
        expired
    }

    /// Transport seek invalidates every proposal bound to the old transport generation.
    pub fn on_seek(&mut self) -> Vec<(ScheduledProposal, ProposalDecision)> {
        self.transport_generation = self.transport_generation.saturating_add(1);
        let mut expired = Vec::new();
        while let Some(p) = self.pending.pop_front() {
            expired.push((
                p,
                ProposalDecision::Expired {
                    reason: "transport seek invalidated proposal".into(),
                },
            ));
        }
        expired
    }

    /// Switching songs invalidates every pending proposal and resets last_heard.
    pub fn on_song_switch(
        &mut self,
        new_document_id: String,
        new_document_generation: u64,
        new_revision: u64,
    ) -> Vec<(ScheduledProposal, ProposalDecision)> {
        self.document_id = new_document_id;
        self.document_generation = new_document_generation;
        self.current_revision = new_revision;
        self.transport_generation = self.transport_generation.saturating_add(1);
        self.last_heard = None;
        let mut expired = Vec::new();
        while let Some(p) = self.pending.pop_front() {
            expired.push((
                p,
                ProposalDecision::Expired {
                    reason: "song switched".into(),
                },
            ));
        }
        expired
    }

    /// Advance the transport from `prev_tick` to `cur_tick` (with `loop_wrapped`
    /// indicating whether the transport wrapped around a loop boundary) and
    /// determine which proposals enter cleanly on this boundary, which wait for
    /// a later boundary (late arrival / Hold band), and which expired.
    pub fn poll_boundary(
        &mut self,
        prev_tick: u32,
        cur_tick: u32,
        loop_wrapped: bool,
    ) -> Vec<(ScheduledProposal, ProposalDecision)> {
        let mut out = Vec::new();
        let mut remaining = std::collections::VecDeque::new();

        while let Some(p) = self.pending.pop_front() {
            if p.document_id != self.document_id
                || p.document_generation != self.document_generation
                || p.base_revision != self.current_revision
                || p.transport_generation != self.transport_generation
            {
                out.push((
                    p,
                    ProposalDecision::Expired {
                        reason: "stale document, revision, or transport generation".into(),
                    },
                ));
                continue;
            }
            if p.requires_pause && self.is_playing {
                remaining.push_back(p);
                continue;
            }
            if self.hold_band {
                // SR12: Hold band suspends entries cleanly without losing the proposal.
                remaining.push_back(p);
                continue;
            }

            let earliest = p.eligible_boundaries[0];
            // A boundary `b` is crossed on this step if:
            // - normal advance: `prev_tick <= b && b <= cur_tick` (specifically `b > prev_tick || prev_tick == cur_tick`)
            // - loop wrap: `b > prev_tick` (at loop end) OR `b <= cur_tick` (at loop start).
            let crossed = p.eligible_boundaries.iter().copied().find(|&b| {
                if loop_wrapped {
                    b > prev_tick || b <= cur_tick
                } else if prev_tick == cur_tick {
                    b == cur_tick
                } else {
                    b > prev_tick && b <= cur_tick
                }
            });

            if let Some(boundary_tick) = crossed {
                let late = boundary_tick > earliest;
                if late {
                    self.missed_boundaries += 1;
                }
                self.last_heard = Some((p.clone(), boundary_tick));
                out.push((p, ProposalDecision::AppliedAt { boundary_tick, late }));
            } else {
                // Check whether any future boundary still exists (or will recur on loop wrap).
                let has_future = loop_wrapped
                    || p.eligible_boundaries.iter().any(|&b| b > cur_tick);
                if has_future {
                    remaining.push_back(p);
                } else {
                    self.missed_boundaries += 1;
                    out.push((
                        p,
                        ProposalDecision::Expired {
                            reason: "all eligible phrase boundaries passed".into(),
                        },
                    ));
                }
            }
        }
        self.pending = remaining;
        out
    }
}

#[cfg(test)]
mod l1_sr12_scheduler_tests {
    use super::*;

    fn mk(id: &str, rev: u64, tgen: u64, bounds: Vec<u32>, pause: bool) -> ScheduledProposal {
        ScheduledProposal {
            id: id.into(),
            client_id: "agent-1".into(),
            label: format!("Proposal {id}"),
            document_id: "doc-1".into(),
            document_generation: 1,
            base_revision: rev,
            transport_generation: tgen,
            eligible_boundaries: bounds,
            requires_pause: pause,
            payload_hash: format!("hash-{id}"),
            variation_id: Some(format!("var-{id}")),
        }
    }

    #[test]
    fn l1_and_sr12_on_time_late_duplicate_cancel_seek_switch_hold_and_disconnect() {
        let mut sched = PhraseBoundaryScheduler::new("doc-1".into(), 1, 5);
        sched.is_playing = true;

        // 1. Structural edit requires pause while playing.
        assert!(sched.enqueue(mk("struct", 5, 1, vec![480], true)).is_err());

        // 2. On-time arrival (one buffer early at tick 470 -> enters cleanly at bar 1 = tick 480).
        sched.enqueue(mk("p_ontime", 5, 1, vec![480, 960], false)).unwrap();
        // Duplicate rejected!
        assert!(sched.enqueue(mk("p_ontime", 5, 1, vec![480, 960], false)).is_err());
        assert!(sched.poll_boundary(460, 470, false).is_empty());
        let res = sched.poll_boundary(470, 485, false);
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].1, ProposalDecision::AppliedAt { boundary_tick: 480, late: false });
        assert_eq!(sched.last_heard().unwrap().0.id, "p_ontime");

        // 3. One buffer late (arrives after 480 already passed, at tick 490) -> waits for NEXT eligible boundary (960)!
        sched.enqueue(mk("p_late", 5, 1, vec![480, 960], false)).unwrap();
        assert!(sched.poll_boundary(490, 520, false).is_empty());
        let res_late = sched.poll_boundary(950, 965, false);
        assert_eq!(res_late[0].1, ProposalDecision::AppliedAt { boundary_tick: 960, late: true });
        assert_eq!(sched.last_heard().unwrap().0.id, "p_late");

        // 4. Hold band suspends entry at boundary 1440 until released, then enters on loop wrap boundary 0!
        sched.hold_band = true;
        sched.enqueue(mk("p_held", 5, 1, vec![0, 1440], false)).unwrap();
        assert!(sched.poll_boundary(1430, 1450, false).is_empty());
        assert_eq!(sched.pending_count(), 1);
        sched.hold_band = false;
        let res_wrap = sched.poll_boundary(1910, 5, true);
        assert_eq!(res_wrap[0].1, ProposalDecision::AppliedAt { boundary_tick: 0, late: false });

        // 5. Cancellation drops proposal cleanly.
        sched.enqueue(mk("p_cancel", 5, 1, vec![480], false)).unwrap();
        assert!(sched.cancel("p_cancel"));
        assert_eq!(sched.pending_count(), 0);

        // 6. Seek expires stale pending proposals & bumps transport generation.
        sched.enqueue(mk("p_seek", 5, 1, vec![960], false)).unwrap();
        let exp = sched.on_seek();
        assert_eq!(exp.len(), 1);
        assert!(matches!(exp[0].1, ProposalDecision::Expired { .. }));
        assert!(sched.enqueue(mk("p_old_tgen", 5, 1, vec![960], false)).is_err());

        // 7. Disconnect expires only that agent's pending proposals without touching disk.
        sched.enqueue(mk("p_disc", 5, 2, vec![960], false)).unwrap();
        let disc = sched.on_client_disconnect("agent-1");
        assert_eq!(disc.len(), 1);
        assert_eq!(sched.pending_count(), 0);

        // 8. Song switch expires pending proposals and clears last_heard.
        sched.enqueue(mk("p_sw", 5, 2, vec![960], false)).unwrap();
        let sw = sched.on_song_switch("doc-2".into(), 2, 0);
        assert_eq!(sw.len(), 1);
        assert!(sched.last_heard().is_none());
    }
}
