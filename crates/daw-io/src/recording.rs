//! Shared audio-recording ownership, background take collection, and in-process
//! live guitar clock estimation.
//!
//! `RecordingController` is `Clone + Send + Sync` and shared between `Host` and
//! `daw_io::session::Service` so frontends (`daw-gpui`, `daw-tui`) and live MCP
//! clients (`daw-mcp`) drive one authoritative `RecordingSession` and remote
//! capture handle. `CaptureSlot` keeps the `!Send` `cpal::Stream` and
//! `LivePlugin` on the owner thread while delegating all control and take
//! collection through `RecordingController`.
use crate::config::UserConfig;
use crate::host::AudioInputRoute;
use crossbeam_channel::{Receiver, Sender};
use daw_core::audio::amp::AmpSettings;
use daw_core::audio::input::{
    utc_timestamp, AnalysisTapConfig, AnalysisTapHandle, CaptureRemote, CaptureShared,
    CaptureStream, InputChannels, RecordPhase, RecordingSession, TakeEvent, TRANSPORT_ROLLING,
};
use daw_core::audio::track_monitor::TrackMonitorInput;
use daw_core::jam::clock::{GrooveDensity, GrooveFeel, LiveClockEstimator};
use daw_core::musical_time::TempoPoint;
use daw_core::project::{RecordingSource, Track, TrackType};
use daw_core::sequencer::SequencerCommand;
use daw_core::session::LiveClockSnapshot;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LIVE_CLOCK_LOCK_CONFIDENCE: f32 = 0.55;

/// Prepare and install the selected recording processor at the capture rate.
pub fn set_capture_rig(
    capture: &mut CaptureStream,
    guitar: Option<&crate::config::GuitarConfig>,
) -> anyhow::Result<()> {
    let Some(guitar) = guitar else {
        capture.set_guitar(None, &[]);
        return Ok(());
    };
    if let Some(slot) = guitar.active_ampforge()? {
        return capture.set_plugin(slot);
    }
    let ir = if guitar.amp.cabinet == daw_core::audio::amp::Cabinet::Ir {
        crate::cabinet::build_ir(guitar, capture.sample_rate)?
    } else {
        Vec::new()
    };
    if let Some(path) = &guitar.nam_path {
        let bytes = crate::nam::read_capture(path)?;
        let model = daw_core::audio::nam::NamModel::load(&bytes, capture.sample_rate)
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        capture.set_nam(guitar.amp, &ir, model)?;
    } else {
        capture.set_guitar(Some(guitar.amp), &ir);
    }
    Ok(())
}

/// Build `recordings/<safe_track>-<utc_timestamp>` (relative to `base_dir` when
/// supplied) and ensure the parent directory exists.
pub fn recording_base_path(base_dir: Option<&Path>, track_id: &str) -> PathBuf {
    let safe: String = track_id
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let stamp = utc_timestamp(now);
    let dir = match base_dir {
        Some(base) if !base.as_os_str().is_empty() => base.join("recordings"),
        _ => PathBuf::from("recordings"),
    };
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("{safe}-{stamp}"))
}

/// Atomic audio-clip commit emitted by `RecordingController` (or headless tests)
/// directly into `Service::commit_recorded_take`.
#[derive(Debug, Clone)]
pub struct RecordedClipCommit {
    pub track_id: String,
    pub path: String,
    pub start_sec: f64,
    pub offset_sec: f64,
    pub len_sec: f64,
    pub silence_clip_index: Option<usize>,
}

/// Bridge from `RecordingController`'s background collector thread to
/// `daw_io::session::Service` (implemented via `Weak<Service>` to avoid cycles).
pub trait TakeCommitSink: Send + Sync {
    /// Snapshot `(bpm, tempo_changes, tracks)` for take placement & validation.
    fn timing(&self) -> (f64, Vec<TempoPoint>, Vec<Track>);
    /// Commit a finalized recorded take bypassing `resources_require_pause`.
    /// Returns the index of the newly appended `AudioClip`.
    fn commit_recorded_take(&self, commit: RecordedClipCommit) -> anyhow::Result<usize>;
}

/// Snapshot of recording state for frontends, sockets, and tests.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecordingStatus {
    pub phase: RecordPhase,
    pub armed: bool,
    pub monitoring: bool,
    pub take_active: bool,
    pub take_finishing: bool,
    pub writer_finished: bool,
    pub roll_tick: u32,
    pub pass: u32,
    pub last_clip: Option<usize>,
    pub rec_track: Option<String>,
    pub device_name: Option<String>,
    pub status: String,
}

/// Notification produced by the background collector thread when attached to a
/// `LiveSession`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingNotice {
    pub status: String,
    pub saved_clip: Option<(String, String)>,
    pub dropped_frames: u64,
}

/// Synchronous poll outcome when `RecordingController` runs standalone (without
/// an attached `LiveSession`).
#[derive(Debug, Clone, PartialEq)]
pub enum TakeOutcome {
    Rolled {
        tick: u32,
    },
    SavedClip {
        track_id: String,
        path: String,
        start_sec: f64,
        offset_sec: f64,
        len_sec: f64,
        silence_clip_index: Option<usize>,
        dropped_frames: u64,
        pass: u32,
    },
    TooShort {
        path: PathBuf,
    },
    TrackMissing {
        path: PathBuf,
    },
    Failed {
        message: String,
    },
    Finished,
}

/// Main-thread owner of the `!Send` `CaptureStream` (`cpal::Stream` +
/// `LivePlugin`). Frontends store this opaquely and route all recording state,
/// control, metering, and take collection through `RecordingController`.
#[derive(Default)]
pub struct CaptureSlot {
    stream: Option<CaptureStream>,
}

impl CaptureSlot {
    pub fn new() -> Self {
        Self { stream: None }
    }

    pub fn is_open(&self) -> bool {
        self.stream.is_some()
    }

    /// Open a routed input capture stream and register its `CaptureRemote` with
    /// `controller`. Idempotent while already open.
    pub(crate) fn arm_routed(
        &mut self,
        controller: &RecordingController,
        cfg: &UserConfig,
        recording_source: RecordingSource,
        guitar_input: Option<&AudioInputRoute>,
    ) -> anyhow::Result<(String, bool)> {
        if let Some(cs) = self.stream.as_ref() {
            let uses_guitar = controller.capture_uses_guitar(recording_source, guitar_input);
            return Ok((cs.device_name.clone(), uses_guitar));
        }

        let source = cfg
            .input_device
            .as_deref()
            .and_then(crate::host::alsa_card_id)
            .and_then(|card| crate::host::server_nodes_for_card(card).0);
        let route = AudioInputRoute::resolve(
            cfg.input_device.as_deref(),
            source.as_deref(),
            cfg.input_channels,
        );
        let mut cs = CaptureStream::open_routed_with_buffer(
            cfg.input_device.as_deref(),
            source.as_deref(),
            route.server_channels(),
            cfg.input_channels,
            Arc::clone(&controller.state.transport.take_gate),
            Arc::clone(&controller.state.transport.roll_start_tick),
            controller.state.transport.audio_buffer_frames,
        )?;
        let uses_guitar = recording_source.uses_guitar(guitar_input == Some(&route));
        if uses_guitar {
            set_capture_rig(&mut cs, Some(&cfg.guitar))?;
        }
        if let Some(name) = &cfg.input_device {
            cs.device_name = name.clone();
        }
        cs.reset_clip_latch();
        let name = cs.device_name.clone();
        let remote = cs.remote();
        self.stream = Some(cs);
        controller.attach_remote(remote, Some(route), cfg.latency_trim_ms, false);
        Ok((name, uses_guitar))
    }

    /// Open the configured/default input capture stream (TUI flow) and register
    /// its `CaptureRemote` with `controller`. Idempotent while already open.
    pub fn arm(
        &mut self,
        controller: &RecordingController,
        cfg: &UserConfig,
    ) -> anyhow::Result<String> {
        if let Some(cs) = self.stream.as_ref() {
            return Ok(cs.device_name.clone());
        }
        let cs = CaptureStream::open(
            cfg.input_device.as_deref(),
            cfg.input_channels,
            Arc::clone(&controller.state.transport.take_gate),
            Arc::clone(&controller.state.transport.roll_start_tick),
        )?;
        let name = cs.device_name.clone();
        let remote = cs.remote();
        self.stream = Some(cs);
        controller.attach_remote(remote, None, cfg.latency_trim_ms, true);
        Ok(name)
    }

    /// Stop background collection, detach remote handle, reset session state,
    /// and drop the underlying `CaptureStream` (finalizing any open take).
    pub fn disarm(&mut self, controller: &RecordingController) {
        controller.disarm();
        self.stream = None;
    }

    /// Detach and drop the underlying `CaptureStream` while keeping the last
    /// status message in `controller` (used by TUI auto-release on finish).
    pub fn release_keeping_status(&mut self, controller: &RecordingController) {
        let status = controller.status().status;
        controller.disarm();
        self.stream = None;
        controller.set_status(status);
    }

    pub fn take_monitor_input(&mut self) -> anyhow::Result<Option<TrackMonitorInput>> {
        let cs = self
            .stream
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("no audio input is open"))?;
        Ok(cs.take_monitor_input())
    }

    pub fn sync_rig(
        &mut self,
        guitar: Option<&crate::config::GuitarConfig>,
        bpm: f64,
    ) -> anyhow::Result<()> {
        if let Some(cs) = self.stream.as_mut() {
            set_capture_rig(cs, guitar)?;
            cs.pump_plugin(bpm);
        }
        Ok(())
    }

    pub fn pump_plugin(&mut self, bpm: f64) {
        if let Some(cs) = self.stream.as_mut() {
            cs.pump_plugin(bpm);
        }
    }

    /// Attach a synthetic hardware-free `CaptureStream` for frontend tests.
    pub fn attach_synthetic(&mut self, controller: &RecordingController, stream: CaptureStream) {
        let remote = stream.remote();
        self.stream = Some(stream);
        controller.attach_remote(remote, None, 0.0, false);
    }
}

struct RecordingTransport {
    cmd_tx: Sender<SequencerCommand>,
    take_gate: Arc<AtomicU32>,
    roll_start_tick: Arc<AtomicU32>,
    transport_state: Arc<AtomicU8>,
    #[allow(dead_code)]
    sample_rate: Arc<AtomicU32>,
    audio_buffer_frames: Option<u32>,
}

struct RecordingInner {
    remote: Option<CaptureRemote>,
    capture_input: Option<AudioInputRoute>,
    session: RecordingSession,
    rec_track: Option<String>,
    latency_trim_ms: f32,
    take_active: bool,
    take_finishing: bool,
    status: String,
    notices: VecDeque<RecordingNotice>,
    commit_sink: Option<Arc<dyn TakeCommitSink>>,
    collector_stop: Option<Arc<AtomicBool>>,
    collector_thread: Option<std::thread::JoinHandle<()>>,
    auto_release: bool,
    needs_release: bool,
}

struct LiveClockTracker {
    tap: AnalysisTapHandle,
    estimator: LiveClockEstimator,
    sample_rate: u32,
    next_frame: u64,
    synced_initial: bool,
    seen_dropped: u64,
    buf: Vec<f32>,
}

struct RecordingState {
    inner: Mutex<RecordingInner>,
    transport: RecordingTransport,
    live_clock: Mutex<Option<LiveClockTracker>>,
}

impl Drop for RecordingState {
    fn drop(&mut self) {
        let (stop, thread) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (inner.collector_stop.take(), inner.collector_thread.take())
        };
        if let Some(stop) = stop {
            stop.store(true, Ordering::Release);
        }
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }
}

/// Snapshot of pre-take state so `begin_take_session` can be rolled back if
/// dispatching `RecordStart` / `ScheduledRecordStart` fails.
#[derive(Debug)]
pub struct TakeRollback {
    prev_session: RecordingSession,
    prev_rec_track: Option<String>,
    prev_take_active: bool,
    prev_take_finishing: bool,
    prev_needs_release: bool,
    prev_status: String,
    sent_begin: bool,
}

/// Shared `Send + Sync` owner of `RecordingSession`, the remote capture handle,
/// background `take_rx` collector thread, and analysis-tap configuration.
#[derive(Clone)]
pub struct RecordingController {
    state: Arc<RecordingState>,
}

impl RecordingController {
    pub fn new(
        cmd_tx: Sender<SequencerCommand>,
        take_gate: Arc<AtomicU32>,
        roll_start_tick: Arc<AtomicU32>,
        transport_state: Arc<AtomicU8>,
        sample_rate: Arc<AtomicU32>,
        audio_buffer_frames: Option<u32>,
    ) -> Self {
        Self {
            state: Arc::new(RecordingState {
                inner: Mutex::new(RecordingInner {
                    remote: None,
                    capture_input: None,
                    session: RecordingSession::default(),
                    rec_track: None,
                    latency_trim_ms: 0.0,
                    take_active: false,
                    take_finishing: false,
                    status: String::new(),
                    notices: VecDeque::new(),
                    commit_sink: None,
                    collector_stop: None,
                    collector_thread: None,
                    auto_release: false,
                    needs_release: false,
                }),
                transport: RecordingTransport {
                    cmd_tx,
                    take_gate,
                    roll_start_tick,
                    transport_state,
                    sample_rate,
                    audio_buffer_frames,
                },
                live_clock: Mutex::new(None),
            }),
        }
    }

    /// Attach the `Service` commit sink (called from `LiveSession::host_service`
    /// and `LiveSession::headless_service`). If a capture remote is already
    /// attached, spawns the background collector thread immediately.
    pub fn attach_commit_sink(&self, sink: Arc<dyn TakeCommitSink>) {
        let spawn = {
            let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.commit_sink = Some(Arc::clone(&sink));
            if inner.collector_thread.is_none() {
                inner
                    .remote
                    .as_ref()
                    .map(|r| (r.take_rx.clone(), Arc::clone(&r.shared)))
            } else {
                None
            }
        };
        if let Some((take_rx, shared)) = spawn {
            self.spawn_collector(take_rx, shared, sink);
        }
    }

    pub(crate) fn attach_remote(
        &self,
        remote: CaptureRemote,
        route: Option<AudioInputRoute>,
        latency_trim_ms: f32,
        auto_release: bool,
    ) {
        let (spawn, clock_tracker) = {
            let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            let take_rx = remote.take_rx.clone();
            let shared = Arc::clone(&remote.shared);
            let guitar_channel = match remote.selection {
                InputChannels::Mono(c) | InputChannels::Stereo(c, _) => c,
            };
            let sr = remote.sample_rate.max(1);
            let tap = remote.install_analysis_tap(AnalysisTapConfig {
                guitar_channel,
                voice_channel: None,
            });
            let tracker = LiveClockTracker {
                tap,
                estimator: LiveClockEstimator::new(sr),
                sample_rate: sr,
                next_frame: 0,
                synced_initial: false,
                seen_dropped: 0,
                buf: vec![0.0; 1024],
            };
            inner.remote = Some(remote);
            inner.capture_input = route;
            inner.session.arm();
            inner.latency_trim_ms = latency_trim_ms;
            inner.needs_release = false;
            inner.auto_release = auto_release;
            let spawn = inner
                .commit_sink
                .clone()
                .map(|sink| (take_rx, shared, sink));
            (spawn, tracker)
        };
        *self
            .state
            .live_clock
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(clock_tracker);
        if let Some((take_rx, shared, sink)) = spawn {
            self.spawn_collector(take_rx, shared, sink);
        }
    }

    fn spawn_collector(
        &self,
        take_rx: Receiver<TakeEvent>,
        shared: Arc<CaptureShared>,
        sink: Arc<dyn TakeCommitSink>,
    ) {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let state = Arc::clone(&self.state);
        let handle = std::thread::spawn(move || {
            run_collector(state, take_rx, shared, sink, stop_thread);
        });
        let (old_stop, old_handle) = {
            let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            (
                inner.collector_stop.replace(stop),
                inner.collector_thread.replace(handle),
            )
        };
        if let Some(s) = old_stop {
            s.store(true, Ordering::Release);
        }
        if let Some(h) = old_handle {
            let _ = h.join();
        }
    }

    /// Stop the background collector thread without holding `inner`.
    fn stop_collector(&self) {
        let (stop, handle) = {
            let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            (inner.collector_stop.take(), inner.collector_thread.take())
        };
        if let Some(s) = stop {
            s.store(true, Ordering::Release);
        }
        if let Some(h) = handle {
            let _ = h.join();
        }
    }

    /// Detach the remote capture handle, stop background collection, and reset
    /// the recording state machine.
    pub fn disarm(&self) {
        self.stop_collector();
        *self
            .state
            .live_clock
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.remote = None;
        inner.capture_input = None;
        inner.session.disarm();
        inner.rec_track = None;
        inner.take_active = false;
        inner.take_finishing = false;
        inner.needs_release = false;
    }

    fn set_status(&self, status: String) {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status = status;
    }

    /// Begin the capture writer session (if armed) and update `RecordingSession`
    /// state before the sequencer receives `RecordStart` / `ScheduledRecordStart`.
    /// Returns a [`TakeRollback`] token to restore prior state if command send fails.
    pub fn begin_take_session(
        &self,
        track_id: &str,
        count_in_bars: u8,
        base_dir: Option<&Path>,
    ) -> TakeRollback {
        let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut sent_begin = false;
        if let Some(remote) = inner.remote.as_ref() {
            let base = recording_base_path(base_dir, track_id);
            remote.begin_session(base);
            sent_begin = true;
        }
        let rollback = TakeRollback {
            prev_session: RecordingSession {
                phase: inner.session.phase,
                roll_tick: inner.session.roll_tick,
                pass: inner.session.pass,
                last_clip: inner.session.last_clip,
            },
            prev_rec_track: inner.rec_track.clone(),
            prev_take_active: inner.take_active,
            prev_take_finishing: inner.take_finishing,
            prev_needs_release: inner.needs_release,
            prev_status: inner.status.clone(),
            sent_begin,
        };
        inner.rec_track = Some(track_id.to_owned());
        inner.session.begin();
        inner.take_active = true;
        inner.take_finishing = false;
        inner.needs_release = false;
        inner.status = if count_in_bars > 0 {
            format!("count-in: {count_in_bars} bar(s)…")
        } else {
            "recording…".into()
        };
        rollback
    }

    /// Restore recording state and stop the capture writer session after a failed
    /// `RecordStart` / `ScheduledRecordStart` dispatch.
    pub fn rollback_take_session(&self, rollback: TakeRollback) {
        let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if rollback.sent_begin {
            if let Some(remote) = inner.remote.as_ref() {
                remote.end_session();
            }
        }
        inner.session = rollback.prev_session;
        inner.rec_track = rollback.prev_rec_track;
        inner.take_active = rollback.prev_take_active;
        inner.take_finishing = rollback.prev_take_finishing;
        inner.needs_release = rollback.prev_needs_release;
        inner.status = rollback.prev_status;
    }

    /// Arm the capture writer (if open) and queue `SequencerCommand::RecordStart`.
    pub fn start_take(
        &self,
        track_id: &str,
        count_in_bars: u8,
        base_dir: Option<&Path>,
    ) -> anyhow::Result<()> {
        let rollback = self.begin_take_session(track_id, count_in_bars, base_dir);
        if self
            .state
            .transport
            .cmd_tx
            .send(SequencerCommand::RecordStart { count_in_bars })
            .is_err()
        {
            self.rollback_take_session(rollback);
            anyhow::bail!("sequencer disconnected");
        }
        Ok(())
    }

    /// Punch out: close the capture writer session and send `SequencerCommand::RecordStop`.
    /// When `release_if_no_open_take` is `true` (TUI flow), cancelling during count-in
    /// before the gate ever opened immediately flags the stream for release.
    /// Returns `true` if awaiting final take delivery.
    pub fn stop_take(&self, release_if_no_open_take: bool) -> bool {
        self.stop_take_checked(release_if_no_open_take).0
    }

    pub(crate) fn stop_take_checked(&self, release_if_no_open_take: bool) -> (bool, bool) {
        let mut should_disarm = false;
        let (awaiting_final, writer_notified) = {
            let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.take_active = false;
            let has_capture = inner.remote.is_some();
            let open_take = inner.session.phase == RecordPhase::Recording
                || self.state.transport.take_gate.load(Ordering::Acquire) % 2 == 1;
            let wait = if !has_capture {
                false
            } else if release_if_no_open_take {
                open_take
            } else {
                true
            };
            let writer_notified = inner
                .remote
                .as_ref()
                .is_some_and(CaptureRemote::end_session_checked);
            if wait {
                inner.take_finishing = true;
                inner.status = "finishing take…".into();
            } else if release_if_no_open_take {
                inner.take_finishing = false;
                inner.status = "recording cancelled".into();
                should_disarm = true;
            } else {
                inner.take_finishing = false;
                if has_capture {
                    inner.session.arm();
                } else {
                    inner.session.disarm();
                }
                inner.status = "recording stopped".into();
            }
            (wait, writer_notified)
        };
        let _ = self
            .state
            .transport
            .cmd_tx
            .send(SequencerCommand::RecordStop);
        if should_disarm {
            let status = self.status().status;
            self.disarm();
            self.set_status(status);
        }
        (awaiting_final, writer_notified)
    }

    /// Block briefly until the background collector finishes finalizing and
    /// committing the current take, returning `true` if `take_finishing` cleared.
    pub fn wait_until_take_finished(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let done = {
                let inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
                !inner.take_finishing
                    || inner.commit_sink.is_none()
                    || inner
                        .collector_thread
                        .as_ref()
                        .is_none_or(|h| h.is_finished())
            };
            if done {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Commit a finalized recorded take through the attached `Service` commit sink
    /// (used by headless integration tests and `daw-jam` qualification tests).
    pub fn commit_take_for_test(&self, commit: RecordedClipCommit) -> anyhow::Result<usize> {
        let sink = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .commit_sink
            .clone()
            .ok_or_else(|| anyhow::anyhow!("no session commit sink attached"))?;
        sink.commit_recorded_take(commit)
    }

    /// Drain buffered off-RT guitar analysis samples into `LiveClockEstimator`
    /// and return the latest live tempo/downbeat estimate (when armed) for a
    /// song in `time_signature`.
    pub fn poll_live_clock(&self, time_signature: [u8; 2]) -> Option<LiveClockSnapshot> {
        let mut guard = self
            .state
            .live_clock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tracker = guard.as_mut()?;
        tracker.estimator.set_time_signature(time_signature);
        loop {
            let n = tracker.tap.pop_aligned_frames(&mut tracker.buf, &mut []);
            let cur_consumed = tracker.tap.frames_consumed.load(Ordering::Acquire);
            let cur_dropped = tracker.tap.dropped_frames.load(Ordering::Acquire);
            sync_tap_frame_cursor(
                &tracker.tap,
                &mut tracker.next_frame,
                &mut tracker.synced_initial,
                &mut tracker.seen_dropped,
                cur_consumed,
                cur_dropped,
                n == 0,
            );
            if n == 0 {
                break;
            }
            let chunk_start = tracker.next_frame;
            tracker.next_frame = tracker.next_frame.saturating_add(n as u64);
            tracker.estimator.push_samples(&tracker.buf[..n], chunk_start);
        }
        let est = tracker.estimator.estimate();
        let locked = est.bpm.is_some() && est.confidence >= LIVE_CLOCK_LOCK_CONFIDENCE;
        let feel = match est.feel {
            GrooveFeel::Straight => "straight",
            GrooveFeel::Swung => "swing",
        };
        let density = match est.density {
            GrooveDensity::Sparse => "sparse",
            GrooveDensity::Eighths => "eighths",
            GrooveDensity::Busy => "busy",
        };
        let next_downbeat_frame = tracker
            .estimator
            .predict_next_downbeat_frame(tracker.next_frame);
        Some(LiveClockSnapshot {
            bpm: est.bpm,
            confidence: est.confidence,
            locked,
            feel: feel.to_owned(),
            density: density.to_owned(),
            next_downbeat_frame,
            sample_rate: tracker.sample_rate,
        })
    }

    /// Total frames drained by the active capture stream's writer thread, if armed.
    pub fn capture_frames_consumed(&self) -> Option<u64> {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote
            .as_ref()
            .map(|r| r.shared.frames_consumed.load(Ordering::Acquire))
    }

    /// Sample rate of the active capture stream, if armed.
    pub fn capture_sample_rate(&self) -> Option<u32> {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote
            .as_ref()
            .map(|r| r.sample_rate)
    }

    /// Snapshot current recording status without touching hardware.
    pub fn status(&self) -> RecordingStatus {
        let inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        let writer_finished = inner
            .remote
            .as_ref()
            .is_none_or(|r| !r.shared.session_active.load(Ordering::Acquire));
        RecordingStatus {
            phase: inner.session.phase,
            armed: inner.remote.is_some(),
            monitoring: inner
                .remote
                .as_ref()
                .is_some_and(CaptureRemote::is_monitoring),
            take_active: inner.take_active,
            take_finishing: inner.take_finishing,
            writer_finished,
            roll_tick: inner.session.roll_tick,
            pass: inner.session.pass,
            last_clip: inner.session.last_clip,
            rec_track: inner.rec_track.clone(),
            device_name: inner.remote.as_ref().map(|r| r.device_name.clone()),
            status: inner.status.clone(),
        }
    }

    /// Refuse a remote start that no input would capture.
    pub(crate) fn check_input_armed(&self) -> Result<(), daw_core::session::SessionError> {
        if self.is_armed() {
            return Ok(());
        }
        Err(daw_core::session::SessionError {
            code: "input_not_armed".into(),
            message: "No audio input is armed, so nothing would be recorded. Ask the musician to select the audio track and press ⏺ Rec once, then retry.".into(),
        })
    }

    pub fn is_armed(&self) -> bool {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote
            .is_some()
    }

    pub fn is_monitoring(&self) -> bool {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote
            .as_ref()
            .is_some_and(CaptureRemote::is_monitoring)
    }

    pub fn set_monitoring(&self, enabled: bool) {
        if let Some(remote) = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote
            .as_ref()
        {
            remote.set_monitoring(enabled);
        }
    }

    pub(crate) fn capture_input_overlaps(&self, route: &AudioInputRoute) -> bool {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .capture_input
            .as_ref()
            .is_some_and(|active| active.overlaps(route))
    }

    pub(crate) fn capture_uses_guitar(
        &self,
        source: RecordingSource,
        guitar_input: Option<&AudioInputRoute>,
    ) -> bool {
        let inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        source.uses_guitar(
            inner.capture_input.is_some() && inner.capture_input.as_ref() == guitar_input,
        )
    }

    pub fn set_guitar_settings(&self, settings: AmpSettings) {
        if let Some(remote) = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote
            .as_ref()
        {
            remote.set_guitar_settings(settings);
        }
    }

    pub fn set_latency_trim_ms(&self, ms: f32) {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latency_trim_ms = ms;
    }

    pub fn reset_clip_latch(&self) {
        if let Some(remote) = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote
            .as_ref()
        {
            remote.reset_clip_latch();
        }
    }

    pub fn meter(&self) -> Option<(f32, bool)> {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote
            .as_ref()
            .map(CaptureRemote::meter)
    }

    /// Drain notices published by the background collector thread. Returns
    /// `(notices, needs_release)` so a TUI owner can release its `CaptureSlot`.
    pub fn drain_notices(&self) -> (Vec<RecordingNotice>, bool) {
        let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        let release = std::mem::take(&mut inner.needs_release);
        (inner.notices.drain(..).collect(), release)
    }

    /// Check whether a background collector sink is attached.
    pub fn has_commit_sink(&self) -> bool {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .commit_sink
            .is_some()
    }

    /// Synchronous event pump for standalone frontends/tests without an attached
    /// `LiveSession`. Returns `(outcomes, needs_release)`.
    pub fn poll_standalone(
        &self,
        bpm: f64,
        tempo_changes: &[TempoPoint],
        tracks: &[Track],
        fallback_track: Option<&str>,
        auto_release: bool,
    ) -> (Vec<TakeOutcome>, bool) {
        let mut outcomes = Vec::new();
        let (writer_finished, events) = {
            let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            // Acquire completion before draining results so no event published
            // right before `session_active` clears is ever discarded.
            let writer_finished = inner
                .remote
                .as_ref()
                .is_none_or(|r| !r.shared.session_active.load(Ordering::Acquire));
            if inner.session.phase == RecordPhase::AwaitingRoll
                && self.state.transport.transport_state.load(Ordering::Acquire) == TRANSPORT_ROLLING
            {
                let tick = self.state.transport.roll_start_tick.load(Ordering::Acquire);
                inner.session.rolled(tick);
                inner.status = "recording…".into();
                outcomes.push(TakeOutcome::Rolled { tick });
            }
            let events: Vec<TakeEvent> = inner
                .remote
                .as_ref()
                .map(|r| r.take_rx.try_iter().collect())
                .unwrap_or_default();
            (writer_finished, events)
        };

        let mut needs_release = false;
        {
            let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            let trim_ms = inner.latency_trim_ms;
            for event in events {
                match event {
                    TakeEvent::Failed(err) => {
                        let msg = err.status_message();
                        inner.status = msg.clone();
                        if !inner.take_active {
                            inner.session.arm();
                        }
                        outcomes.push(TakeOutcome::Failed { message: msg });
                    }
                    TakeEvent::Saved(take) => {
                        let placement = inner.session.finish_with_timing(
                            take.start_tick,
                            bpm,
                            tempo_changes,
                            trim_ms,
                            take.duration_sec,
                        );
                        let Some((start_sec, offset_sec, len_sec)) = placement else {
                            let _ = std::fs::remove_file(&take.path);
                            inner.status = "take too short — discarded".into();
                            outcomes.push(TakeOutcome::TooShort { path: take.path });
                            continue;
                        };
                        let target = inner
                            .rec_track
                            .clone()
                            .or_else(|| fallback_track.map(str::to_owned))
                            .filter(|id| {
                                tracks
                                    .iter()
                                    .any(|t| &t.id == id && t.track_type == TrackType::Audio)
                            });
                        let Some(track_id) = target else {
                            inner.status = format!(
                                "take kept on disk (its track was removed): {}",
                                take.path.display()
                            );
                            outcomes.push(TakeOutcome::TrackMissing { path: take.path });
                            continue;
                        };
                        let path = take.path.to_string_lossy().into_owned();
                        let prev = inner.session.last_clip.take();
                        inner.session.pass += 1;
                        let pass = inner.session.pass;
                        inner.status = if take.dropped_frames > 0 {
                            format!(
                                "take saved: {path} ({} input frames dropped)",
                                take.dropped_frames
                            )
                        } else if pass > 1 {
                            format!("pass {pass} saved: {path}")
                        } else {
                            format!("take saved: {path}")
                        };
                        outcomes.push(TakeOutcome::SavedClip {
                            track_id,
                            path,
                            start_sec,
                            offset_sec,
                            len_sec,
                            silence_clip_index: prev,
                            dropped_frames: take.dropped_frames,
                            pass,
                        });
                    }
                }
            }
            if inner.take_finishing && writer_finished {
                inner.take_finishing = false;
                if auto_release {
                    needs_release = true;
                } else {
                    inner.session.arm();
                }
                outcomes.push(TakeOutcome::Finished);
            }
        }
        (outcomes, needs_release)
    }

    /// Record the index of the last clip appended by `poll_standalone` so the
    /// next loop pass silences it.
    pub fn record_last_clip(&self, index: usize) {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session
            .last_clip = Some(index);
    }

    /// Test helper: attach a `CaptureRemote` directly (for headless tests where
    /// the test holds the `CaptureStream` locally).
    pub fn attach_synthetic_remote_for_test(&self, remote: CaptureRemote) {
        self.attach_remote(remote, None, 0.0, false);
    }

    /// Test helper: advance `RecordingSession` into `AwaitingRoll` -> `Recording` at `tick`.
    pub fn begin_for_test(&self, roll_tick: Option<u32>) {
        let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.session.arm();
        inner.session.begin();
        if let Some(tick) = roll_tick {
            inner.session.rolled(tick);
        }
    }

    /// Test helper: toggle `take_active` flag directly.
    pub fn set_take_active_for_test(&self, active: bool) {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_active = active;
    }

    /// Test helper: toggle `take_finishing` flag directly.
    pub fn set_take_finishing_for_test(&self, finishing: bool) {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_finishing = finishing;
    }

    /// Test helper: set `session.phase` directly.
    pub fn set_phase_for_test(&self, phase: RecordPhase) {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session
            .phase = phase;
    }

    /// Test helper: toggle `remote.shared.session_active`.
    pub fn set_session_active_for_test(&self, active: bool) {
        if let Some(remote) = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote
            .as_ref()
        {
            remote.shared.session_active.store(active, Ordering::Release);
        }
    }

    /// Test helper: override `rec_track` and `auto_release`.
    pub fn set_track_and_auto_release_for_test(&self, track: Option<String>, auto_release: bool) {
        let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.rec_track = track;
        inner.auto_release = auto_release;
    }

    /// Test helper: access the controller's shared `take_gate` atomic.
    pub fn take_gate_for_test(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.state.transport.take_gate)
    }

    /// Test helper: access the controller's shared `roll_start_tick` atomic.
    pub fn roll_start_tick_for_test(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.state.transport.roll_start_tick)
    }
}

/// Background collector thread for `LiveSession`-backed recordings.
///
/// Lock order invariant: never hold `state.inner` while calling into `sink`
/// (`Service::session` -> `state.inner`).
fn run_collector(
    state: Arc<RecordingState>,
    take_rx: Receiver<TakeEvent>,
    shared: Arc<CaptureShared>,
    sink: Arc<dyn TakeCommitSink>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Acquire) {
        let first = match take_rx.recv_timeout(Duration::from_millis(10)) {
            Ok(ev) => Some(ev),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => None,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        };
        // Acquire completion before draining queued events.
        let writer_finished = !shared.session_active.load(Ordering::Acquire);
        {
            let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.session.phase == RecordPhase::AwaitingRoll
                && state.transport.transport_state.load(Ordering::Acquire) == TRANSPORT_ROLLING
            {
                let tick = state.transport.roll_start_tick.load(Ordering::Acquire);
                inner.session.rolled(tick);
                let status = "recording…".to_string();
                inner.status = status.clone();
                inner.notices.push_back(RecordingNotice {
                    status,
                    saved_clip: None,
                    dropped_frames: 0,
                });
            }
        }
        let mut events = Vec::new();
        if let Some(ev) = first {
            events.push(ev);
        }
        for ev in take_rx.try_iter() {
            events.push(ev);
        }
        for ev in events {
            match ev {
                TakeEvent::Failed(err) => {
                    let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
                    let status = err.status_message();
                    inner.status = status.clone();
                    if !inner.take_active {
                        inner.session.arm();
                    }
                    inner.notices.push_back(RecordingNotice {
                        status,
                        saved_clip: None,
                        dropped_frames: 0,
                    });
                }
                TakeEvent::Saved(take) => {
                    // Query timing/tracks from `Service` WITHOUT holding `inner`.
                    let (bpm, tempo_changes, tracks) = sink.timing();
                    let (placement, track_id, prev_clip) = {
                        let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
                        let trim_ms = inner.latency_trim_ms;
                        let placement = inner.session.finish_with_timing(
                            take.start_tick,
                            bpm,
                            &tempo_changes,
                            trim_ms,
                            take.duration_sec,
                        );
                        let target = inner.rec_track.clone().filter(|id| {
                            tracks
                                .iter()
                                .any(|t| &t.id == id && t.track_type == TrackType::Audio)
                        });
                        (placement, target, inner.session.last_clip)
                    };
                    let Some((start_sec, offset_sec, len_sec)) = placement else {
                        let _ = std::fs::remove_file(&take.path);
                        let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
                        let status = "take too short — discarded".to_string();
                        inner.status = status.clone();
                        inner.notices.push_back(RecordingNotice {
                            status,
                            saved_clip: None,
                            dropped_frames: take.dropped_frames,
                        });
                        continue;
                    };
                    let Some(track_id) = track_id else {
                        let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
                        let status = format!(
                            "take kept on disk (its track was removed): {}",
                            take.path.display()
                        );
                        inner.status = status.clone();
                        inner.notices.push_back(RecordingNotice {
                            status,
                            saved_clip: None,
                            dropped_frames: take.dropped_frames,
                        });
                        continue;
                    };
                    let path_str = take.path.to_string_lossy().into_owned();
                    let commit_res = sink.commit_recorded_take(RecordedClipCommit {
                        track_id: track_id.clone(),
                        path: path_str.clone(),
                        start_sec,
                        offset_sec,
                        len_sec,
                        silence_clip_index: prev_clip,
                    });
                    let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
                    match commit_res {
                        Ok(new_idx) => {
                            inner.session.last_clip = Some(new_idx);
                            inner.session.pass += 1;
                            let pass = inner.session.pass;
                            let status = if take.dropped_frames > 0 {
                                format!(
                                    "take saved: {path_str} ({} input frames dropped)",
                                    take.dropped_frames
                                )
                            } else if pass > 1 {
                                format!("pass {pass} saved: {path_str}")
                            } else {
                                format!("take saved: {path_str}")
                            };
                            inner.status = status.clone();
                            inner.notices.push_back(RecordingNotice {
                                status,
                                saved_clip: Some((track_id, path_str)),
                                dropped_frames: take.dropped_frames,
                            });
                        }
                        Err(e) => {
                            let status = format!("take kept on disk (commit failed): {e}");
                            inner.status = status.clone();
                            inner.notices.push_back(RecordingNotice {
                                status,
                                saved_clip: None,
                                dropped_frames: take.dropped_frames,
                            });
                        }
                    }
                }
            }
        }
        if writer_finished {
            let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.take_finishing {
                inner.take_finishing = false;
                if inner.auto_release {
                    inner.needs_release = true;
                } else {
                    inner.session.arm();
                }
            }
        }
    }
}

/// Synchronize the live clock tracker's `next_frame` cursor with a newly
/// attached tap's `first_frame` and snap forward after any tap overrun.
fn sync_tap_frame_cursor(
    tap: &AnalysisTapHandle,
    next_frame: &mut u64,
    synced_initial: &mut bool,
    seen_dropped: &mut u64,
    cur_consumed: u64,
    cur_dropped: u64,
    popped_zero: bool,
) {
    if !*synced_initial {
        let first = tap.first_frame.load(Ordering::Acquire);
        if first != u64::MAX {
            *next_frame = first;
            *synced_initial = true;
        }
    }
    if popped_zero && *synced_initial && cur_dropped != *seen_dropped && cur_consumed > *next_frame
    {
        *next_frame = cur_consumed;
        *seen_dropped = cur_dropped;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use daw_core::audio::input::{CaptureStream, InputChannels};

    #[test]
    fn live_clock_tracker_tracks_audio_and_resyncs_cursor() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let take_gate = Arc::new(AtomicU32::new(0));
        let roll_tick = Arc::new(AtomicU32::new(0));
        let recording = RecordingController::new(
            tx,
            Arc::clone(&take_gate),
            Arc::clone(&roll_tick),
            Arc::new(AtomicU8::new(0)),
            Arc::new(AtomicU32::new(48_000)),
            None,
        );
        assert!(recording.poll_live_clock([4, 4]).is_none());

        let (capture, mut feeder) = CaptureStream::synthetic_with_writer(
            48_000,
            2,
            InputChannels::Mono(0),
            take_gate,
            roll_tick,
        );
        recording.attach_synthetic_remote_for_test(capture.remote());

        // Feed steady 120 BPM impulses (every 24_000 frames at 48 kHz) over 4 seconds.
        let mut buf = vec![0.0f32; 48_000 * 4 * 2];
        for beat in 0..8 {
            let start = beat * 24_000;
            for k in 0..480 {
                let env = (1.0 - k as f32 / 480.0).max(0.0);
                buf[(start + k) * 2] = 0.8 * env;
            }
        }
        for chunk in buf.chunks(2048 * 2) {
            feeder.push_interleaved(chunk);
            let _ = recording.poll_live_clock([4, 4]);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut snap = recording.poll_live_clock([4, 4]);
        while snap.as_ref().is_none_or(|s| !s.locked) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            snap = recording.poll_live_clock([4, 4]);
        }
        let snap = snap.expect("live clock snapshot present while armed");
        assert_eq!(snap.sample_rate, 48_000);
        assert!(snap.locked, "expected clock lock on 120 BPM impulses, got {snap:?}");
        let bpm = snap.bpm.expect("bpm estimated");
        assert!((bpm - 120.0).abs() < 3.0, "expected ~120 BPM, got {bpm}");

        // Verify cursor resync helper after a simulated tap overrun.
        let handle = capture.remote().install_analysis_tap(AnalysisTapConfig {
            guitar_channel: 0,
            voice_channel: None,
        });
        let mut next_frame = 0u64;
        let mut synced_initial = false;
        let mut seen_dropped = 0u64;
        handle.first_frame.store(512, Ordering::Release);
        handle.frames_consumed.store(1024, Ordering::Release);
        handle.dropped_frames.store(448, Ordering::Release);
        sync_tap_frame_cursor(
            &handle,
            &mut next_frame,
            &mut synced_initial,
            &mut seen_dropped,
            1024,
            448,
            true,
        );
        assert!(synced_initial);
        assert_eq!(next_frame, 1024);
        assert_eq!(seen_dropped, 448);

        drop(handle);
        recording.disarm();
        assert!(recording.poll_live_clock([4, 4]).is_none());
        drop(capture);
    }
}
