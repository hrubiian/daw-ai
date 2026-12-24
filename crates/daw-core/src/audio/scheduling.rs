//! Device-frame scheduling. All storage is reserved before the callback starts.
use super::mixer::AudioEvent;
use std::{
    cmp::Ordering,
    collections::BinaryHeap,
    sync::atomic::{AtomicU32, AtomicU64, Ordering as Memory},
};

#[derive(Default)]
pub struct AudioClock {
    /// First frame that has not yet been rendered.
    pub frame: AtomicU64,
    pub sample_rate: AtomicU32,
    pub quantum: AtomicU32,
    pub generation: AtomicU64,
    /// Counts clip sets handed to the mixer. Decoding is asynchronous, so the
    /// sequencer starts clips under the playhead again once their audio exists.
    pub clip_sets: AtomicU64,
}
impl AudioClock {
    pub fn horizon(&self) -> u64 {
        // Two device buffers plus 10 ms for relay/thread wake-up jitter.
        let quantum = self.quantum.load(Memory::Relaxed);
        let quantum = if quantum == 0 { 1024 } else { quantum };
        self.frame.load(Memory::Acquire)
            + 2 * quantum as u64
            + self.sample_rate.load(Memory::Relaxed) as u64 / 100
    }
}
#[derive(Debug)]
pub struct ScheduledEvent {
    pub frame: u64,
    pub generation: u64,
    pub event: AudioEvent,
}
impl ScheduledEvent {
    pub fn cancelled(&self, generation: u64) -> bool {
        // Project/control changes still apply and acknowledge on pause/seek.
        // Obsolete performance notes AND performance controls (sustain, CC,
        // pitch bend, LFO modulation, volume automation) must be suppressed
        // after seek/stop so a stale sustain-on or bend never latches.
        self.generation != generation
            && matches!(
                self.event,
                AudioEvent::NoteOn { .. }
                    | AudioEvent::NoteOff { .. }
                    | AudioEvent::TriggerSample { .. }
                    | AudioEvent::TriggerAudioClip { .. }
                    | AudioEvent::RawCC { .. }
                    | AudioEvent::PitchBend { .. }
                    | AudioEvent::Modulate { .. }
                    | AudioEvent::SetStripVolumeAutomation { .. }
                    | AudioEvent::PublishU32 { .. }
                    | AudioEvent::PublishU8 { .. }
            )
    }

    /// True for release, panic, lifecycle, and acknowledgement events that
    /// may use the reserved tail of bounded rings/queues under overload.
    pub fn is_critical(&self) -> bool {
        is_critical_audio_event(&self.event)
    }
}

/// True for release, panic, resource-swap, and revision-acknowledgement events
/// that must bypass non-critical overload throttling to avoid stuck voices or
/// lost lifecycle state.
pub fn is_critical_audio_event(event: &AudioEvent) -> bool {
    match event {
        AudioEvent::NoteOff { .. }
        | AudioEvent::Panic
        | AudioEvent::StopAudioClips
        | AudioEvent::SetStrips { .. }
        | AudioEvent::PreparedAudioClips { .. }
        | AudioEvent::SetAudioClips { .. }
        | AudioEvent::RetireAudioBuffer { .. }
        | AudioEvent::SetTrackMonitor { .. }
        | AudioEvent::AddClapInstance { .. }
        | AudioEvent::RemoveClapInstance { .. }
        | AudioEvent::Applied { .. }
        | AudioEvent::PublishU32 { .. }
        | AudioEvent::PublishU8 { .. } => true,
        // Pedal-up (CC64 < 64), All Sound Off (CC120), All Notes Off (CC123).
        AudioEvent::RawCC { cc: 64, value, .. } => *value < 64,
        AudioEvent::RawCC { cc: 120 | 123, .. } => true,
        AudioEvent::Scheduled(inner) => is_critical_audio_event(&inner.event),
        _ => false,
    }
}

/// True for voice-releasing events that must trigger a deterministic immediate
/// release fallback if even reserved queue capacity is exhausted.
pub fn is_release_audio_event(event: &AudioEvent) -> bool {
    match event {
        AudioEvent::NoteOff { .. } | AudioEvent::Panic | AudioEvent::StopAudioClips => true,
        AudioEvent::RawCC { cc: 64, value, .. } => *value < 64,
        AudioEvent::RawCC { cc: 120 | 123, .. } => true,
        AudioEvent::Scheduled(inner) => is_release_audio_event(&inner.event),
        _ => false,
    }
}
struct Entry {
    serial: u64,
    event: Box<ScheduledEvent>,
}
impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        self.serial == other.serial
    }
}
impl Eq for Entry {}
impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Entry {
    fn cmp(&self, other: &Self) -> Ordering {
        (other.event.frame, other.serial).cmp(&(self.event.frame, self.serial))
    }
}
pub struct EventQueue {
    events: BinaryHeap<Entry>,
    serial: u64,
    capacity: usize,
    critical_reserve: usize,
}
impl EventQueue {
    /// Create a queue holding up to `capacity` non-critical events plus a
    /// dedicated `critical_reserve` tail reserved exclusively for note-offs,
    /// pedal-up, panic, lifecycle swaps, and revision acknowledgements.
    pub fn new(capacity: usize) -> Self {
        let critical_reserve = if capacity >= 16 {
            (capacity / 8).clamp(2, 256)
        } else if capacity > 0 {
            2
        } else {
            0
        };
        Self {
            events: BinaryHeap::with_capacity(capacity.saturating_add(critical_reserve)),
            serial: 0,
            capacity,
            critical_reserve,
        }
    }
    pub fn len(&self) -> usize {
        self.events.len()
    }
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
    pub fn capacity(&self) -> usize {
        self.capacity
    }
    pub fn critical_reserve(&self) -> usize {
        self.critical_reserve
    }
    pub fn push(&mut self, event: Box<ScheduledEvent>) -> Result<(), Box<ScheduledEvent>> {
        let limit = if event.is_critical() {
            self.capacity.saturating_add(self.critical_reserve)
        } else {
            self.capacity
        };
        if self.events.len() >= limit {
            return Err(event);
        }
        self.events.push(Entry {
            serial: self.serial,
            event,
        });
        self.serial = self.serial.wrapping_add(1);
        Ok(())
    }
    pub fn next_frame(&self) -> Option<u64> {
        self.events.peek().map(|e| e.event.frame)
    }
    pub fn pop_due(&mut self, frame: u64) -> Option<Box<ScheduledEvent>> {
        if self.next_frame()? > frame {
            return None;
        }
        self.events.pop().map(|e| e.event)
    }
}
