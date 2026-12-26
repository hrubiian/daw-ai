//! Audio input capture, independent of the output `AudioEngine`.
//!
//! `CaptureStream` owns its own cpal input stream; the RT callback only pushes
//! into a lock-free ring and updates atomics. `run_writer` (a normal thread)
//! drains the ring and streams takes to WAV. `RecordingSession` and
//! `take_placement` are pure logic, testable without hardware.

use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::{Receiver, Sender};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::HeapRb;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use super::track_monitor::{self, MonitorSwitch, MonitorWriter, TrackMonitorInput};

/// Transport states shared between the sequencer, the capture callback, and the UI.
pub const TRANSPORT_STOPPED: u8 = 0;
pub const TRANSPORT_COUNT_IN: u8 = 1;
pub const TRANSPORT_ROLLING: u8 = 2;

/// Which channel(s) of the interleaved input to keep.
/// Serializes as `{"mono": 0}` / `{"stereo": [0, 1]}` (config file format).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputChannels {
    Mono(u16),
    Stereo(u16, u16),
}

impl InputChannels {
    pub fn out_channels(&self) -> u16 {
        match self {
            InputChannels::Mono(_) => 1,
            InputChannels::Stereo(..) => 2,
        }
    }

    /// Clamp channel indices into a device's channel count.
    pub fn clamped(self, dev_channels: u16) -> InputChannels {
        let max = dev_channels.max(1) - 1;
        match self {
            InputChannels::Mono(c) => InputChannels::Mono(c.min(max)),
            InputChannels::Stereo(l, r) => InputChannels::Stereo(l.min(max), r.min(max)),
        }
    }
}

/// Extract the selected channel(s) from an interleaved buffer. The result is
/// interleaved at `sel.out_channels()` (mono = 1, stereo = 2).
pub fn extract_channels(interleaved: &[f32], in_channels: u16, sel: InputChannels) -> Vec<f32> {
    let ch = in_channels.max(1) as usize;
    let frames = interleaved.len() / ch;
    match sel.clamped(in_channels) {
        InputChannels::Mono(c) => {
            let c = c as usize;
            (0..frames).map(|f| interleaved[f * ch + c]).collect()
        }
        InputChannels::Stereo(l, r) => {
            let (l, r) = (l as usize, r as usize);
            let mut out = Vec::with_capacity(frames * 2);
            for f in 0..frames {
                out.push(interleaved[f * ch + l]);
                out.push(interleaved[f * ch + r]);
            }
            out
        }
    }
}

/// UTC timestamp `YYYYMMDD-HHMMSS` for take filenames (no chrono dependency).
/// Uses Howard Hinnant's civil_from_days algorithm, shifted to the 1970 epoch.
pub fn utc_timestamp(unix_secs: u64) -> String {
    let days = unix_secs / 86_400;
    let secs = unix_secs % 86_400;
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}{m:02}{d:02}-{:02}{:02}{:02}", secs / 3600, (secs / 60) % 60, secs % 60)
}

/// Compute where a finished take lands on the timeline using the project's
/// tempo map (constant-tempo projects pass `&[]`), applying `latency_trim_ms`
/// via the clip's head crop `offset_sec`.
pub fn take_placement_with_timing(
    roll_tick: u32,
    base_bpm: f64,
    tempo_changes: &[crate::musical_time::TempoPoint],
    latency_trim_ms: f32,
    recorded_sec: f64,
) -> Option<(f64, f64, f64)> {
    let start_sec = crate::musical_time::tick_to_seconds(base_bpm, tempo_changes, roll_tick);
    let offset_sec = (latency_trim_ms.max(0.0) as f64) / 1000.0;
    let len_sec = recorded_sec - offset_sec;
    if len_sec < crate::project::MIN_CLIP_SEC {
        return None;
    }
    Some((start_sec, offset_sec, len_sec))
}

/// Compute where a finished take lands on the timeline at a constant BPM
/// (wrapper preserved for callers without a tempo map).
pub fn take_placement(
    roll_tick: u32,
    bpm: f64,
    latency_trim_ms: f32,
    recorded_sec: f64,
) -> Option<(f64, f64, f64)> {
    let spt = 60.0 / bpm.max(1.0) / crate::sequencer::TICKS_PER_BEAT as f64;
    let start_sec = roll_tick as f64 * spt;
    let offset_sec = (latency_trim_ms.max(0.0) as f64) / 1000.0;
    let len_sec = recorded_sec - offset_sec;
    if len_sec < crate::project::MIN_CLIP_SEC {
        return None;
    }
    Some((start_sec, offset_sec, len_sec))
}

/// UI-side phase of the audio-record flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecordPhase {
    #[default]
    Idle,
    /// Capture stream open, meter live, no take yet.
    Armed,
    /// Take started, waiting for the transport to roll (count-in).
    AwaitingRoll,
    Recording,
}

/// Tracks one arm→record→finish cycle and computes the clip placement.
#[derive(Debug, Default)]
pub struct RecordingSession {
    pub phase: RecordPhase,
    pub roll_tick: u32,
    /// Completed loop passes this session (status line).
    pub pass: u32,
    /// Index of the previous pass's clip in `project.audio_clips`
    /// (silenced when the next pass lands).
    pub last_clip: Option<usize>,
}

impl RecordingSession {
    pub fn arm(&mut self) {
        self.phase = RecordPhase::Armed;
    }
    pub fn disarm(&mut self) {
        *self = Self::default();
    }
    pub fn begin(&mut self) {
        self.phase = RecordPhase::AwaitingRoll;
        self.pass = 0;
        self.last_clip = None;
    }
    /// The transport started rolling at `tick`.
    pub fn rolled(&mut self, tick: u32) {
        self.roll_tick = tick;
        self.phase = RecordPhase::Recording;
    }
    /// A take finished; back to Armed. `start_tick` is the take's own gate
    /// window start (per loop pass). Constant-tempo wrapper.
    pub fn finish(&mut self, start_tick: u32, bpm: f64, latency_trim_ms: f32, recorded_sec: f64) -> Option<(f64, f64, f64)> {
        let placement = take_placement(start_tick, bpm, latency_trim_ms, recorded_sec);
        self.phase = RecordPhase::Armed;
        placement
    }

    /// Tempo-map-aware finish: maps `start_tick` through `tempo_changes` so
    /// takes recorded after a tempo step or ramp land at their exact seconds.
    pub fn finish_with_timing(
        &mut self,
        start_tick: u32,
        base_bpm: f64,
        tempo_changes: &[crate::musical_time::TempoPoint],
        latency_trim_ms: f32,
        recorded_sec: f64,
    ) -> Option<(f64, f64, f64)> {
        let placement = take_placement_with_timing(start_tick, base_bpm, tempo_changes, latency_trim_ms, recorded_sec);
        self.phase = RecordPhase::Armed;
        placement
    }
}

// ── Capture shared state + take writer ───────────────────────────────────────

/// Lock-free state shared between the capture callback, the writer thread,
/// and the UI. Counters come from the RT callback; session completion is
/// published by the writer after all take results have been sent.
pub struct CaptureShared {
    /// True until the writer has finalized all takes after StopSession.
    pub session_active: AtomicBool,
    /// Total frames the callback has seen since the stream opened.
    pub frames_seen: AtomicU64,
    /// Peak of the selected channels over the last buffer (f32 bits).
    pub peak: AtomicU32,
    /// Latched when any selected sample reaches full scale; UI resets it.
    pub clipped: AtomicBool,
    /// Frames lost while recording because the ring was full (diagnostics only).
    pub dropped_frames: AtomicU64,
    /// True while an analysis tap handle is installed so IDLE_LISTENING feeds the ring.
    pub tap_active: AtomicBool,
    /// Monotonic count of whole frames pushed into the capture ring by the RT callback.
    pub frames_pushed: AtomicU64,
    /// Monotonic count of whole frames drained from the capture ring by the writer thread.
    pub frames_consumed: AtomicU64,
    /// Packed `(gate_marker_tag << 48) | frame` set when the RT callback first sees an odd gate.
    gate_open_marker: AtomicU64,
    /// Packed `(gate_marker_tag << 48) | frame` set when the RT callback first sees an even gate.
    gate_close_marker: AtomicU64,
}

const GATE_FRAME_BITS: u32 = 48;
const GATE_FRAME_MASK: u64 = (1u64 << GATE_FRAME_BITS) - 1;

#[inline]
fn gate_marker_tag(gate: u32) -> u64 {
    ((gate as u64) & 0x7FFF) | 0x8000
}

impl CaptureShared {
    pub fn new() -> Self {
        CaptureShared {
            session_active: AtomicBool::new(false),
            frames_seen: AtomicU64::new(0),
            peak: AtomicU32::new(0f32.to_bits()),
            clipped: AtomicBool::new(false),
            dropped_frames: AtomicU64::new(0),
            tap_active: AtomicBool::new(false),
            frames_pushed: AtomicU64::new(0),
            frames_consumed: AtomicU64::new(0),
            gate_open_marker: AtomicU64::new(0),
            gate_close_marker: AtomicU64::new(0),
        }
    }
}

impl Default for CaptureShared {
    fn default() -> Self {
        Self::new()
    }
}

pub enum WriterCmd {
    Plugin(Box<super::live_plugin::LivePluginProcessor>),
    /// Prepared off the capture callback; independent state for stereo channels.
    Guitar(Option<Box<[super::amp::GuitarRig; 2]>>),
    GuitarSettings(super::amp::AmpSettings),
    /// Begin a recording session: takes are written as `<base>-p<N>.wav`,
    /// one per take-gate open window.
    StartSession { base: PathBuf },
    /// End the session (finalizes any open take).
    StopSession,
    /// Drain the ring, finalize any open take, and exit the thread.
    Shutdown,
}

#[derive(Debug)]
pub struct TakeResult {
    pub path: PathBuf,
    pub duration_sec: f64,
    pub dropped_frames: u64,
    /// Playhead tick where this take's gate window opened (placement).
    pub start_tick: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureFailureStage {
    Create,
    Write,
    Finalize,
}

impl std::fmt::Display for CaptureFailureStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaptureFailureStage::Create => write!(f, "create"),
            CaptureFailureStage::Write => write!(f, "write"),
            CaptureFailureStage::Finalize => write!(f, "finalize"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakeFailure {
    pub path: PathBuf,
    pub stage: CaptureFailureStage,
    pub message: String,
    /// Complete frames written before the failure occurred.
    pub frames_written: u64,
}

impl TakeFailure {
    pub fn status_message(&self) -> String {
        if self.frames_written > 0 || self.stage == CaptureFailureStage::Finalize {
            format!(
                "capture failed ({} {}): {} — partial take kept off timeline",
                self.stage,
                self.path.display(),
                self.message,
            )
        } else {
            format!(
                "capture failed ({} {}): {}",
                self.stage,
                self.path.display(),
                self.message,
            )
        }
    }
}

#[derive(Debug)]
pub enum TakeEvent {
    Saved(TakeResult),
    Failed(TakeFailure),
}

trait SampleSink {
    fn write_sample(&mut self, sample: f32) -> std::result::Result<(), String>;
    fn finalize(self) -> std::result::Result<(), String>;
}

impl SampleSink for hound::WavWriter<std::io::BufWriter<std::fs::File>> {
    fn write_sample(&mut self, sample: f32) -> std::result::Result<(), String> {
        hound::WavWriter::write_sample(self, sample).map_err(|e| e.to_string())
    }
    fn finalize(self) -> std::result::Result<(), String> {
        hound::WavWriter::finalize(self).map_err(|e| e.to_string())
    }
}

/// An open take file: WAV writer, destination path, complete frames written,
/// and leading frames already trimmed to compensate guitar-rig latency.
struct OpenTake<W> {
    writer: W,
    path: PathBuf,
    written: u64,
    trimmed: u64,
    gate: u32,
}

enum CaptureDsp {
    Dry,
    Guitar(Box<[super::amp::GuitarRig; 2]>),
    Plugin(Box<super::live_plugin::LivePluginProcessor>),
}

/// Channel selection for the off-RT dual-channel analysis tap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnalysisTapConfig {
    pub guitar_channel: u16,
    pub voice_channel: Option<u16>,
}

/// Consumer handle for the off-RT dual-channel analysis tap installed via
/// [`CaptureStream::install_analysis_tap`].
pub struct AnalysisTapHandle {
    pub guitar: ringbuf::HeapCons<f32>,
    pub voice: Option<ringbuf::HeapCons<f32>>,
    pub first_frame: Arc<AtomicU64>,
    pub frames_consumed: Arc<AtomicU64>,
    pub dropped_frames: Arc<AtomicU64>,
    pub sample_rate: u32,
    pub config: AnalysisTapConfig,
    tap_slot: Option<Arc<Mutex<AnalysisTapSlot>>>,
    shared: Option<Arc<CaptureShared>>,
    tap_gen: u64,
}

impl AnalysisTapHandle {
    /// Non-blockingly pop aligned frames from the guitar (and optional voice)
    /// analysis rings without requiring callers to depend on `ringbuf`.
    /// Returns the number of frames copied.
    pub fn pop_aligned_frames(&mut self, guitar_out: &mut [f32], voice_out: &mut [f32]) -> usize {
        if let Some(voice) = self.voice.as_mut() {
            let n = guitar_out
                .len()
                .min(voice_out.len())
                .min(self.guitar.occupied_len())
                .min(voice.occupied_len());
            if n == 0 {
                return 0;
            }
            let g = self.guitar.pop_slice(&mut guitar_out[..n]);
            let v = voice.pop_slice(&mut voice_out[..n]);
            debug_assert_eq!(g, n);
            debug_assert_eq!(v, n);
            n
        } else {
            let n = guitar_out.len().min(self.guitar.occupied_len());
            if n == 0 {
                return 0;
            }
            let g = self.guitar.pop_slice(&mut guitar_out[..n]);
            debug_assert_eq!(g, n);
            n
        }
    }
}

impl Drop for AnalysisTapHandle {
    fn drop(&mut self) {
        if let (Some(slot_arc), Some(shared)) = (&self.tap_slot, &self.shared) {
            let mut slot = slot_arc.lock().unwrap_or_else(|e| e.into_inner());
            if slot.active_gen == self.tap_gen {
                slot.active = false;
                slot.pending = None;
                shared.tap_active.store(false, Ordering::Release);
            }
        }
    }
}

#[derive(Default)]
struct AnalysisTapSlot {
    pending: Option<AnalysisTapSink>,
    active_gen: u64,
    active: bool,
}

struct AnalysisTapSink {
    guitar_channel: u16,
    voice_channel: Option<u16>,
    guitar: ringbuf::HeapProd<f32>,
    voice: Option<ringbuf::HeapProd<f32>>,
    first_frame: Arc<AtomicU64>,
    frames_consumed: Arc<AtomicU64>,
    dropped_frames: Arc<AtomicU64>,
    guitar_scratch: Vec<f32>,
    voice_scratch: Vec<f32>,
}

impl AnalysisTapSink {
    const SCRATCH_FRAMES: usize = 4096;

    fn new(config: AnalysisTapConfig, sample_rate: u32) -> (Self, AnalysisTapHandle) {
        let cap = (sample_rate as usize * 8).max(Self::SCRATCH_FRAMES);
        Self::with_capacity(config, sample_rate, cap)
    }

    fn with_capacity(
        config: AnalysisTapConfig,
        sample_rate: u32,
        capacity_frames: usize,
    ) -> (Self, AnalysisTapHandle) {
        let cap = capacity_frames.max(1);
        let (guitar_prod, guitar_cons) = HeapRb::<f32>::new(cap).split();
        let (voice_prod, voice_cons) = match config.voice_channel {
            Some(_) => {
                let (p, c) = HeapRb::<f32>::new(cap).split();
                (Some(p), Some(c))
            }
            None => (None, None),
        };
        let first_frame = Arc::new(AtomicU64::new(u64::MAX));
        let frames_consumed = Arc::new(AtomicU64::new(0));
        let dropped_frames = Arc::new(AtomicU64::new(0));
        let sink = Self {
            guitar_channel: config.guitar_channel,
            voice_channel: config.voice_channel,
            guitar: guitar_prod,
            voice: voice_prod,
            first_frame: Arc::clone(&first_frame),
            frames_consumed: Arc::clone(&frames_consumed),
            dropped_frames: Arc::clone(&dropped_frames),
            guitar_scratch: vec![0.0; Self::SCRATCH_FRAMES],
            voice_scratch: if config.voice_channel.is_some() {
                vec![0.0; Self::SCRATCH_FRAMES]
            } else {
                Vec::new()
            },
        };
        let handle = AnalysisTapHandle {
            guitar: guitar_cons,
            voice: voice_cons,
            first_frame,
            frames_consumed,
            dropped_frames,
            sample_rate,
            config,
            tap_slot: None,
            shared: None,
            tap_gen: 0,
        };
        (sink, handle)
    }

    /// De-interleave `guitar_channel` and optional `voice_channel` into
    /// preallocated SPSC rings, dropping excess frames non-blockingly if the
    /// consumer lags so `run_writer` and the WAV writer never stall.
    fn push_interleaved(&mut self, interleaved: &[f32], ch: usize, base_frames_consumed: u64) {
        let ch = ch.max(1);
        let total_frames = interleaved.len() / ch;
        if total_frames == 0 {
            return;
        }
        let g_ch = (self.guitar_channel as usize).min(ch - 1);
        let v_ch = self.voice_channel.map(|c| (c as usize).min(ch - 1));
        let max_chunk = self.guitar_scratch.len().max(1);
        // Publish the first capture frame observed by this tap before pushing any
        // samples so late-attaching consumers start at the exact capture epoch.
        let _ = self.first_frame.compare_exchange(
            u64::MAX,
            base_frames_consumed,
            Ordering::Release,
            Ordering::Relaxed,
        );

        let mut offset = 0usize;
        while offset < total_frames {
            let chunk_frames = (total_frames - offset).min(max_chunk);
            for i in 0..chunk_frames {
                let frame_base = (offset + i) * ch;
                self.guitar_scratch[i] = interleaved[frame_base + g_ch];
                if let Some(vc) = v_ch {
                    self.voice_scratch[i] = interleaved[frame_base + vc];
                }
            }
            // Clamp both rings to the same count so guitar and voice never drift
            // out of phase when one consumer ring is fuller than the other.
            let fit = match self.voice.as_ref() {
                Some(voice_prod) => chunk_frames
                    .min(self.guitar.vacant_len())
                    .min(voice_prod.vacant_len()),
                None => chunk_frames.min(self.guitar.vacant_len()),
            };
            if fit > 0 {
                let pushed = self.guitar.push_slice(&self.guitar_scratch[..fit]);
                debug_assert_eq!(pushed, fit);
                if let Some(voice_prod) = self.voice.as_mut() {
                    let v_pushed = voice_prod.push_slice(&self.voice_scratch[..fit]);
                    debug_assert_eq!(v_pushed, fit);
                }
            }
            if fit < chunk_frames {
                self.dropped_frames
                    .fetch_add((chunk_frames - fit) as u64, Ordering::Release);
            }
            offset += chunk_frames;
        }

        self.frames_consumed
            .store(base_frames_consumed + total_frames as u64, Ordering::Release);
    }
}

fn poll_analysis_tap(
    slot: Option<&Arc<Mutex<AnalysisTapSlot>>>,
    active: &mut Option<AnalysisTapSink>,
) {
    if let Some(slot) = slot {
        let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(next) = guard.pending.take() {
            *active = Some(next);
        } else if !guard.active {
            *active = None;
        }
    }
}

/// Drain up to `buf.len()` samples (whole frames only) from the ring, append
/// the kept span of the active take to its WAV. Returns false when the ring
/// was empty. On write error, counts only complete frames, drops the failed
/// take without finalizing, and emits `TakeEvent::Failed`.
#[allow(clippy::too_many_arguments)]
fn drain_ring<W: SampleSink>(
    consumer: &mut ringbuf::HeapCons<f32>,
    shared: &CaptureShared,
    frames_consumed: &mut u64,
    take: &mut Option<OpenTake<W>>,
    buf: &mut [f32],
    in_channels: u16,
    selection: InputChannels,
    dsp: &mut CaptureDsp,
    out_tx: &Sender<TakeEvent>,
    tap: &mut Option<AnalysisTapSink>,
) -> bool {
    let ch = in_channels.max(1) as usize;
    let avail = consumer.occupied_len() / ch * ch;
    if avail == 0 {
        return false;
    }
    let n = avail.min(buf.len());
    let got = consumer.pop_slice(&mut buf[..n]);
    let frames = got / ch;
    if let Some(sink) = tap.as_mut() {
        sink.push_interleaved(&buf[..frames * ch], ch, *frames_consumed);
    }
    let mut write_err: Option<String> = None;
    if let Some(open) = take.as_mut() {
        let mut write_start = 0usize;
        let mut write_end = frames;
        if shared.frames_pushed.load(Ordering::Acquire) > 0 {
            let batch_start = *frames_consumed;
            let batch_end = batch_start + frames as u64;
            let open_tag = gate_marker_tag(open.gate);
            let open_marker = shared.gate_open_marker.load(Ordering::Acquire);
            if (open_marker >> GATE_FRAME_BITS) == open_tag {
                let open_frame = open_marker & GATE_FRAME_MASK;
                if batch_start < open_frame {
                    write_start = (open_frame - batch_start).min(frames as u64) as usize;
                }
            } else {
                // RT callback is active (`frames_pushed > 0`) and has not yet
                // observed `open.gate`, so all frames in this batch are pre-gate.
                write_start = frames;
            }
            let close_tag = gate_marker_tag(open.gate.wrapping_add(1));
            let close_marker = shared.gate_close_marker.load(Ordering::Acquire);
            if (close_marker >> GATE_FRAME_BITS) == close_tag {
                let close_frame = close_marker & GATE_FRAME_MASK;
                if batch_end > close_frame {
                    write_end = close_frame.saturating_sub(batch_start).min(frames as u64) as usize;
                }
            }
        }
        if write_start < write_end {
            let kept_frames = write_end - write_start;
            let mut samples = extract_channels(&buf[write_start * ch..write_end * ch], in_channels, selection);
            // A NAM capture at another sample rate delays the rig's output; drop
            // that many leading frames so the take lines up like a dry one.
            let latency = match dsp {
                CaptureDsp::Guitar(rigs) if selection.out_channels() == 1 => u64::from(rigs[0].latency_frames()),
                _ => 0,
            };
            match dsp {
                CaptureDsp::Dry => {},
                CaptureDsp::Guitar(rigs) if selection.out_channels() == 1 => {
                    rigs[0].process_block(&mut samples);
                }
                CaptureDsp::Guitar(rigs) => {
                    for frame in samples.as_chunks_mut::<2>().0.iter_mut() {
                        frame[0] = rigs[0].process(frame[0]);
                        frame[1] = rigs[1].process(frame[1]);
                    }
                }
                CaptureDsp::Plugin(plugin) => plugin.process(&mut samples),
            }
            let drop = latency.saturating_sub(open.trimmed).min(kept_frames as u64) as usize;
            open.trimmed += drop as u64;
            let out_channels = usize::from(selection.out_channels());
            for frame in samples[drop * out_channels..].chunks_exact(out_channels) {
                let mut frame_ok = true;
                for &sample in frame {
                    if let Err(err) = open.writer.write_sample(sample) {
                        write_err = Some(err);
                        frame_ok = false;
                        break;
                    }
                }
                if frame_ok {
                    open.written += 1;
                } else {
                    break;
                }
            }
        }
    }
    if let Some(message) = write_err {
        if let Some(open) = take.take() {
            let _ = out_tx.send(TakeEvent::Failed(TakeFailure {
                path: open.path,
                stage: CaptureFailureStage::Write,
                message,
                frames_written: open.written,
            }));
        }
    }
    *frames_consumed += frames as u64;
    shared
        .frames_consumed
        .store(*frames_consumed, Ordering::Release);
    true
}

/// Finalize an open take (deleting valid zero-frame files) and report the
/// outcome or failure on `out_tx`.
fn finalize_take<W: SampleSink>(
    take: Option<OpenTake<W>>,
    shared: &CaptureShared,
    sample_rate: u32,
    start_tick: u32,
    out_tx: &Sender<TakeEvent>,
) {
    if let Some(open) = take {
        if let Err(message) = open.writer.finalize() {
            let _ = out_tx.send(TakeEvent::Failed(TakeFailure {
                path: open.path,
                stage: CaptureFailureStage::Finalize,
                message,
                frames_written: open.written,
            }));
            return;
        }
        if open.written == 0 {
            let _ = std::fs::remove_file(&open.path);
            return;
        }
        let _ = out_tx.send(TakeEvent::Saved(TakeResult {
            path: open.path,
            duration_sec: open.written as f64 / sample_rate.max(1) as f64,
            dropped_frames: shared.dropped_frames.load(Ordering::Relaxed),
            start_tick,
        }));
    }
}

/// Writer-thread body. Drains the ring continuously (discarding when no take
/// is active so the ring never backs up) and streams active takes to WAV.
/// Runs until `WriterCmd::Shutdown`.
#[allow(clippy::too_many_arguments)]
pub fn run_writer(
    consumer: ringbuf::HeapCons<f32>,
    shared: Arc<CaptureShared>,
    in_channels: u16,
    selection: InputChannels,
    sample_rate: u32,
    take_gate: Arc<AtomicU32>,
    roll_start_tick: Arc<AtomicU32>,
    ctrl_rx: Receiver<WriterCmd>,
    out_tx: Sender<TakeEvent>,
) {
    run_writer_with_factory(
        consumer,
        shared,
        in_channels,
        selection,
        sample_rate,
        take_gate,
        roll_start_tick,
        ctrl_rx,
        out_tx,
        None,
        |path, spec| hound::WavWriter::create(path, spec).map_err(|e| e.to_string()),
    );
}

#[allow(clippy::too_many_arguments)]
fn run_writer_with_tap(
    consumer: ringbuf::HeapCons<f32>,
    shared: Arc<CaptureShared>,
    in_channels: u16,
    selection: InputChannels,
    sample_rate: u32,
    take_gate: Arc<AtomicU32>,
    roll_start_tick: Arc<AtomicU32>,
    ctrl_rx: Receiver<WriterCmd>,
    out_tx: Sender<TakeEvent>,
    analysis_tap: Arc<Mutex<AnalysisTapSlot>>,
) {
    run_writer_with_factory(
        consumer,
        shared,
        in_channels,
        selection,
        sample_rate,
        take_gate,
        roll_start_tick,
        ctrl_rx,
        out_tx,
        Some(analysis_tap),
        |path, spec| hound::WavWriter::create(path, spec).map_err(|e| e.to_string()),
    );
}

#[allow(clippy::too_many_arguments)]
fn run_writer_with_factory<W, F>(
    mut consumer: ringbuf::HeapCons<f32>,
    shared: Arc<CaptureShared>,
    in_channels: u16,
    selection: InputChannels,
    sample_rate: u32,
    take_gate: Arc<AtomicU32>,
    roll_start_tick: Arc<AtomicU32>,
    ctrl_rx: Receiver<WriterCmd>,
    out_tx: Sender<TakeEvent>,
    analysis_tap: Option<Arc<Mutex<AnalysisTapSlot>>>,
    mut create_sink: F,
) where
    W: SampleSink,
    F: FnMut(&std::path::Path, hound::WavSpec) -> std::result::Result<W, String>,
{
    let ch = in_channels.max(1) as usize;
    let mut frames_consumed: u64 = 0;
    let mut take: Option<OpenTake<W>> = None;
    let mut active_tap: Option<AnalysisTapSink> = None;
    let mut buf = vec![0f32; 4096 * ch];
    let mut session: Option<PathBuf> = None;
    let mut dsp = CaptureDsp::Dry;
    let mut pass: u32 = 0;
    let mut take_tick: u32 = 0;
    // Sentinel: the first iteration always reconciles against the live gate,
    // so an open that lands before this thread's first check isn't swallowed.
    let mut last_gate: u32 = u32::MAX;

    let spec = hound::WavSpec {
        channels: selection.out_channels(),
        sample_rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };

    loop {
        poll_analysis_tap(analysis_tap.as_ref(), &mut active_tap);
        while let Ok(cmd) = ctrl_rx.try_recv() {
            match cmd {
                WriterCmd::Guitar(next) => dsp = match next { Some(rigs) => CaptureDsp::Guitar(rigs), None => CaptureDsp::Dry },
                WriterCmd::Plugin(plugin) => dsp = CaptureDsp::Plugin(plugin),
                WriterCmd::GuitarSettings(settings) => {
                    if let CaptureDsp::Guitar(rigs) = &mut dsp { for rig in rigs.iter_mut() { rig.set(settings); } }
                }
                WriterCmd::StartSession { base } => {
                    // Defensive: close a stale take before starting a session.
                    finalize_take(take.take(), &shared, sample_rate, take_tick, &out_tx);
                    session = Some(base);
                    shared.session_active.store(true, Ordering::Release);
                    pass = 0;
                    break; // Reconcile the gate before a queued Stop/Shutdown.
                }
                WriterCmd::StopSession => {
                    poll_analysis_tap(analysis_tap.as_ref(), &mut active_tap);
                    while drain_ring(&mut consumer, &shared, &mut frames_consumed, &mut take, &mut buf, in_channels, selection, &mut dsp, &out_tx, &mut active_tap) {}
                    finalize_take(take.take(), &shared, sample_rate, take_tick, &out_tx);
                    session = None;
                    shared.session_active.store(false, Ordering::Release);
                }
                WriterCmd::Shutdown => {
                    poll_analysis_tap(analysis_tap.as_ref(), &mut active_tap);
                    while drain_ring(&mut consumer, &shared, &mut frames_consumed, &mut take, &mut buf, in_channels, selection, &mut dsp, &out_tx, &mut active_tap) {}
                    finalize_take(take.take(), &shared, sample_rate, take_tick, &out_tx);
                    shared.session_active.store(false, Ordering::Release);
                    return;
                }
            }
        }

        // Gate transitions: a close finalizes the pass's WAV; an open (while
        // a session is active) starts the next pass file.
        let gate = take_gate.load(Ordering::Acquire);
        if gate != last_gate {
            last_gate = gate;
            if gate.is_multiple_of(2) {
                poll_analysis_tap(analysis_tap.as_ref(), &mut active_tap);
                while drain_ring(&mut consumer, &shared, &mut frames_consumed, &mut take, &mut buf, in_channels, selection, &mut dsp, &out_tx, &mut active_tap) {}
                finalize_take(take.take(), &shared, sample_rate, take_tick, &out_tx);
            } else if let Some(base) = &session {
                finalize_take(take.take(), &shared, sample_rate, take_tick, &out_tx);
                pass += 1;
                take_tick = roll_start_tick.load(Ordering::Acquire);
                let path = PathBuf::from(format!("{}-p{pass}.wav", base.display()));
                match create_sink(&path, spec) {
                    Ok(writer) => take = Some(OpenTake { writer, path, written: 0, trimmed: 0, gate }),
                    Err(message) => {
                        let _ = out_tx.send(TakeEvent::Failed(TakeFailure {
                            path,
                            stage: CaptureFailureStage::Create,
                            message,
                            frames_written: 0,
                        }));
                    }
                }
            }
        }

        if !drain_ring(&mut consumer, &shared, &mut frames_consumed, &mut take, &mut buf, in_channels, selection, &mut dsp, &out_tx, &mut active_tap) {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}

// ── Device enumeration + capture stream ──────────────────────────────────────

#[derive(Debug, Clone)]
pub struct InputDeviceInfo {
    pub name: String,
    pub label: String,
    pub channels: u16,
    pub sample_rate: u32,
}

/// True for ALSA PCM aliases that only add noise to a device picker
/// (`surround40:CARD=…`, `dsnoop:…`, rate converters, …). The useful entries
/// are the servers (`pipewire`, `pulse`, `default`) and the per-card
/// `hw:`/`plughw:` devices — e.g. `hw:CARD=U192k` is the UMC404HD's raw
/// 4-channel device.
fn is_alsa_alias_noise(name: &str) -> bool {
    const NOISE: [&str; 10] = [
        "surround", "front:", "rear:", "center_lfe:", "side:", "dsnoop:",
        "sysdefault:", "samplerate:", "speexrate:", "lavrate:",
    ];
    NOISE.iter().any(|p| name.starts_with(p)) || name == "null"
}

/// Enumerate usable input devices (for the settings dropdown).
pub fn list_input_devices() -> Vec<InputDeviceInfo> {
    let host = cpal::default_host();
    let mut out = Vec::new();
    if let Ok(devices) = host.input_devices() {
        for d in devices {
            let Ok(name) = d.name() else { continue };
            if is_alsa_alias_noise(&name) {
                continue;
            }
            let Ok(cfg) = d.default_input_config() else { continue };
            out.push(InputDeviceInfo {
                label: name.clone(),
                name,
                channels: cfg.channels(),
                sample_rate: cfg.sample_rate().0,
            });
        }
    }
    out
}

/// `Send + Sync` remote handle to an open [`CaptureStream`].
///
/// `cpal::Stream` and `LivePlugin` have main-thread affinity, while the writer
/// channel, take receiver, meters, monitor switch, and analysis-tap slot are
/// safe to share with background collector and IPC threads.
#[derive(Clone)]
pub struct CaptureRemote {
    pub shared: Arc<CaptureShared>,
    pub device_name: String,
    pub channels: u16,
    pub sample_rate: u32,
    pub selection: InputChannels,
    ctrl_tx: Sender<WriterCmd>,
    pub take_rx: Receiver<TakeEvent>,
    monitor_switch: Arc<MonitorSwitch>,
    analysis_tap: Arc<Mutex<AnalysisTapSlot>>,
}

impl CaptureRemote {
    pub fn begin_session(&self, base: PathBuf) {
        self.shared.session_active.store(true, Ordering::Release);
        let _ = self.ctrl_tx.send(WriterCmd::StartSession { base });
    }

    pub fn end_session(&self) {
        let _ = self.ctrl_tx.send(WriterCmd::StopSession);
    }

    /// End the session and report whether the writer thread channel was still connected.
    pub fn end_session_checked(&self) -> bool {
        self.ctrl_tx.send(WriterCmd::StopSession).is_ok()
    }

    pub fn set_guitar_settings(&self, settings: super::amp::AmpSettings) {
        let _ = self.ctrl_tx.send(WriterCmd::GuitarSettings(settings));
    }

    pub fn set_monitoring(&self, enabled: bool) {
        self.monitor_switch.set_enabled(enabled);
    }

    pub fn is_monitoring(&self) -> bool {
        self.monitor_switch.is_enabled()
    }

    pub fn meter(&self) -> (f32, bool) {
        (
            f32::from_bits(self.shared.peak.load(Ordering::Relaxed)),
            self.shared.clipped.load(Ordering::Relaxed),
        )
    }

    pub fn reset_clip_latch(&self) {
        self.shared.clipped.store(false, Ordering::Relaxed);
    }

    pub fn install_analysis_tap(&self, cfg: AnalysisTapConfig) -> AnalysisTapHandle {
        let (sink, mut handle) = AnalysisTapSink::new(cfg, self.sample_rate);
        let tap_gen = {
            let mut slot = self.analysis_tap.lock().unwrap_or_else(|e| e.into_inner());
            slot.active_gen += 1;
            slot.pending = Some(sink);
            slot.active = true;
            self.shared.tap_active.store(true, Ordering::Release);
            slot.active_gen
        };
        handle.tap_slot = Some(Arc::clone(&self.analysis_tap));
        handle.shared = Some(Arc::clone(&self.shared));
        handle.tap_gen = tap_gen;
        handle
    }
}

/// An open input stream + its writer thread. Dropping it closes the stream
/// and joins the writer (finalizing any open take).
pub struct CaptureStream {
    _stream: Option<cpal::Stream>,
    pub shared: Arc<CaptureShared>,
    /// Resolved device name (may differ from the requested one on fallback).
    pub device_name: String,
    pub channels: u16,
    pub sample_rate: u32,
    pub selection: InputChannels,
    ctrl_tx: Sender<WriterCmd>,
    pub take_rx: Receiver<TakeEvent>,
    writer_handle: Option<std::thread::JoinHandle<()>>,
    plugin: Option<super::live_plugin::LivePlugin>,
    monitor_switch: Arc<MonitorSwitch>,
    monitor_input: Option<TrackMonitorInput>,
    analysis_tap: Arc<Mutex<AnalysisTapSlot>>,
}

/// RT-safe capture block processor: converts `raw` in frame-aligned chunks
/// inside fixed pre-allocated `scratch` (never resizing), updates monitor &
/// selected-channel meters, and writes strictly whole frames into `producer`
/// so ring wraps or drops can never swap channels.
#[allow(clippy::too_many_arguments)]
pub(crate) fn process_capture_block<T>(
    raw: &[T],
    ch: usize,
    selection: InputChannels,
    scratch: &mut [f32],
    take_gate: &AtomicU32,
    cb_shared: &CaptureShared,
    producer: &mut ringbuf::HeapProd<f32>,
    monitor: &mut MonitorWriter,
) where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    use cpal::Sample;
    let ch = ch.max(1);
    let max_frames_per_chunk = scratch.len() / ch;
    if max_frames_per_chunk == 0 {
        return;
    }
    let chunk_samples = max_frames_per_chunk * ch;
    let total_frames = raw.len() / ch;
    let aligned_raw = &raw[..total_frames * ch];
    let gate = take_gate.load(Ordering::Acquire);
    let recording = gate % 2 == 1;
    let push_to_ring = recording || cb_shared.tap_active.load(Ordering::Relaxed);
    let tag = gate_marker_tag(gate);
    let pushed_so_far = cb_shared.frames_pushed.load(Ordering::Relaxed);
    if recording {
        let cur = cb_shared.gate_open_marker.load(Ordering::Relaxed);
        if (cur >> GATE_FRAME_BITS) != tag {
            cb_shared
                .gate_open_marker
                .store((tag << GATE_FRAME_BITS) | (pushed_so_far & GATE_FRAME_MASK), Ordering::Release);
        }
    } else {
        let cur = cb_shared.gate_close_marker.load(Ordering::Relaxed);
        if (cur >> GATE_FRAME_BITS) != tag {
            cb_shared
                .gate_close_marker
                .store((tag << GATE_FRAME_BITS) | (pushed_so_far & GATE_FRAME_MASK), Ordering::Release);
        }
    }
    let mut peak = 0f32;

    for raw_chunk in aligned_raw.chunks(chunk_samples) {
        let len = raw_chunk.len();
        let data = &mut scratch[..len];
        for (dst, &src) in data.iter_mut().zip(raw_chunk) {
            *dst = f32::from_sample(src);
        }
        monitor.write(data, ch, selection);

        match selection {
            InputChannels::Mono(c) => {
                let c = (c as usize).min(ch - 1);
                for f in data.chunks_exact(ch) {
                    peak = peak.max(f[c].abs());
                }
            }
            InputChannels::Stereo(l, r) => {
                let l = (l as usize).min(ch - 1);
                let r = (r as usize).min(ch - 1);
                for f in data.chunks_exact(ch) {
                    peak = peak.max(f[l].abs()).max(f[r].abs());
                }
            }
        }

        let chunk_frames = len / ch;
        if push_to_ring {
            // Only push whole frames so ring-buffer saturation or wrapping
            // can never misalign interleaved channels in a recorded take.
            let avail_frames = producer.vacant_len() / ch;
            let write_frames = chunk_frames.min(avail_frames);
            if write_frames > 0 {
                let pushed = producer.push_slice(&data[..write_frames * ch]);
                debug_assert_eq!(pushed, write_frames * ch);
                cb_shared
                    .frames_pushed
                    .fetch_add(write_frames as u64, Ordering::Release);
            }
            if recording && write_frames < chunk_frames {
                cb_shared
                    .dropped_frames
                    .fetch_add((chunk_frames - write_frames) as u64, Ordering::Relaxed);
            }
        }
        cb_shared
            .frames_seen
            .fetch_add(chunk_frames as u64, Ordering::Release);
    }

    cb_shared.peak.store(peak.to_bits(), Ordering::Relaxed);
    if peak >= 0.999 {
        cb_shared.clipped.store(true, Ordering::Relaxed);
    }
}

/// Build the input stream for native sample type `T`, converting to f32 in
/// the RT callback (into a fixed pre-allocated scratch buffer — zero
/// steady-state or oversized-block allocations) before the shared ring/peak/latch logic.
fn build_capture_stream<T>(
    device: &cpal::Device,
    stream_config: &cpal::StreamConfig,
    channels: u16,
    selection: InputChannels,
    take_gate: Arc<AtomicU32>,
    cb_shared: Arc<CaptureShared>,
    mut producer: ringbuf::HeapProd<f32>,
    mut monitor: MonitorWriter,
) -> Result<cpal::Stream>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    let ch = channels.max(1) as usize;
    let mut scratch: Vec<f32> = vec![0.0; 65_536];
    let stream = device.build_input_stream(
        stream_config,
        move |raw: &[T], _| {
            process_capture_block(
                raw,
                ch,
                selection,
                &mut scratch,
                &take_gate,
                &cb_shared,
                &mut producer,
                &mut monitor,
            );
        },
        |err| eprintln!("input stream error: {err}"),
        None,
    )?;
    Ok(stream)
}

impl CaptureStream {
    /// Open the named input, or the system default when no name is supplied.
    /// Unavailable explicit devices/channels are reported instead of substituted.
    /// The shared take gate controls which input frames reach the writer.
    pub fn open(
        device_name: Option<&str>,
        selection: InputChannels,
        take_gate: Arc<AtomicU32>,
        roll_start_tick: Arc<AtomicU32>,
    ) -> Result<CaptureStream> {
        Self::open_routed(device_name, None, None, selection, take_gate, roll_start_tick)
    }

    /// Route a capture stream through the sound server to the chosen interface.
    pub fn open_routed(
        device_name: Option<&str>,
        server_source: Option<&str>,
        source_channels: Option<u16>,
        selection: InputChannels,
        take_gate: Arc<AtomicU32>,
        roll_start_tick: Arc<AtomicU32>,
    ) -> Result<CaptureStream> {
        Self::open_routed_with_buffer(
            device_name, server_source, source_channels, selection, take_gate, roll_start_tick, None,
        )
    }

    pub fn open_routed_with_buffer(
        device_name: Option<&str>,
        server_source: Option<&str>,
        source_channels: Option<u16>,
        selection: InputChannels,
        take_gate: Arc<AtomicU32>,
        roll_start_tick: Arc<AtomicU32>,
        buffer_frames: Option<u32>,
    ) -> Result<CaptureStream> {
        super::monitor::with_target(server_source, || Self::open_device(
            if server_source.is_some() { None } else { device_name },
            source_channels, selection, take_gate, roll_start_tick, buffer_frames,
        ))
    }

    fn open_device(
        device_name: Option<&str>, source_channels: Option<u16>, selection: InputChannels,
        take_gate: Arc<AtomicU32>, roll_start_tick: Arc<AtomicU32>,
        buffer_frames: Option<u32>,
    ) -> Result<CaptureStream> {
        let host = cpal::default_host();
        let device = match device_name {
            Some(want) => host.input_devices()?.find(|d| d.name().is_ok_and(|n| n == want))
                .ok_or_else(|| anyhow::anyhow!("input device '{want}' is unavailable"))?,
            None => host.default_input_device().ok_or_else(|| anyhow::anyhow!("no input device available"))?,
        };

        let mut config = device.default_input_config()?;
        let last_channel = match selection { InputChannels::Mono(c) => c, InputChannels::Stereo(l, r) => l.max(r) };
        let required = super::monitor::required_input_channel(last_channel, source_channels)?;
        if required >= config.channels() {
            config = super::monitor::input_config_at(&device, config.sample_rate().0, required)?;
        }
        anyhow::ensure!(required < config.channels(), "cannot open all {} required input channels", u32::from(required) + 1);
        let sample_format = config.sample_format();
        let config: cpal::StreamConfig = config.into();
        super::monitor::open_with_audio_buffer("capture", buffer_frames, |size| {
            let mut stream_config = config.clone();
            stream_config.buffer_size = size;
            Self::start_stream(
                &device, &stream_config, sample_format, selection,
                take_gate.clone(), roll_start_tick.clone(),
            )
        })
    }

    fn start_stream(
        device: &cpal::Device,
        stream_config: &cpal::StreamConfig,
        sample_format: cpal::SampleFormat,
        selection: InputChannels,
        take_gate: Arc<AtomicU32>,
        roll_start_tick: Arc<AtomicU32>,
    ) -> Result<CaptureStream> {
        let channels = stream_config.channels;
        let sample_rate = stream_config.sample_rate.0;
        let selection = selection.clamped(channels);

        let shared = Arc::new(CaptureShared::new());
        // 8 seconds of headroom so a stalled writer never costs samples.
        let rb = HeapRb::<f32>::new(sample_rate as usize * channels as usize * 8);
        let (producer, consumer) = rb.split();
        let monitor_switch = Arc::new(MonitorSwitch::default());
        let (monitor, monitor_input) = track_monitor::channel(sample_rate, monitor_switch.clone());

        // Open the stream in the device's *native* sample format and convert
        // to f32 in the callback. Requesting f32 unconditionally makes raw
        // ALSA `hw:` devices (e.g. the UMC404HD, S32_LE only) fail with
        // EINVAL in snd_pcm_hw_params_set_format; only plug layers convert.
        let stream = match sample_format {
            cpal::SampleFormat::F32 => build_capture_stream::<f32>(device, stream_config, channels, selection, Arc::clone(&take_gate), Arc::clone(&shared), producer, monitor),
            cpal::SampleFormat::I32 => build_capture_stream::<i32>(device, stream_config, channels, selection, Arc::clone(&take_gate), Arc::clone(&shared), producer, monitor),
            cpal::SampleFormat::I16 => build_capture_stream::<i16>(device, stream_config, channels, selection, Arc::clone(&take_gate), Arc::clone(&shared), producer, monitor),
            cpal::SampleFormat::U16 => build_capture_stream::<u16>(device, stream_config, channels, selection, Arc::clone(&take_gate), Arc::clone(&shared), producer, monitor),
            cpal::SampleFormat::I8  => build_capture_stream::<i8>(device, stream_config, channels, selection, Arc::clone(&take_gate), Arc::clone(&shared), producer, monitor),
            cpal::SampleFormat::U8  => build_capture_stream::<u8>(device, stream_config, channels, selection, Arc::clone(&take_gate), Arc::clone(&shared), producer, monitor),
            cpal::SampleFormat::F64 => build_capture_stream::<f64>(device, stream_config, channels, selection, Arc::clone(&take_gate), Arc::clone(&shared), producer, monitor),
            other => anyhow::bail!("unsupported input sample format {other:?}"),
        }?;
        stream.play()?;

        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (take_tx, take_rx) = crossbeam_channel::unbounded();
        let analysis_tap = Arc::new(Mutex::new(AnalysisTapSlot::default()));
        let w_shared = Arc::clone(&shared);
        let w_gate = Arc::clone(&take_gate);
        let w_tap = Arc::clone(&analysis_tap);
        let writer_handle = std::thread::spawn(move || {
            run_writer_with_tap(consumer, w_shared, channels, selection, sample_rate, w_gate, roll_start_tick, ctrl_rx, take_tx, w_tap)
        });

        Ok(CaptureStream {
            _stream: Some(stream),
            shared,
            device_name: device.name().unwrap_or_default(),
            channels,
            sample_rate,
            selection,
            ctrl_tx,
            take_rx,
            writer_handle: Some(writer_handle),
            plugin: None,
            monitor_switch,
            monitor_input: Some(monitor_input),
            analysis_tap,
        })
    }

    /// Install (or replace) an off-RT dual-channel analysis tap on this capture stream.
    /// Swapped into the writer thread via a mutex checked only inside `run_writer`.
    pub fn install_analysis_tap(&self, cfg: AnalysisTapConfig) -> AnalysisTapHandle {
        let (sink, mut handle) = AnalysisTapSink::new(cfg, self.sample_rate);
        let tap_gen = {
            let mut slot = self.analysis_tap.lock().unwrap_or_else(|e| e.into_inner());
            slot.active_gen += 1;
            slot.pending = Some(sink);
            slot.active = true;
            self.shared.tap_active.store(true, Ordering::Release);
            slot.active_gen
        };
        handle.tap_slot = Some(Arc::clone(&self.analysis_tap));
        handle.shared = Some(Arc::clone(&self.shared));
        handle.tap_gen = tap_gen;
        handle
    }

    /// Create a `Send + Sync` remote handle sharing this stream's writer
    /// channel, take receiver, meters, monitor switch, and analysis-tap slot.
    pub fn remote(&self) -> CaptureRemote {
        CaptureRemote {
            shared: Arc::clone(&self.shared),
            device_name: self.device_name.clone(),
            channels: self.channels,
            sample_rate: self.sample_rate,
            selection: self.selection,
            ctrl_tx: self.ctrl_tx.clone(),
            take_rx: self.take_rx.clone(),
            monitor_switch: Arc::clone(&self.monitor_switch),
            analysis_tap: Arc::clone(&self.analysis_tap),
        }
    }

    pub fn take_monitor_input(&mut self) -> Option<TrackMonitorInput> {
        self.monitor_input.take()
    }

    pub fn set_monitoring(&self, enabled: bool) {
        self.monitor_switch.set_enabled(enabled);
    }

    pub fn is_monitoring(&self) -> bool {
        self.monitor_switch.is_enabled()
    }

    /// Load on the caller/main thread, process on the writer, and return the
    /// processor to its controller after writer shutdown. Never print dry on failure.
    pub fn set_plugin(&mut self, slot: &crate::project::ClapSlot) -> Result<()> {
        anyhow::ensure!(self.selection.out_channels() == 1, "AmpForge recording needs a mono input; select Mono in the track input picker");
        let (owner, processor) = super::live_plugin::LivePlugin::load(slot, self.sample_rate).map_err(anyhow::Error::msg)?;
        if let Err(error) = self.ctrl_tx.send(WriterCmd::Plugin(Box::new(processor))) {
            drop(error); // Return the processor before dropping its controller.
            drop(owner);
            anyhow::bail!("recording writer disconnected");
        }
        self.plugin = Some(owner);
        Ok(())
    }

    pub fn pump_plugin(&mut self, bpm: f64) {
        if let Some(plugin) = &mut self.plugin { plugin.set_tempo(bpm); let _ = plugin.pump(); }
    }

    /// Print the same amp/cabinet DSP used by monitoring into the take WAV.
    /// Preparing rigs and IR buffers never runs on the capture callback.
    pub fn set_guitar(&mut self, settings: Option<super::amp::AmpSettings>, ir: &[f32]) {
        let rigs = settings.map(|settings| Box::new(std::array::from_fn(|_| {
            let mut rig = super::amp::GuitarRig::new(self.sample_rate);
            rig.set(settings);
            rig.set_ir(ir);
            rig
        })));
        let _ = self.ctrl_tx.send(WriterCmd::Guitar(rigs));
        self.plugin = None; // Writer returned any external processor before controller teardown.
    }

    pub fn set_nam(&mut self, settings: super::amp::AmpSettings, ir: &[f32], model: super::nam::NamModel) -> Result<()> {
        anyhow::ensure!(self.selection.out_channels() == 1, "NAM recording needs a mono input; select Mono in the track input picker");
        let mut rig = super::amp::GuitarRig::new(self.sample_rate);
        rig.set(settings);
        rig.set_ir(ir);
        rig.set_nam(model);
        let rigs = Box::new([rig, super::amp::GuitarRig::new(self.sample_rate)]);
        self.ctrl_tx.send(WriterCmd::Guitar(Some(rigs)))
            .map_err(|_| anyhow::anyhow!("recording writer disconnected"))?;
        self.plugin = None;
        Ok(())
    }

    /// Update controls without clearing filter, gate, or pedal histories.
    pub fn set_guitar_settings(&self, settings: super::amp::AmpSettings) {
        let _ = self.ctrl_tx.send(WriterCmd::GuitarSettings(settings));
    }

    /// Begin a recording session; takes split per take-gate open window,
    /// written as `<base>-p<N>.wav`.
    pub fn begin_session(&self, base: PathBuf) {
        self.shared.session_active.store(true, Ordering::Release);
        let _ = self.ctrl_tx.send(WriterCmd::StartSession { base });
    }

    /// End the session; any open take finalizes into a `TakeEvent`.
    pub fn end_session(&self) {
        let _ = self.ctrl_tx.send(WriterCmd::StopSession);
    }

    /// End the session and report whether the writer thread channel was still connected.
    pub fn end_session_checked(&self) -> bool {
        self.ctrl_tx.send(WriterCmd::StopSession).is_ok()
    }

    /// Hardware-free capture handle backed by an injected event channel for
    /// testing GUI/TUI `poll_recording` consumers.
    pub fn synthetic(sample_rate: u32, selection: InputChannels) -> (Self, Sender<TakeEvent>) {
        let (ctrl_tx, _ctrl_rx) = crossbeam_channel::unbounded();
        let (take_tx, take_rx) = crossbeam_channel::unbounded();
        let stream = CaptureStream {
            _stream: None,
            shared: Arc::new(CaptureShared::new()),
            device_name: "synthetic".into(),
            channels: selection.out_channels(),
            sample_rate,
            selection,
            ctrl_tx,
            take_rx,
            writer_handle: None,
            plugin: None,
            monitor_switch: Default::default(),
            monitor_input: None,
            analysis_tap: Arc::new(Mutex::new(AnalysisTapSlot::default())),
        };
        (stream, take_tx)
    }

    /// Hardware-free capture handle with a real writer thread, ring buffer,
    /// analysis-tap slot, and pre-gate lead-in isolation for headless end-to-end tests.
    pub fn synthetic_with_writer(
        sample_rate: u32,
        in_channels: u16,
        selection: InputChannels,
        take_gate: Arc<AtomicU32>,
        roll_start_tick: Arc<AtomicU32>,
    ) -> (Self, SyntheticCaptureFeeder) {
        let ch = in_channels.max(1);
        let selection = selection.clamped(ch);
        let shared = Arc::new(CaptureShared::new());
        let rb = HeapRb::<f32>::new(sample_rate as usize * ch as usize * 8);
        let (producer, consumer) = rb.split();
        let monitor_switch = Arc::new(MonitorSwitch::default());
        let (monitor, monitor_input) = track_monitor::channel(sample_rate, Arc::clone(&monitor_switch));
        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (take_tx, take_rx) = crossbeam_channel::unbounded();
        let analysis_tap = Arc::new(Mutex::new(AnalysisTapSlot::default()));

        let w_shared = Arc::clone(&shared);
        let w_gate = Arc::clone(&take_gate);
        let w_tap = Arc::clone(&analysis_tap);
        let writer_handle = std::thread::spawn(move || {
            run_writer_with_tap(
                consumer,
                w_shared,
                ch,
                selection,
                sample_rate,
                w_gate,
                roll_start_tick,
                ctrl_rx,
                take_tx,
                w_tap,
            );
        });

        let stream = CaptureStream {
            _stream: None,
            shared: Arc::clone(&shared),
            device_name: "synthetic-writer".into(),
            channels: ch,
            sample_rate,
            selection,
            ctrl_tx,
            take_rx,
            writer_handle: Some(writer_handle),
            plugin: None,
            monitor_switch,
            monitor_input: Some(monitor_input),
            analysis_tap,
        };
        let feeder = SyntheticCaptureFeeder {
            ch,
            selection,
            scratch: vec![0.0f32; 4096 * ch as usize],
            take_gate,
            shared,
            producer,
            monitor,
        };
        (stream, feeder)
    }

    /// `(peak 0..=1, clip latch)` for the meter.
    pub fn meter(&self) -> (f32, bool) {
        (
            f32::from_bits(self.shared.peak.load(Ordering::Relaxed)),
            self.shared.clipped.load(Ordering::Relaxed),
        )
    }

    pub fn reset_clip_latch(&self) {
        self.shared.clipped.store(false, Ordering::Relaxed);
    }
}

/// Hardware-free capture block feeder returned by [`CaptureStream::synthetic_with_writer`].
pub struct SyntheticCaptureFeeder {
    ch: u16,
    selection: InputChannels,
    scratch: Vec<f32>,
    take_gate: Arc<AtomicU32>,
    shared: Arc<CaptureShared>,
    producer: ringbuf::HeapProd<f32>,
    monitor: MonitorWriter,
}

impl SyntheticCaptureFeeder {
    /// Feed interleaved `f32` frames through the real RT capture block processor
    /// (`take_gate`, `gate_open_marker`, ring buffer, and meters).
    pub fn push_interleaved(&mut self, raw: &[f32]) {
        process_capture_block(
            raw,
            self.ch as usize,
            self.selection,
            &mut self.scratch,
            &self.take_gate,
            &self.shared,
            &mut self.producer,
            &mut self.monitor,
        );
    }

    /// Number of frames pushed into the capture ring so far.
    pub fn frames_pushed(&self) -> u64 {
        self.shared.frames_pushed.load(Ordering::Acquire)
    }
}

impl Drop for CaptureStream {
    fn drop(&mut self) {
        self.set_monitoring(false);
        // Stop producing before draining/joining. In particular a costly
        // external amp must not chase a continuously refilled input ring.
        self._stream.take();
        let _ = self.ctrl_tx.send(WriterCmd::Shutdown);
        if let Some(h) = self.writer_handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires the installed AmpForge CLAP; no audio hardware is opened"]
    fn ampforge_rearming_starts_a_fresh_processor() {
        let path = std::path::PathBuf::from(std::env::var_os("HOME").unwrap())
            .join(".clap/AmpForge/ampforge_main.clap");
        let slot = crate::project::ClapSlot {
            uid: "guitar-ampforge".into(), path: path.to_string_lossy().into_owned(),
            id: super::super::live_plugin::AMPFORGE_ID.into(), state: None,
            params: [("22".into(), 18.), ("26".into(), -12.)].into_iter().collect(),
        };
        let (mut producer, consumer) = HeapRb::<f32>::new(8192).split();
        let shared = Arc::new(CaptureShared::new());
        let gate = Arc::new(AtomicU32::new(0));
        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (take_tx, take_rx) = crossbeam_channel::unbounded();
        let worker_shared = shared.clone(); let worker_gate = gate.clone();
        let writer = std::thread::spawn(move || run_writer(consumer, worker_shared, 1, InputChannels::Mono(0),
            44_100, worker_gate, Arc::new(AtomicU32::new(0)), ctrl_rx, take_tx));
        let mut capture = CaptureStream {
            _stream: None, shared, device_name: "synthetic input".into(), channels: 1,
            sample_rate: 44_100, selection: InputChannels::Mono(0), ctrl_tx, take_rx,
            writer_handle: Some(writer), plugin: None,
            monitor_switch: Default::default(), monitor_input: None,
            analysis_tap: Arc::new(Mutex::new(AnalysisTapSlot::default())),
        };
        let input: Vec<f32> = (0..4096).map(|i| (i as f32 * 0.11).sin() * 0.06).collect();
        let dir = std::env::temp_dir().join(format!("daw-ampforge-rearm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut takes = Vec::new();
        for pass in 0..2 {
            capture.set_plugin(&slot).unwrap();
            let base = dir.join(format!("take-{pass}"));
            capture.begin_session(base.clone());
            gate.store(pass * 2 + 1, Ordering::Release);
            let file = PathBuf::from(format!("{}-p1.wav", base.display()));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !file.exists() {
                assert!(std::time::Instant::now() < deadline); std::thread::sleep(std::time::Duration::from_millis(2));
            }
            assert_eq!(producer.push_slice(&input), input.len());
            while producer.occupied_len() > 0 {
                assert!(std::time::Instant::now() < deadline); std::thread::sleep(std::time::Duration::from_millis(2));
            }
            gate.store(pass * 2 + 2, Ordering::Release);
            capture.end_session();
            let TakeEvent::Saved(take) = capture.take_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() else {
                panic!("expected saved take");
            };
            takes.push(hound::WavReader::open(take.path).unwrap().samples::<f32>().map(Result::unwrap).collect::<Vec<_>>());
        }
        drop(capture);
        assert_eq!(takes[0].len(), input.len());
        assert_eq!(takes[0], takes[1], "a new take must not inherit frozen delay/filter history from the previous take");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn extract_mono_channel_from_4ch() {
        // frame i: ch1 = i, other channels are -1 markers.
        let mut data = Vec::new();
        for i in 0..5 {
            for c in 0..4 {
                data.push(if c == 1 { i as f32 } else { -1.0 });
            }
        }
        let out = extract_channels(&data, 4, InputChannels::Mono(1));
        assert_eq!(out, vec![0.0, 1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn extract_stereo_pair_from_4ch() {
        let mut data = Vec::new();
        for i in 0..3 {
            for c in 0..4 {
                data.push((i * 10 + c) as f32);
            }
        }
        let out = extract_channels(&data, 4, InputChannels::Stereo(2, 3));
        assert_eq!(out, vec![2.0, 3.0, 12.0, 13.0, 22.0, 23.0]);
    }

    #[test]
    fn extract_clamps_out_of_range_channel() {
        let data = vec![1.0, 2.0, 3.0, 4.0]; // 2 frames, 2 channels
        let out = extract_channels(&data, 2, InputChannels::Mono(7));
        assert_eq!(out, vec![2.0, 4.0]); // clamped to last channel
    }

    #[test]
    fn input_channels_serde_format() {
        assert_eq!(serde_json::to_string(&InputChannels::Mono(0)).unwrap(), r#"{"mono":0}"#);
        assert_eq!(serde_json::to_string(&InputChannels::Stereo(0, 1)).unwrap(), r#"{"stereo":[0,1]}"#);
        let m: InputChannels = serde_json::from_str(r#"{"mono":2}"#).unwrap();
        assert_eq!(m, InputChannels::Mono(2));
    }

    #[test]
    fn utc_timestamp_known_values() {
        assert_eq!(utc_timestamp(0), "19700101-000000");
        // 2023-11-14 22:13:20 UTC
        assert_eq!(utc_timestamp(1_700_000_000), "20231114-221320");
    }

    #[test]
    fn take_placement_maths() {
        // 480 ticks @ 120 bpm = 4 beats * 0.5 s = 2.0 s.
        let (start, off, len) = take_placement(480, 120.0, 12.0, 3.0).unwrap();
        assert!((start - 2.0).abs() < 1e-9);
        assert!((off - 0.012).abs() < 1e-9);
        assert!((len - 2.988).abs() < 1e-9);

        // B5: 3/4 bar index 4 (4 * 360 = 1440 ticks) @ 120 BPM = 6.0 s.
        let (start_34, off_34, len_34) = take_placement_with_timing(1440, 120.0, &[], 15.0, 2.5).unwrap();
        assert!((start_34 - 6.0).abs() < 1e-9);
        assert!((off_34 - 0.015).abs() < 1e-9);
        assert!((len_34 - 2.485).abs() < 1e-9);

        // B5: 4/4 bar index 6 (6 * 480 = 2880 ticks) after 120->60 BPM step at tick 1920 = 16.0 s.
        let step = [crate::musical_time::TempoPoint { tick: 1920, bpm: 60.0, ramp: false }];
        let mut sess = RecordingSession::default();
        sess.arm();
        sess.begin();
        sess.rolled(2880);
        let (start_step, off_step, len_step) = sess.finish_with_timing(2880, 120.0, &step, 10.0, 4.0).unwrap();
        assert!((start_step - 16.0).abs() < 1e-9, "got {start_step}");
        assert!((off_step - 0.010).abs() < 1e-9);
        assert!((len_step - 3.990).abs() < 1e-9);
        assert_eq!(sess.phase, RecordPhase::Armed);
    }

    #[test]
    fn take_placement_rejects_too_short() {
        assert!(take_placement(0, 120.0, 0.0, 0.005).is_none());
        // recorded shorter than the latency crop
        assert!(take_placement(0, 120.0, 50.0, 0.04).is_none());
    }

    #[test]
    fn alsa_alias_noise_filter() {
        assert!(is_alsa_alias_noise("surround40:CARD=U192k,DEV=0"));
        assert!(is_alsa_alias_noise("dsnoop:CARD=Generic_1,DEV=0"));
        assert!(is_alsa_alias_noise("sysdefault:CARD=Generic_1"));
        assert!(is_alsa_alias_noise("null"));
        assert!(!is_alsa_alias_noise("pipewire"));
        assert!(!is_alsa_alias_noise("default"));
        assert!(!is_alsa_alias_noise("hw:CARD=U192k,DEV=0"));
        assert!(!is_alsa_alias_noise("plughw:CARD=U192k,DEV=0"));
    }

    #[test]
    #[ignore] // needs an input device; run with -- --ignored
    fn smoke_capture_stream_sees_frames() {
        // DAW_INPUT_DEVICE selects a specific device (e.g. "hw:CARD=U192k,DEV=0"
        // to exercise a raw integer-format ALSA device); default input otherwise.
        let want = std::env::var("DAW_INPUT_DEVICE").ok();
        let gate = Arc::new(AtomicU32::new(0));
        let roll = Arc::new(AtomicU32::new(0));
        let cs = CaptureStream::open(want.as_deref(), InputChannels::Mono(0), gate, roll).expect("open input");
        eprintln!("capturing from '{}' ({} ch @ {} Hz)", cs.device_name, cs.channels, cs.sample_rate);
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert!(cs.shared.frames_seen.load(Ordering::Relaxed) > 0, "no frames captured");
    }

    #[test]
    #[ignore] // needs an input device; run with -- --ignored --nocapture
    fn smoke_capture_records_wav_and_reports_create_failure() {
        let want = std::env::var("DAW_INPUT_DEVICE").ok();
        let server_source = std::env::var("DAW_SERVER_SOURCE").ok();
        let source_channels = std::env::var("DAW_SOURCE_CHANNELS")
            .ok()
            .and_then(|s| s.parse::<u16>().ok());
        let gate = Arc::new(AtomicU32::new(0));
        let roll = Arc::new(AtomicU32::new(480));
        let cs = CaptureStream::open_routed(
            want.as_deref(),
            server_source.as_deref(),
            source_channels,
            InputChannels::Stereo(0, 1),
            Arc::clone(&gate),
            Arc::clone(&roll),
        )
        .expect("open routed input");
        eprintln!(
            "hardware capture '{}' (source={:?}, {} ch @ {} Hz)",
            cs.device_name, server_source, cs.channels, cs.sample_rate
        );

        let dir = std::env::temp_dir().join(format!("daw_hw_capture_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Real hardware pass with create failure: must emit Failed(Create), keep draining, no Saved.
        let missing = dir.join("missing-subdir").join("take");
        cs.begin_session(missing);
        gate.store(1, Ordering::Release);
        std::thread::sleep(std::time::Duration::from_millis(250));
        gate.store(2, Ordering::Release);
        cs.end_session();
        let ev_fail = cs.take_rx.recv_timeout(std::time::Duration::from_secs(2)).expect("create failure event");
        match ev_fail {
            TakeEvent::Failed(err) => {
                assert_eq!(err.stage, CaptureFailureStage::Create);
                assert_eq!(err.frames_written, 0);
                eprintln!("verified hardware create failure event: {}", err.status_message());
            }
            TakeEvent::Saved(ok) => panic!("expected create failure, got {ok:?}"),
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while cs.shared.session_active.load(Ordering::Acquire) {
            assert!(std::time::Instant::now() < deadline, "session_active did not clear after failure");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(cs.take_rx.try_recv().is_err(), "no unexpected event after create failure");

        // 2. Subsequent real hardware pass to valid directory: must record valid stereo WAV.
        let base = dir.join("hw-take");
        cs.begin_session(base);
        gate.store(3, Ordering::Release);
        std::thread::sleep(std::time::Duration::from_millis(350));
        gate.store(4, Ordering::Release);
        cs.end_session();
        let ev_ok = cs.take_rx.recv_timeout(std::time::Duration::from_secs(2)).expect("saved take event");
        let take = match ev_ok {
            TakeEvent::Saved(take) => take,
            TakeEvent::Failed(err) => panic!("expected successful hardware take, got {err:?}"),
        };
        let mut reader = hound::WavReader::open(&take.path).expect("open recorded wav");
        assert_eq!(reader.spec().channels, 2);
        assert_eq!(reader.spec().sample_rate, cs.sample_rate);
        let samples: Vec<f32> = reader.samples::<f32>().map(Result::unwrap).collect();
        let frames = samples.len() / 2;
        let peak = samples.iter().fold(0f32, |acc, &s| acc.max(s.abs()));
        assert!(frames > 0 && take.duration_sec > 0.1, "expected >0.1s audio, got {}s ({frames} frames)", take.duration_sec);
        assert_eq!(take.start_tick, 480);
        assert_eq!(take.dropped_frames, 0, "unexpected dropped frames during hardware check");
        eprintln!(
            "verified hardware saved take: {} frames ({:.3}s), peak={:.4}, dropped={}, frames_seen={}",
            frames,
            take.duration_sec,
            peak,
            take.dropped_frames,
            cs.shared.frames_seen.load(Ordering::Relaxed)
        );

        drop(cs);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn writer_splits_takes_per_gate_window() {
        let dir = std::env::temp_dir().join(format!("daw_gate_writer_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("take");

        let rb = ringbuf::HeapRb::<f32>::new(48_000);
        let (mut prod, cons) = rb.split();
        let shared = Arc::new(CaptureShared::new());
        let gate = Arc::new(AtomicU32::new(0));
        let roll_tick = Arc::new(AtomicU32::new(0));
        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (take_tx, take_rx) = crossbeam_channel::unbounded();

        let g = Arc::clone(&gate);
        let rt = Arc::clone(&roll_tick);
        let sh = Arc::clone(&shared);
        let h = std::thread::spawn(move || {
            run_writer(cons, sh, 1, InputChannels::Mono(0), 48_000, g, rt, ctrl_rx, take_tx)
        });

        ctrl_tx.send(WriterCmd::StartSession { base: base.clone() }).unwrap();
        // Pass 1: open at tick 480, 100 frames, close.
        roll_tick.store(480, Ordering::Release);
        gate.fetch_add(1, Ordering::Release); // open (1)
        prod.push_slice(&[0.5f32; 100]);
        std::thread::sleep(std::time::Duration::from_millis(40));
        gate.fetch_add(1, Ordering::Release); // close (2)
        std::thread::sleep(std::time::Duration::from_millis(40));
        // Pass 2: open at tick 960, 50 frames, close.
        roll_tick.store(960, Ordering::Release);
        gate.fetch_add(1, Ordering::Release); // open (3)
        prod.push_slice(&[0.25f32; 50]);
        std::thread::sleep(std::time::Duration::from_millis(40));
        gate.fetch_add(1, Ordering::Release); // close (4)
        std::thread::sleep(std::time::Duration::from_millis(40));
        ctrl_tx.send(WriterCmd::Shutdown).unwrap();
        h.join().unwrap();

        let takes: Vec<TakeResult> = take_rx
            .try_iter()
            .map(|ev| match ev {
                TakeEvent::Saved(take) => take,
                TakeEvent::Failed(err) => panic!("unexpected failure: {err:?}"),
            })
            .collect();
        assert_eq!(takes.len(), 2, "one TakeResult per gate window, got {}", takes.len());
        assert_eq!(takes[0].start_tick, 480);
        assert_eq!(takes[1].start_tick, 960);
        assert!(takes[0].path.to_string_lossy().contains("-p1"));
        assert!(takes[1].path.to_string_lossy().contains("-p2"));
        assert!((takes[0].duration_sec - 100.0 / 48_000.0).abs() < 1e-6);
        assert!((takes[1].duration_sec - 50.0 / 48_000.0).abs() < 1e-6);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn writer_extracts_selected_channel() {
        // 100 frames of 4-channel ring data; ch1 carries the frame index.
        // (The callback gates what enters the ring, so the writer keeps all.)
        let rb = ringbuf::HeapRb::<f32>::new(4096);
        let (mut prod, cons) = rb.split();
        let mut data = Vec::new();
        for i in 0..100 {
            for c in 0..4 {
                data.push(if c == 1 { i as f32 } else { -1.0 });
            }
        }
        assert_eq!(prod.push_slice(&data), data.len());

        let dir = std::env::temp_dir().join(format!("daw_writer_ch_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("take");

        let shared = Arc::new(CaptureShared::new());
        let gate = Arc::new(AtomicU32::new(1)); // already open
        let roll_tick = Arc::new(AtomicU32::new(0));
        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (take_tx, take_rx) = crossbeam_channel::unbounded();
        ctrl_tx.send(WriterCmd::StartSession { base: base.clone() }).unwrap();
        let g2 = Arc::clone(&gate);
        let h = std::thread::spawn(move || {
            run_writer(cons, shared, 4, InputChannels::Mono(1), 48_000, gate, roll_tick, ctrl_rx, take_tx)
        });
        std::thread::sleep(std::time::Duration::from_millis(40));
        g2.fetch_add(1, Ordering::Release); // close -> finalize
        std::thread::sleep(std::time::Duration::from_millis(40));
        ctrl_tx.send(WriterCmd::Shutdown).unwrap();
        h.join().unwrap();

        let TakeEvent::Saved(result) = take_rx.try_recv().expect("a TakeEvent") else {
            panic!("expected saved take");
        };
        let mut reader = hound::WavReader::open(&result.path).unwrap();
        assert_eq!(reader.spec().channels, 1);
        let samples: Vec<f32> = reader.samples::<f32>().map(|s| s.unwrap()).collect();
        let expected: Vec<f32> = (0..100).map(|i| i as f32).collect();
        assert_eq!(samples, expected);
        std::fs::remove_dir_all(std::path::Path::new(&result.path).parent().unwrap()).ok();
    }

    #[test]
    fn writer_prints_amp_and_ir_with_independent_stereo_state() {
        use super::super::amp::{AmpSettings, Cabinet, GuitarRig};
        let settings = AmpSettings { gain: 0.8, gate: 0.0, cabinet: Cabinet::Ir, ..Default::default() };
        let ir = [0.8, 0.2, -0.1];
        let make_rig = || {
            let mut rig = GuitarRig::new(48_000);
            rig.set(settings);
            rig.set_ir(&ir);
            rig
        };
        let mut left = make_rig();
        let mut right = make_rig();
        let mut raw = Vec::new();
        let mut dry = Vec::new();
        let mut expected = Vec::new();
        for i in 0..1024 {
            let l = (i as f32 * 0.07).sin() * 0.08;
            let r = (i as f32 * 0.13).sin() * 0.15;
            raw.extend_from_slice(&[-0.9, r, 0.9, l]);
            dry.extend_from_slice(&[l, r]);
            expected.extend_from_slice(&[left.process(l), right.process(r)]);
        }
        let (mut prod, cons) = HeapRb::<f32>::new(8192).split();
        assert_eq!(prod.push_slice(&raw), raw.len());
        let dir = std::env::temp_dir().join(format!("daw_writer_rig_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let gate = Arc::new(AtomicU32::new(1));
        let g = gate.clone();
        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (take_tx, take_rx) = crossbeam_channel::unbounded();
        ctrl_tx.send(WriterCmd::Guitar(Some(Box::new([make_rig(), make_rig()])))).unwrap();
        ctrl_tx.send(WriterCmd::StartSession { base: dir.join("take") }).unwrap();
        let shared = Arc::new(CaptureShared::new());
        let consumed = shared.clone();
        let writer = std::thread::spawn(move || run_writer(cons, shared, 4, InputChannels::Stereo(3, 1),
            48_000, g, Arc::new(AtomicU32::new(960)), ctrl_rx, take_tx));
        // Wait for consumption, not scheduling time, before closing the gate.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while prod.occupied_len() > 0 {
            assert!(std::time::Instant::now() < deadline, "writer did not consume input");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        gate.store(2, Ordering::Release);
        let TakeEvent::Saved(take) = take_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap() else {
            panic!("expected saved take");
        };
        ctrl_tx.send(WriterCmd::Shutdown).unwrap();
        writer.join().unwrap();
        let mut wav = hound::WavReader::open(&take.path).unwrap();
        assert_eq!(wav.spec().channels, 2);
        assert_eq!(wav.spec().sample_rate, 48_000);
        let samples: Vec<f32> = wav.samples::<f32>().map(Result::unwrap).collect();
        assert_eq!(samples, expected, "the WAV must contain the amp and cabinet, with separate L/R histories");
        assert!(samples.iter().zip(dry).any(|(wet, dry)| (wet - dry).abs() > 0.05));
        assert_eq!(take.start_tick, 960);
        assert_eq!(consumed.dropped_frames.load(Ordering::Relaxed), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn writer_zero_frame_take_deletes_file_and_stays_silent() {
        let rb = ringbuf::HeapRb::<f32>::new(64);
        let (_prod, cons) = rb.split();
        let shared = Arc::new(CaptureShared::new());
        let gate = Arc::new(AtomicU32::new(0));
        let roll_tick = Arc::new(AtomicU32::new(0));
        let dir = std::env::temp_dir().join(format!("daw_writer_empty_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("take");

        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (take_tx, take_rx) = crossbeam_channel::unbounded();
        ctrl_tx.send(WriterCmd::StartSession { base: base.clone() }).unwrap();
        let g2 = Arc::clone(&gate);
        let h = std::thread::spawn(move || {
            run_writer(cons, shared, 2, InputChannels::Mono(0), 48_000, gate, roll_tick, ctrl_rx, take_tx)
        });
        std::thread::sleep(std::time::Duration::from_millis(20));
        g2.fetch_add(2, Ordering::Release); // open+close with nothing pushed
        std::thread::sleep(std::time::Duration::from_millis(20));
        ctrl_tx.send(WriterCmd::Shutdown).unwrap();
        h.join().unwrap();

        assert!(take_rx.try_recv().is_err(), "zero-frame takes emit no TakeResult");
        assert!(!dir.join("take-p1.wav").exists(), "zero-frame take file deleted");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn session_phases_and_finish() {
        let mut s = RecordingSession::default();
        assert_eq!(s.phase, RecordPhase::Idle);
        s.arm();
        assert_eq!(s.phase, RecordPhase::Armed);
        s.begin();
        assert_eq!(s.phase, RecordPhase::AwaitingRoll);
        s.rolled(960);
        assert_eq!(s.phase, RecordPhase::Recording);
        let (start, _, _) = s.finish(960, 120.0, 0.0, 1.0).unwrap();
        assert!((start - 4.0).abs() < 1e-9); // 960 ticks @ 120 bpm = 4 s
        assert_eq!(s.phase, RecordPhase::Armed);
        s.disarm();
        assert_eq!(s.phase, RecordPhase::Idle);
    }

    #[test]
    fn writer_reports_create_failure_instead_of_dropping_it() {
        let rb = ringbuf::HeapRb::<f32>::new(4096);
        let (mut prod, cons) = rb.split();
        let shared = Arc::new(CaptureShared::new());
        let gate = Arc::new(AtomicU32::new(0));
        let roll_tick = Arc::new(AtomicU32::new(0));
        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (take_tx, take_rx) = crossbeam_channel::unbounded();

        let missing_base = std::env::temp_dir()
            .join(format!("daw_no_such_dir_{}", std::process::id()))
            .join("take");
        let expected_path = PathBuf::from(format!("{}-p1.wav", missing_base.display()));
        ctrl_tx.send(WriterCmd::StartSession { base: missing_base }).unwrap();

        let g = Arc::clone(&gate);
        let h = std::thread::spawn(move || {
            run_writer(cons, shared, 1, InputChannels::Mono(0), 48_000, g, roll_tick, ctrl_rx, take_tx)
        });
        gate.store(1, Ordering::Release);
        prod.push_slice(&[0.5f32; 64]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while prod.occupied_len() > 0 {
            assert!(std::time::Instant::now() < deadline, "ring must drain after create failure");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        gate.store(2, Ordering::Release);
        ctrl_tx.send(WriterCmd::StopSession).unwrap();
        ctrl_tx.send(WriterCmd::Shutdown).unwrap();
        h.join().unwrap();

        let events: Vec<TakeEvent> = take_rx.try_iter().collect();
        assert_eq!(events.len(), 1, "expected exactly one failure event");
        match &events[0] {
            TakeEvent::Failed(err) => {
                assert_eq!(err.stage, CaptureFailureStage::Create);
                assert_eq!(err.path, expected_path);
                assert_eq!(err.frames_written, 0);
            }
            TakeEvent::Saved(ok) => panic!("must never emit success on create failure: {ok:?}"),
        }
    }

    struct ScriptedSink {
        samples: Vec<f32>,
        fail_write_at_sample: Option<usize>,
        fail_finalize: bool,
        path: PathBuf,
        create_file: bool,
    }

    impl SampleSink for ScriptedSink {
        fn write_sample(&mut self, sample: f32) -> std::result::Result<(), String> {
            if self.fail_write_at_sample == Some(self.samples.len()) {
                return Err("disk full".into());
            }
            self.samples.push(sample);
            Ok(())
        }
        fn finalize(self) -> std::result::Result<(), String> {
            if self.fail_finalize {
                return Err("flush failed".into());
            }
            if self.create_file {
                let _ = std::fs::write(&self.path, format!("samples={}", self.samples.len()));
            }
            Ok(())
        }
    }

    #[test]
    fn writer_mid_frame_write_failure_counts_complete_frames_drains_ring_and_recovers_next_pass() {
        let rb = ringbuf::HeapRb::<f32>::new(4096);
        let (mut prod, cons) = rb.split();
        let shared = Arc::new(CaptureShared::new());
        let gate = Arc::new(AtomicU32::new(0));
        let roll_tick = Arc::new(AtomicU32::new(0));
        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (take_tx, take_rx) = crossbeam_channel::unbounded();

        let dir = std::env::temp_dir().join(format!("daw_mid_frame_fail_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("take");
        let p1 = PathBuf::from(format!("{}-p1.wav", base.display()));
        let p2 = PathBuf::from(format!("{}-p2.wav", base.display()));

        let g = Arc::clone(&gate);
        let rt = Arc::clone(&roll_tick);
        let sh = Arc::clone(&shared);
        let mut created = 0usize;
        let h = std::thread::spawn(move || {
            run_writer_with_factory(
                cons,
                sh,
                2,
                InputChannels::Stereo(0, 1),
                48_000,
                g,
                rt,
                ctrl_rx,
                take_tx,
                None,
                |path, _spec| {
                    created += 1;
                    // Pass 1 fails on sample index 11 (right channel of frame 5 -> 5 complete frames).
                    // Pass 2 succeeds cleanly.
                    let fail_at = if created == 1 { Some(11) } else { None };
                    Ok(ScriptedSink {
                        samples: Vec::new(),
                        fail_write_at_sample: fail_at,
                        fail_finalize: false,
                        path: path.to_path_buf(),
                        create_file: false,
                    })
                },
            )
        });

        ctrl_tx.send(WriterCmd::StartSession { base }).unwrap();

        // Pass 1: push 10 stereo frames (20 samples), then 16 more samples after failure.
        roll_tick.store(480, Ordering::Release);
        gate.store(1, Ordering::Release);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        std::thread::sleep(std::time::Duration::from_millis(15));
        assert_eq!(prod.push_slice(&[0.25f32; 20]), 20);
        let ev1 = take_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        match ev1 {
            TakeEvent::Failed(err) => {
                assert_eq!(err.stage, CaptureFailureStage::Write);
                assert_eq!(err.path, p1);
                assert_eq!(err.frames_written, 5, "only complete stereo frames may be counted");
                assert!(err.message.contains("disk full"));
            }
            TakeEvent::Saved(ok) => panic!("expected write failure, got {ok:?}"),
        }
        // Push more samples while gate is still open; writer must keep draining the ring.
        assert_eq!(prod.push_slice(&[0.5f32; 32]), 32);
        while prod.occupied_len() > 0 {
            assert!(std::time::Instant::now() < deadline, "ring must keep draining after write failure");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // Close pass 1: must NOT emit Saved or a second error.
        gate.store(2, Ordering::Release);
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(take_rx.try_recv().is_err(), "failed pass must never emit success on close");

        // Pass 2: later loop pass succeeds normally.
        roll_tick.store(960, Ordering::Release);
        gate.store(3, Ordering::Release);
        std::thread::sleep(std::time::Duration::from_millis(15));
        assert_eq!(prod.push_slice(&[0.1f32; 40]), 40); // 20 stereo frames
        while prod.occupied_len() > 0 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        gate.store(4, Ordering::Release);
        let ev2 = take_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        match ev2 {
            TakeEvent::Saved(take) => {
                assert_eq!(take.path, p2);
                assert_eq!(take.start_tick, 960);
                assert!((take.duration_sec - 20.0 / 48_000.0).abs() < 1e-6);
            }
            TakeEvent::Failed(err) => panic!("later pass should succeed, got {err:?}"),
        }

        ctrl_tx.send(WriterCmd::StopSession).unwrap();
        ctrl_tx.send(WriterCmd::Shutdown).unwrap();
        h.join().unwrap();
        assert!(take_rx.try_recv().is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn writer_finalize_failure_emits_error_keeps_partial_file_and_recovers_next_pass() {
        let rb = ringbuf::HeapRb::<f32>::new(4096);
        let (mut prod, cons) = rb.split();
        let shared = Arc::new(CaptureShared::new());
        let gate = Arc::new(AtomicU32::new(0));
        let roll_tick = Arc::new(AtomicU32::new(0));
        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (take_tx, take_rx) = crossbeam_channel::unbounded();

        let dir = std::env::temp_dir().join(format!("daw_finalize_fail_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("take");
        let p1 = PathBuf::from(format!("{}-p1.wav", base.display()));
        let p2 = PathBuf::from(format!("{}-p2.wav", base.display()));

        let g = Arc::clone(&gate);
        let rt = Arc::clone(&roll_tick);
        let sh = Arc::clone(&shared);
        let mut created = 0usize;
        let h = std::thread::spawn(move || {
            run_writer_with_factory(
                cons,
                sh,
                1,
                InputChannels::Mono(0),
                48_000,
                g,
                rt,
                ctrl_rx,
                take_tx,
                None,
                |path, _spec| {
                    created += 1;
                    // Create a partial file on disk for pass 1 to verify it isn't deleted on finalize failure.
                    std::fs::write(path, b"partial-wav-bytes").map_err(|e| e.to_string())?;
                    Ok(ScriptedSink {
                        samples: Vec::new(),
                        fail_write_at_sample: None,
                        fail_finalize: created == 1,
                        path: path.to_path_buf(),
                        create_file: true,
                    })
                },
            )
        });

        ctrl_tx.send(WriterCmd::StartSession { base }).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);

        // Pass 1: 30 frames written, then finalize fails.
        roll_tick.store(0, Ordering::Release);
        gate.store(1, Ordering::Release);
        while !p1.exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(prod.push_slice(&[0.3f32; 30]), 30);
        while prod.occupied_len() > 0 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        gate.store(2, Ordering::Release);
        let ev1 = take_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        match ev1 {
            TakeEvent::Failed(err) => {
                assert_eq!(err.stage, CaptureFailureStage::Finalize);
                assert_eq!(err.path, p1);
                assert_eq!(err.frames_written, 30);
                assert!(err.message.contains("flush failed"));
            }
            TakeEvent::Saved(ok) => panic!("expected finalize failure, got {ok:?}"),
        }
        assert!(p1.exists(), "partial data on disk must remain recoverable");

        // Pass 2: valid zero-frame take cleans up its file and emits nothing.
        gate.store(3, Ordering::Release);
        while !p2.exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        gate.store(4, Ordering::Release);
        while p2.exists() {
            assert!(std::time::Instant::now() < deadline, "zero-frame take file must be deleted");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(take_rx.try_recv().is_err(), "valid zero-frame pass emits no event");

        // Pass 3: non-empty pass succeeds.
        roll_tick.store(1920, Ordering::Release);
        gate.store(5, Ordering::Release);
        let p3 = dir.join("take-p3.wav");
        while !p3.exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(prod.push_slice(&[0.4f32; 25]), 25);
        while prod.occupied_len() > 0 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        gate.store(6, Ordering::Release);
        let ev3 = take_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        match ev3 {
            TakeEvent::Saved(take) => {
                assert_eq!(take.path, p3);
                assert_eq!(take.start_tick, 1920);
                assert!((take.duration_sec - 25.0 / 48_000.0).abs() < 1e-6);
            }
            TakeEvent::Failed(err) => panic!("pass 3 should succeed, got {err:?}"),
        }

        ctrl_tx.send(WriterCmd::StopSession).unwrap();
        ctrl_tx.send(WriterCmd::Shutdown).unwrap();
        h.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn chunked_capture_handles_oversized_odd_multichannel_blocks_wraps_and_exact_drops() {
        // 3-channel interface with tiny scratch (10 floats -> 3 frames = 9 floats per chunk)
        // and ring capacity of 17 floats (non-multiple of 3 -> holds at most 5 whole frames = 15 floats).
        let ch = 3usize;
        let mut scratch = vec![0.0f32; 10];
        let rb = ringbuf::HeapRb::<f32>::new(17);
        let (mut prod, mut cons) = rb.split();
        let shared = CaptureShared::default();
        let gate = AtomicU32::new(1); // recording open
        let sw = Arc::new(MonitorSwitch::default());
        let (mut monitor, _mon_in) = super::super::track_monitor::channel(48_000, sw);

        // Feed 8 frames (24 samples) + 2 trailing partial samples in one oversized block (> scratch len 10).
        // Channel signature per frame i: [0.1, 0.2, 0.3] so any channel swap is immediately caught.
        let mut raw = Vec::new();
        for _ in 0..8 {
            raw.extend_from_slice(&[0.1f32, 0.2, 0.3]);
        }
        raw.extend_from_slice(&[0.9, 0.9]); // incomplete trailing frame must not misalign channels

        process_capture_block(
            &raw,
            ch,
            InputChannels::Stereo(0, 2),
            &mut scratch,
            &gate,
            &shared,
            &mut prod,
            &mut monitor,
        );
        assert_eq!(shared.frames_seen.load(Ordering::Acquire), 8);
        // Ring holds 5 whole frames (15 floats); remaining 3 frames must be dropped cleanly.
        assert_eq!(shared.dropped_frames.load(Ordering::Acquire), 3);
        assert_eq!(cons.occupied_len(), 15);
        let mut drained = vec![0.0f32; 15];
        assert_eq!(cons.pop_slice(&mut drained), 15);
        for frame in drained.as_chunks::<3>().0 {
            assert_eq!(frame, &[0.1, 0.2, 0.3], "channels must never swap on chunking or drop");
        }

        // Second pass wraps the ring buffer cleanly with 4 more frames (exact fit, 0 new drops).
        let mut raw2 = Vec::new();
        for _ in 0..4 {
            raw2.extend_from_slice(&[0.4f32, 0.5, 0.6]);
        }
        process_capture_block(
            &raw2,
            ch,
            InputChannels::Stereo(0, 2),
            &mut scratch,
            &gate,
            &shared,
            &mut prod,
            &mut monitor,
        );
        assert_eq!(shared.frames_seen.load(Ordering::Acquire), 12);
        assert_eq!(shared.dropped_frames.load(Ordering::Acquire), 3);
        let mut drained2 = vec![0.0f32; 12];
        assert_eq!(cons.pop_slice(&mut drained2), 12);
        for frame in drained2.as_chunks::<3>().0 {
            assert_eq!(frame, &[0.4, 0.5, 0.6], "channels must never swap on ring wrap");
        }
    }

    #[test]
    fn analysis_tap_splits_dual_channel_off_rt_and_only_records_guitar_to_wav() {
        let dir = std::env::temp_dir().join(format!("daw_analysis_tap_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("take");

        let sr = 48_000u32;
        let rb = ringbuf::HeapRb::<f32>::new(8192);
        let (mut prod, cons) = rb.split();
        let shared = Arc::new(CaptureShared::new());
        let gate = Arc::new(AtomicU32::new(0));
        let roll_tick = Arc::new(AtomicU32::new(0));
        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (take_tx, take_rx) = crossbeam_channel::unbounded();
        let analysis_tap = Arc::new(std::sync::Mutex::new(AnalysisTapSlot::default()));

        let g = Arc::clone(&gate);
        let rt = Arc::clone(&roll_tick);
        let sh = Arc::clone(&shared);
        let tap_slot = Arc::clone(&analysis_tap);
        let writer = std::thread::spawn(move || {
            run_writer_with_tap(
                cons,
                sh,
                2,
                InputChannels::Mono(0),
                sr,
                g,
                rt,
                ctrl_rx,
                take_tx,
                tap_slot,
            )
        });

        let capture = CaptureStream {
            _stream: None,
            shared,
            device_name: "synthetic-2ch".into(),
            channels: 2,
            sample_rate: sr,
            selection: InputChannels::Mono(0),
            ctrl_tx,
            take_rx,
            writer_handle: Some(writer),
            plugin: None,
            monitor_switch: Default::default(),
            monitor_input: None,
            analysis_tap,
        };

        let mut tap = capture.install_analysis_tap(AnalysisTapConfig {
            guitar_channel: 0,
            voice_channel: Some(1),
        });

        let make_block = |start_frame: usize, count: usize| -> (Vec<f32>, Vec<f32>, Vec<f32>) {
            let mut interleaved = Vec::with_capacity(count * 2);
            let mut ch0 = Vec::with_capacity(count);
            let mut ch1 = Vec::with_capacity(count);
            for i in 0..count {
                let n = (start_frame + i) as f32;
                let g_s = (std::f32::consts::TAU * 440.0 * n / sr as f32).sin() * 0.5;
                let v_s = (std::f32::consts::TAU * 1000.0 * n / sr as f32).sin() * 0.3;
                interleaved.push(g_s);
                interleaved.push(v_s);
                ch0.push(g_s);
                ch1.push(v_s);
            }
            (interleaved, ch0, ch1)
        };

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);

        // Phase 1: IDLE_LISTENING (take == None) — tap still receives both channels, no WAV written.
        let (idle_interleaved, idle_ch0, idle_ch1) = make_block(0, 512);
        assert_eq!(prod.push_slice(&idle_interleaved), idle_interleaved.len());
        while prod.occupied_len() > 0 || tap.frames_consumed.load(Ordering::Acquire) < 512 {
            assert!(std::time::Instant::now() < deadline, "idle drain timed out");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let mut got_g1 = vec![0.0f32; 512];
        let mut got_v1 = vec![0.0f32; 512];
        let voice_cons = tap.voice.as_mut().expect("voice ring must be present");
        assert_eq!(tap.guitar.pop_slice(&mut got_g1), 512);
        assert_eq!(voice_cons.pop_slice(&mut got_v1), 512);
        assert_eq!(got_g1, idle_ch0);
        assert_eq!(got_v1, idle_ch1);
        assert!(capture.take_rx.try_recv().is_err());

        // Phase 2: Recording (take == Some(..)) — WAV gets ONLY ch0; tap gets both ch0 and ch1.
        capture.begin_session(base.clone());
        gate.store(1, Ordering::Release);
        let p1 = PathBuf::from(format!("{}-p1.wav", base.display()));
        while !p1.exists() {
            assert!(std::time::Instant::now() < deadline, "take WAV was not created");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        let (rec_interleaved, rec_ch0, rec_ch1) = make_block(512, 512);
        assert_eq!(prod.push_slice(&rec_interleaved), rec_interleaved.len());
        while prod.occupied_len() > 0 || tap.frames_consumed.load(Ordering::Acquire) < 1024 {
            assert!(std::time::Instant::now() < deadline, "recording drain timed out");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        gate.store(2, Ordering::Release);
        capture.end_session();
        let TakeEvent::Saved(take) = capture
            .take_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("expected saved take")
        else {
            panic!("expected Saved take event");
        };

        let mut got_g2 = vec![0.0f32; 512];
        let mut got_v2 = vec![0.0f32; 512];
        assert_eq!(tap.guitar.pop_slice(&mut got_g2), 512);
        assert_eq!(voice_cons.pop_slice(&mut got_v2), 512);
        assert_eq!(got_g2, rec_ch0);
        assert_eq!(got_v2, rec_ch1);
        assert_eq!(tap.frames_consumed.load(Ordering::Acquire), 1024);

        let mut reader = hound::WavReader::open(&take.path).unwrap();
        assert_eq!(reader.spec().channels, 1);
        let wav_samples: Vec<f32> = reader.samples::<f32>().map(Result::unwrap).collect();
        assert_eq!(wav_samples, rec_ch0);

        drop(capture);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn analysis_tap_drops_excess_non_blockingly_when_consumer_lags() {
        let (mut prod, mut cons) = HeapRb::<f32>::new(1024).split();
        let mut raw = Vec::with_capacity(256 * 2);
        let mut expected_ch0 = Vec::with_capacity(256);
        for i in 0..256 {
            let g = i as f32 * 0.001;
            let v = -0.5 - i as f32 * 0.001;
            raw.push(g);
            raw.push(v);
            expected_ch0.push(g);
        }
        assert_eq!(prod.push_slice(&raw), raw.len());

        let (sink, mut handle) = AnalysisTapSink::with_capacity(
            AnalysisTapConfig {
                guitar_channel: 0,
                voice_channel: None,
            },
            48_000,
            64,
        );
        assert!(handle.voice.is_none());
        let mut active_tap = Some(sink);
        let mut take = Some(OpenTake {
            writer: ScriptedSink {
                samples: Vec::new(),
                fail_write_at_sample: None,
                fail_finalize: false,
                path: PathBuf::from("lag-test.wav"),
                create_file: false,
            },
            path: PathBuf::from("lag-test.wav"),
            written: 0,
            trimmed: 0,
            gate: 1,
        });
        let shared = CaptureShared::new();
        let mut buf = vec![0.0f32; 512];
        let mut dsp = CaptureDsp::Dry;
        let (out_tx, _out_rx) = crossbeam_channel::unbounded();
        let mut frames_consumed = 0u64;

        assert!(drain_ring(
            &mut cons,
            &shared,
            &mut frames_consumed,
            &mut take,
            &mut buf,
            2,
            InputChannels::Mono(0),
            &mut dsp,
            &out_tx,
            &mut active_tap,
        ));
        assert_eq!(frames_consumed, 256);
        assert_eq!(handle.frames_consumed.load(Ordering::Acquire), 256);

        // Tap ring capped at 64 samples without stalling the WAV sink, which got all 256 frames.
        let mut tap_out = vec![0.0f32; 128];
        assert_eq!(handle.guitar.pop_slice(&mut tap_out), 64);
        assert_eq!(&tap_out[..64], &expected_ch0[..64]);
        let open = take.take().unwrap();
        assert_eq!(open.written, 256);
        assert_eq!(open.writer.samples, expected_ch0);
    }

    #[test]
    fn dual_channel_analysis_tap_drops_equally_and_preserves_alignment() {
        let (mut sink, mut handle) = AnalysisTapSink::with_capacity(
            AnalysisTapConfig {
                guitar_channel: 0,
                voice_channel: Some(1),
            },
            48_000,
            10,
        );
        // Pre-fill 6 frames into the voice ring so voice only has 4 vacant slots
        // while guitar has all 10 vacant slots.
        let mut voice_seed = vec![9.0f32; 6];
        let mut seed_interleaved = Vec::new();
        for &v in &voice_seed {
            seed_interleaved.push(-1.0f32);
            seed_interleaved.push(v);
        }
        sink.push_interleaved(&seed_interleaved, 2, 100);
        // Drain ONLY the 6 guitar frames so guitar has 10 vacant and voice has 4 vacant.
        let mut g_drain = [0.0f32; 6];
        assert_eq!(handle.guitar.pop_slice(&mut g_drain), 6);
        assert_eq!(handle.guitar.vacant_len(), 10);
        assert_eq!(handle.voice.as_ref().unwrap().vacant_len(), 4);
        assert_eq!(handle.first_frame.load(Ordering::Acquire), 100);
        assert_eq!(handle.dropped_frames.load(Ordering::Acquire), 0);

        // Push 8 dual-channel frames; both rings must clamp to `fit = 4` (dropping 4 each).
        let mut chunk = Vec::with_capacity(16);
        for i in 0..8 {
            chunk.push(10.0 + i as f32);
            chunk.push(20.0 + i as f32);
        }
        sink.push_interleaved(&chunk, 2, 106);

        assert_eq!(handle.frames_consumed.load(Ordering::Acquire), 114);
        assert_eq!(handle.dropped_frames.load(Ordering::Acquire), 4);
        assert_eq!(handle.guitar.occupied_len(), 4);
        assert_eq!(handle.voice.as_ref().unwrap().occupied_len(), 10);

        // Drain the 6 earlier voice frames, then verify the 4 kept guitar/voice frames match.
        let mut v_old = [0.0f32; 6];
        assert_eq!(handle.voice.as_mut().unwrap().pop_slice(&mut v_old), 6);
        voice_seed.truncate(6);
        assert_eq!(&v_old[..], &voice_seed[..]);

        let mut g_out = [0.0f32; 8];
        let mut v_out = [0.0f32; 8];
        let popped = handle.pop_aligned_frames(&mut g_out, &mut v_out);
        assert_eq!(popped, 4);
        assert_eq!(&g_out[..4], &[10.0, 11.0, 12.0, 13.0]);
        assert_eq!(&v_out[..4], &[20.0, 21.0, 22.0, 23.0]);
        assert_eq!(handle.guitar.occupied_len(), 0);
        assert_eq!(handle.voice.as_ref().unwrap().occupied_len(), 0);
    }

    #[test]
    fn process_capture_block_pushes_when_tap_active_even_with_closed_gate() {
        let ch = 2usize;
        let mut scratch = vec![0.0f32; 64];
        let rb = ringbuf::HeapRb::<f32>::new(64);
        let (mut prod, mut cons) = rb.split();
        let shared = CaptureShared::default();
        let gate = AtomicU32::new(0); // even = not recording
        let sw = Arc::new(MonitorSwitch::default());
        let (mut monitor, _mon_in) = super::super::track_monitor::channel(48_000, sw);

        let raw = [0.1f32, -0.2, 0.3, -0.4, 0.5, -0.6]; // 3 stereo frames

        // With tap_active = false and take_gate = 0, ring must remain empty.
        assert!(!shared.tap_active.load(Ordering::Relaxed));
        process_capture_block(
            &raw,
            ch,
            InputChannels::Mono(0),
            &mut scratch,
            &gate,
            &shared,
            &mut prod,
            &mut monitor,
        );
        assert_eq!(cons.occupied_len(), 0);
        assert_eq!(shared.frames_seen.load(Ordering::Acquire), 3);

        // With tap_active = true and take_gate = 0 (IDLE_LISTENING), frames must reach the ring.
        shared.tap_active.store(true, Ordering::Release);
        process_capture_block(
            &raw,
            ch,
            InputChannels::Mono(0),
            &mut scratch,
            &gate,
            &shared,
            &mut prod,
            &mut monitor,
        );
        assert_eq!(cons.occupied_len(), raw.len());
        let mut drained = vec![0.0f32; raw.len()];
        assert_eq!(cons.pop_slice(&mut drained), raw.len());
        assert_eq!(drained, raw);
        assert_eq!(shared.frames_seen.load(Ordering::Acquire), 6);
    }

    #[test]
    fn install_analysis_tap_sets_tap_active_and_replacement_drop_does_not_clobber() {
        let (stream, _take_tx) = CaptureStream::synthetic(48_000, InputChannels::Mono(0));
        assert!(!stream.shared.tap_active.load(Ordering::Acquire));

        let tap1 = stream.install_analysis_tap(AnalysisTapConfig {
            guitar_channel: 0,
            voice_channel: Some(1),
        });
        assert!(stream.shared.tap_active.load(Ordering::Acquire));

        let tap2 = stream.install_analysis_tap(AnalysisTapConfig {
            guitar_channel: 0,
            voice_channel: None,
        });
        assert!(stream.shared.tap_active.load(Ordering::Acquire));

        // Dropping superseded handle must NOT clear tap_active while tap2 is live.
        drop(tap1);
        assert!(stream.shared.tap_active.load(Ordering::Acquire));

        // Dropping the active handle clears tap_active.
        drop(tap2);
        assert!(!stream.shared.tap_active.load(Ordering::Acquire));
    }

    #[test]
    fn idle_listening_frames_do_not_bleed_into_take_wav_or_dropped_frames() {
        let dir = std::env::temp_dir().join(format!("daw_pregate_bleed_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("take");

        let sr = 48_000u32;
        let rb = ringbuf::HeapRb::<f32>::new(4096);
        let (mut prod, cons) = rb.split();
        let shared = Arc::new(CaptureShared::new());
        let gate = Arc::new(AtomicU32::new(0));
        let roll_tick = Arc::new(AtomicU32::new(0));
        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (take_tx, take_rx) = crossbeam_channel::unbounded();
        let analysis_tap = Arc::new(Mutex::new(AnalysisTapSlot::default()));

        let writer_shared = Arc::clone(&shared);
        let writer_gate = Arc::clone(&gate);
        let writer_tap = Arc::clone(&analysis_tap);
        let writer = std::thread::spawn(move || {
            run_writer_with_tap(
                cons,
                writer_shared,
                2,
                InputChannels::Mono(0),
                sr,
                writer_gate,
                roll_tick,
                ctrl_rx,
                take_tx,
                writer_tap,
            )
        });

        let capture = CaptureStream {
            _stream: None,
            shared: Arc::clone(&shared),
            device_name: "synthetic-2ch".into(),
            channels: 2,
            sample_rate: sr,
            selection: InputChannels::Mono(0),
            ctrl_tx,
            take_rx,
            writer_handle: Some(writer),
            plugin: None,
            monitor_switch: Default::default(),
            monitor_input: None,
            analysis_tap,
        };

        let mut tap = capture.install_analysis_tap(AnalysisTapConfig {
            guitar_channel: 0,
            voice_channel: Some(1),
        });
        assert!(shared.tap_active.load(Ordering::Acquire));

        let mut scratch = vec![0.0f32; 2048];
        let sw = Arc::new(MonitorSwitch::default());
        let (mut monitor, _mon_in) = super::super::track_monitor::channel(sr, sw);

        // 1. IDLE_LISTENING (take_gate = 0): push 256 frames of sentinel 0.9 via process_capture_block.
        let mut idle_raw = Vec::with_capacity(256 * 2);
        for _ in 0..256 {
            idle_raw.push(0.9f32);
            idle_raw.push(-0.9f32);
        }
        process_capture_block(
            &idle_raw,
            2,
            InputChannels::Mono(0),
            &mut scratch,
            &gate,
            &shared,
            &mut prod,
            &mut monitor,
        );

        // 2. Open session + gate (take_gate = 1) while pre-gate 0.9 frames are already in the ring,
        //    then push 256 frames of 0.25 via process_capture_block.
        capture.begin_session(base);
        gate.store(1, Ordering::Release);

        let mut rec_raw = Vec::with_capacity(256 * 2);
        for _ in 0..256 {
            rec_raw.push(0.25f32);
            rec_raw.push(-0.25f32);
        }
        process_capture_block(
            &rec_raw,
            2,
            InputChannels::Mono(0),
            &mut scratch,
            &gate,
            &shared,
            &mut prod,
            &mut monitor,
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while prod.occupied_len() > 0 || tap.frames_consumed.load(Ordering::Acquire) < 512 {
            assert!(std::time::Instant::now() < deadline, "timed out draining tap");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        gate.store(2, Ordering::Release);
        capture.end_session();
        let TakeEvent::Saved(take) = capture
            .take_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("expected saved take")
        else {
            panic!("expected Saved take event");
        };

        // Tap receives ALL 512 frames: 256 of 0.9 then 256 of 0.25.
        let mut got_g = vec![0.0f32; 512];
        let mut got_v = vec![0.0f32; 512];
        assert_eq!(tap.guitar.pop_slice(&mut got_g), 512);
        assert_eq!(tap.voice.as_mut().unwrap().pop_slice(&mut got_v), 512);
        assert_eq!(&got_g[..256], &[0.9f32; 256]);
        assert_eq!(&got_g[256..], &[0.25f32; 256]);
        assert_eq!(&got_v[..256], &[-0.9f32; 256]);
        assert_eq!(&got_v[256..], &[-0.25f32; 256]);

        // WAV take receives ONLY the 256 post-gate 0.25 frames (zero 0.9 pre-gate bleed).
        let mut reader = hound::WavReader::open(&take.path).unwrap();
        let wav_samples: Vec<f32> = reader.samples::<f32>().map(Result::unwrap).collect();
        assert_eq!(wav_samples, vec![0.25f32; 256]);
        assert_eq!(take.dropped_frames, 0);

        drop(tap);
        drop(capture);
        let _ = std::fs::remove_dir_all(&dir);

        // 3. Idle ring overflow with tap_active = true and take_gate = 0 must NOT increment dropped_frames.
        let tiny_rb = ringbuf::HeapRb::<f32>::new(8); // holds 4 stereo frames
        let (mut tiny_prod, _tiny_cons) = tiny_rb.split();
        let idle_shared = CaptureShared::new();
        idle_shared.tap_active.store(true, Ordering::Release);
        let idle_gate = AtomicU32::new(0);
        let mut tiny_scratch = vec![0.0f32; 64];
        let sw2 = Arc::new(MonitorSwitch::default());
        let (mut mon2, _m2) = super::super::track_monitor::channel(sr, sw2);
        let overflow_raw = [0.5f32; 20]; // 10 stereo frames into 4-frame ring
        process_capture_block(
            &overflow_raw,
            2,
            InputChannels::Mono(0),
            &mut tiny_scratch,
            &idle_gate,
            &idle_shared,
            &mut tiny_prod,
            &mut mon2,
        );
        assert_eq!(idle_shared.frames_pushed.load(Ordering::Acquire), 4);
        assert_eq!(idle_shared.dropped_frames.load(Ordering::Acquire), 0);
    }
}
