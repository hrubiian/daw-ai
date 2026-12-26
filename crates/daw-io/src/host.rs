use crate::config::UserConfig;
use crate::midi::{connect_keylab_daw, connect_midi, connect_midi_port, MidiEvent, MidiHandle};
use crate::midi_map::MidiMap;
use crate::recording::{CaptureSlot, RecordingController};
use crossbeam_channel::{bounded, unbounded, Receiver, Sender};
use daw_core::audio::input::InputChannels;
use daw_core::audio::{AudioEvent, StripMeter};
use daw_core::project::{Project, RecordingSource};
use daw_core::sequencer::{Sequencer, SequencerCommand};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::Duration;

/// Everything a frontend needs to talk to the running engine.
///
/// `Host` owns the live `midir` connection (`_midi_handle`); keep it alive for the
/// duration of the program. The channel/`Arc` fields are cheap to clone for the
/// frontend's own bookkeeping.
pub struct Host {
    pub session: Option<crate::session::LiveSession>,
    pub engine_error: Arc<Mutex<Option<String>>>,
    pub cmd_tx: Sender<SequencerCommand>,
    pub audio_ev_tx: Sender<AudioEvent>,
    pub playback_tick: Arc<AtomicU32>,
    pub vis_buf: Arc<Mutex<daw_core::dsp::output::OutputHistory>>,
    /// Which strip index (`0..31`) or return (`VIS_TAP_REVERB`/`VIS_TAP_DELAY`) is currently tapped for FX analysis.
    pub vis_tap_target: Arc<AtomicU8>,
    /// Live stereo ring buffer for the currently tapped track or return bus.
    pub track_vis_buf: Arc<Mutex<daw_core::dsp::output::OutputHistory>>,
    pub midi_ev_rx: Receiver<MidiEvent>,
    pub midi_channel: Arc<AtomicU8>,
    pub midi_device: Option<String>,
    pub midi_map: Arc<MidiMap>,
    /// Persistent MIDI sender — the receiver (`midi_ev_rx`) remains valid across
    /// reconnects because it uses the same channel.
    midi_tx: Sender<MidiEvent>,
    _midi_handle: Option<MidiHandle>,
    keylab_daw: Option<MidiHandle>,
    /// Output sample rate populated by the audio relay thread after engine init.
    pub sample_rate: Arc<AtomicU32>,
    /// Output audio clock shared by the output callback, sequencer, and live session.
    pub audio_clock: Arc<daw_core::audio::scheduling::AudioClock>,
    /// Sequencer transport state (Stopped / CountIn / Rolling).
    pub transport_state: Arc<AtomicU8>,
    /// Playhead tick at the moment the transport last started rolling.
    pub roll_start_tick: Arc<AtomicU32>,
    /// Shared recording owner (session state, remote capture, collector, analysis tap).
    pub recording: RecordingController,
    /// Main-thread owner of the `!Send` capture stream (`cpal::Stream` + `LivePlugin`).
    capture_slot: CaptureSlot,
    /// Live instrument monitor (guitar amp + cabinet), when switched on.
    pub monitor: Option<daw_core::audio::monitor::MonitorStream>,
    guitar_input: Option<AudioInputRoute>,
    /// Per-strip meters (index = track index), replaced on every strip build.
    pub strip_meters: Arc<Mutex<Vec<Arc<StripMeter>>>>,
    /// Master-bus meter (post-limiter).
    pub master_meter: Arc<StripMeter>,
    /// Return-bus meters: [0] = reverb, [1] = delay.
    pub return_meters: [Arc<StripMeter>; 2],
    /// Metadata for each newly built CLAP instance.
    pub clap_meta_rx: Receiver<daw_core::audio::clap::ClapSlotMeta>,
    /// Live state/param snapshots pushed from native CLAP editor windows.
    pub clap_gui_update_rx: Receiver<daw_core::audio::clap::ClapGuiUpdate>,
    /// Monotonic take gate (odd = recording window open) — sequencer-owned.
    pub take_gate: Arc<AtomicU32>,
}

/// Re-export recording rig setup so existing callers keep working.
pub use crate::recording::set_capture_rig;

/// Plugin handles whose processors are on their way back from the audio
/// thread, queued per uid. A slot rebuilt under the same uid (a loaded
/// patch) has its old processor return after the new handle exists, so
/// each returning processor must be paired with its own handle, oldest
/// first — never with the live replacement.
struct Retiring<H> {
    by_uid: std::collections::HashMap<String, std::collections::VecDeque<H>>,
}

impl<H> Default for Retiring<H> {
    fn default() -> Self {
        Retiring { by_uid: Default::default() }
    }
}

impl<H> Retiring<H> {
    fn retire(&mut self, uid: &str, handle: H) {
        self.by_uid.entry(uid.to_string()).or_default().push_back(handle);
    }

    fn take(&mut self, uid: &str) -> Option<H> {
        let queue = self.by_uid.get_mut(uid)?;
        let handle = queue.pop_front();
        if queue.is_empty() {
            self.by_uid.remove(uid);
        }
        handle
    }
}

/// Identifies one immutable audio-clip preparation request so stale results
/// from superseded edits or previous documents are rejected before adoption.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ClipPrepKey {
    generation: u64,
    document_generation: u64,
    revision: u64,
}

struct ClipPrepRequest {
    key: ClipPrepKey,
    specs: Vec<(u32, String)>,
    sample_rate: u32,
}

type ClipBuffers = Vec<(u32, Arc<Vec<f32>>, Arc<Vec<f32>>)>;

struct PreparedClipSet {
    key: ClipPrepKey,
    result: Result<ClipBuffers, String>,
}

/// Asynchronous worker preparing immutable audio-clip buffers off the audio
/// relay/musical deadline. Carries `(generation, document_generation, revision)`,
/// rejects stale completions, swaps only complete all-or-nothing clip sets,
/// and withholds `AudioEvent::Applied` acknowledgements until adoption succeeds.
struct AsyncClipCoordinator {
    latest_gen: Arc<AtomicU64>,
    req_tx: Sender<ClipPrepRequest>,
    res_rx: Receiver<PreparedClipSet>,
    sample_rate: u32,
    pending_gen: Option<u64>,
    deferred_ack: Option<(u64, Option<(u64, u64)>, AudioEvent)>,
    /// The latest submitted set, to refill a reopened audio device.
    specs: Vec<(u32, String)>,
}

impl AsyncClipCoordinator {
    fn spawn(sample_rate: u32) -> Self {
        Self::spawn_with_hook(sample_rate, None)
    }

    fn spawn_with_hook(
        sample_rate: u32,
        before_decode: Option<Arc<dyn Fn(&ClipPrepKey) + Send + Sync>>,
    ) -> Self {
        let latest_gen = Arc::new(AtomicU64::new(0));
        let worker_latest = Arc::clone(&latest_gen);
        let (req_tx, req_rx) = unbounded::<ClipPrepRequest>();
        let (res_tx, res_rx) = unbounded::<PreparedClipSet>();
        thread::spawn(move || {
            while let Ok(req) = req_rx.recv() {
                if worker_latest.load(Ordering::Acquire) != req.key.generation {
                    continue;
                }
                if let Some(ref hook) = before_decode {
                    hook(&req.key);
                }
                if worker_latest.load(Ordering::Acquire) != req.key.generation {
                    continue;
                }
                let mut clip_cache = daw_core::audio::ClipBufferMap::new();
                let mut loaded = Vec::with_capacity(req.specs.len());
                let mut error = None;
                for (id, path) in &req.specs {
                    if worker_latest.load(Ordering::Acquire) != req.key.generation {
                        error = Some(String::new());
                        break;
                    }
                    match clip_cache.load(std::path::Path::new(path), req.sample_rate) {
                        Ok((l, r)) => loaded.push((*id, l, r)),
                        Err(e) => {
                            error = Some(format!("audio clip load error {path}: {e}"));
                            break;
                        }
                    }
                }
                if worker_latest.load(Ordering::Acquire) != req.key.generation {
                    continue;
                }
                let result = match error {
                    Some(msg) => Err(msg),
                    None => Ok(loaded),
                };
                if res_tx.send(PreparedClipSet { key: req.key, result }).is_err() {
                    break;
                }
            }
        });
        Self {
            latest_gen,
            req_tx,
            res_rx,
            sample_rate,
            pending_gen: None,
            deferred_ack: None,
            specs: Vec::new(),
        }
    }

    fn has_pending(&self) -> bool {
        self.pending_gen.is_some()
    }

    /// Submit a new clip set for off-deadline preparation. An empty set swaps
    /// immediately (superseding any slower in-flight load) with zero disk I/O.
    fn submit(
        &mut self,
        document_generation: u64,
        revision: u64,
        specs: Vec<(u32, String)>,
    ) -> Option<AudioEvent> {
        let gen = self.latest_gen.fetch_add(1, Ordering::AcqRel) + 1;
        // Any ack deferred for an older superseded load is now obsolete.
        self.deferred_ack = None;
        self.specs.clone_from(&specs);
        if specs.is_empty() {
            self.pending_gen = None;
            return Some(AudioEvent::SetAudioClips { clips: Vec::new() });
        }
        self.pending_gen = Some(gen);
        let _ = self.req_tx.send(ClipPrepRequest {
            key: ClipPrepKey {
                generation: gen,
                document_generation,
                revision,
            },
            specs,
            sample_rate: self.sample_rate,
        });
        None
    }

    /// Decode the current set again for a reopened device, whose mixer starts
    /// without clips. An ack still waiting for this set keeps waiting.
    fn resubmit(&mut self, document_generation: u64, revision: u64, sample_rate: u32) {
        self.sample_rate = sample_rate;
        if self.specs.is_empty() {
            return;
        }
        let waiting = self.deferred_ack.take();
        let _ = self.submit(document_generation, revision, self.specs.clone());
        self.deferred_ack = waiting.zip(self.pending_gen).map(|((_, at, ack), gen)| (gen, at, ack));
    }

    /// Hold `AudioEvent::Applied` while an async clip load is pending so the
    /// engine only acknowledges revisions whose clip resources were adopted.
    fn defer_or_forward_ack(
        &mut self,
        schedule_at: Option<(u64, u64)>,
        ack_event: AudioEvent,
    ) -> Option<AudioEvent> {
        if let Some(gen) = self.pending_gen {
            self.deferred_ack = Some((gen, schedule_at, ack_event));
            None
        } else {
            Some(ack_event)
        }
    }

    /// Drain completed worker results, rejecting stale generations or switched
    /// documents, swapping only complete sets, and releasing deferred acks only
    /// on successful adoption.
    fn drain_ready(
        &mut self,
        current_document_generation: u64,
        mut on_adopt: impl FnMut(Option<(u64, u64)>, AudioEvent),
        mut on_error: impl FnMut(String),
    ) {
        while let Ok(prepared) = self.res_rx.try_recv() {
            let latest = self.latest_gen.load(Ordering::Acquire);
            if prepared.key.generation != latest
                || self.pending_gen != Some(prepared.key.generation)
                || prepared.key.document_generation != current_document_generation
            {
                // Stale result from a superseded edit or previous document: drop cleanly.
                continue;
            }
            self.pending_gen = None;
            match prepared.result {
                Ok(clips) => {
                    on_adopt(None, AudioEvent::SetAudioClips { clips });
                    if let Some((ack_gen, sched, ack_ev)) = self.deferred_ack.take() {
                        if ack_gen == prepared.key.generation {
                            on_adopt(sched, ack_ev);
                        }
                    }
                }
                Err(err) => {
                    // Do not swap partial clips and do not acknowledge unadopted revision.
                    self.deferred_ack = None;
                    on_error(err);
                }
            }
        }
    }
}

impl Host {
    /// Boots the audio engine thread, the sequencer thread, and MIDI input, then loads
    /// `project`. `sf2_path` is the soundfont to load; if it does not exist the engine
    /// thread is replaced by a drain so the rest of the app still runs silently.
    /// Audio input is opened on demand by `arm_input` (the capture subsystem).
    pub fn start(project: &Project, sf2_path: PathBuf) -> Self {
        Self::start_with_audio_buffer(project, sf2_path, None)
    }

    /// Use the same buffer request for mixer playback and armed capture.
    pub fn start_with_audio_buffer(
        project: &Project,
        sf2_path: PathBuf,
        audio_buffer_frames: Option<u32>,
    ) -> Self {
        let engine_error = Arc::new(Mutex::new(None));
        // Visualization buffers — written by the audio callback, read by the frontend.
        let vis_buf = Arc::new(Mutex::new(daw_core::dsp::output::OutputHistory::default()));
        let vis_tap_target = Arc::new(AtomicU8::new(daw_core::audio::mixer::VIS_TAP_NONE));
        let track_vis_buf = Arc::new(Mutex::new(daw_core::dsp::output::OutputHistory::default()));

        // Sample rate — stored by the relay thread after engine init.
        let sample_rate = Arc::new(AtomicU32::new(0));
        let audio_clock = Arc::new(daw_core::audio::scheduling::AudioClock::default());

        // Mixer meters — strips replaced on each build; master lives forever.
        let strip_meters: Arc<Mutex<Vec<Arc<StripMeter>>>> = Arc::new(Mutex::new(Vec::new()));
        let master_meter = Arc::new(StripMeter::new());
        let return_meters = [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())];

        // Audio event channel. `audio_ready` fires once after engine init (Ok or Err)
        // so device-probe noise is printed before a TUI enters alternate-screen mode.
        let (audio_ev_tx, audio_ev_rx) = unbounded::<AudioEvent>();
        let (audio_ready_tx, audio_ready_rx) = bounded::<()>(1);
        // CLAP plumbing: param metadata + GUI updates to the UI; retired processors
        // back from the RT thread for main-thread teardown.
        let (clap_meta_tx, clap_meta_rx) = unbounded();
        let (clap_gui_update_tx, clap_gui_update_rx) = unbounded();
        let (clap_garbage_tx, clap_garbage_rx) = bounded(64);

        if sf2_path.exists() {
            let sf2_clone = sf2_path.clone();
            let vis_buf_audio = Arc::clone(&vis_buf);
            let tap_target_audio = Arc::clone(&vis_tap_target);
            let tap_buf_audio = Arc::clone(&track_vis_buf);
            let sample_rate_clone = Arc::clone(&sample_rate);
            let strip_meters_relay = Arc::clone(&strip_meters);
            let master_meter_engine = Arc::clone(&master_meter);
            let return_meters_engine = [Arc::clone(&return_meters[0]), Arc::clone(&return_meters[1])];
            let errors = engine_error.clone();
            let clock = audio_clock.clone();
            let clip_clock = audio_clock.clone();
            thread::spawn(move || {
                match daw_core::audio::AudioEngine::new_with_buffer(
                    &sf2_clone, Some(vis_buf_audio), Some((tap_target_audio, tap_buf_audio)),
                    master_meter_engine, return_meters_engine, clap_garbage_tx, clock, audio_buffer_frames,
                ) {
                    Ok(mut engine) => {
                        let mut out_sr = engine.sample_rate;
                        sample_rate_clone.store(out_sr, Ordering::Relaxed);
                        let _ = audio_ready_tx.send(());
                        let mut relay = ClapRelayState::default();
                        let mut clip_loader = AsyncClipCoordinator::spawn(out_sr);
                        let mut doc_gen = 1u64;
                        let mut clip_rev = 0u64;
                        let mut next_recovery = std::time::Instant::now();
                        loop {
                            // Always wake up: a stalled device stops the clock, so the
                            // sequencer goes quiet and no event would run the watchdog.
                            let wait = if relay.editor_host.has_open_editors()
                                || clip_loader.has_pending()
                            {
                                Duration::from_millis(16)
                            } else {
                                Duration::from_millis(100)
                            };
                            let first_ev = match audio_ev_rx.recv_timeout(wait) {
                                Ok(ev) => Some(ev),
                                Err(crossbeam_channel::RecvTimeoutError::Timeout) => None,
                                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                            };
                            let now = std::time::Instant::now();
                            if now >= next_recovery
                                && engine.recover_if_stalled(Duration::from_millis(750)).is_err()
                            {
                                // An unplugged device cannot reopen yet; probe it calmly.
                                next_recovery = now + Duration::from_secs(2);
                            }
                            let mut batch = Vec::new();
                            if let Some(ev) = first_ev {
                                batch.push(ev);
                            }
                            for ev in audio_ev_rx.try_iter() {
                                batch.push(ev);
                            }
                            for ev in batch {
                                // Tear down any processors the RT thread retired,
                                // each with the handle it was created with.
                                for (uid, proc_) in clap_garbage_rx.try_iter() {
                                    if let Some(mut h) = relay.retiring.take(&uid) {
                                        h.deactivate(proc_);
                                    }
                                }
                                let sched_at = match &ev {
                                    AudioEvent::Scheduled(event) => Some((event.frame, event.generation)),
                                    _ => None,
                                };
                                let ev = match ev {
                                    AudioEvent::Scheduled(event) => {
                                        engine.schedule_at = Some((event.frame, event.generation));
                                        event.event
                                    }
                                    other => { engine.schedule_at = None; other }
                                };
                                match ev {
                                    AudioEvent::LoadStrips { specs } => {
                                        *errors.lock().unwrap() = None;
                                        doc_gen = doc_gen.wrapping_add(1);
                                        let (strips, meters, failures) = daw_core::audio::mixer::build_strips_report(
                                            &specs, &sf2_clone, out_sr,
                                        );
                                        if !failures.is_empty() { *errors.lock().unwrap() = Some(failures.join("; ")); }
                                        if let Ok(mut m) = strip_meters_relay.lock() {
                                            *m = meters;
                                        }
                                        engine.set_recovery_specs(specs);
                                        engine.send(AudioEvent::SetStrips { strips });
                                    }
                                    AudioEvent::LoadAudioClips { specs } => {
                                        clip_rev = clip_rev.wrapping_add(1);
                                        if let Some(immediate) = clip_loader.submit(doc_gen, clip_rev, specs) {
                                            engine.schedule_at = None;
                                            engine.send(immediate);
                                        }
                                    }
                                    AudioEvent::Applied { revision, ack } => {
                                        if let Some(ready_ack) = clip_loader.defer_or_forward_ack(
                                            sched_at,
                                            AudioEvent::Applied { revision, ack },
                                        ) {
                                            engine.send(ready_ack);
                                        }
                                    }
                                    AudioEvent::LoadClapInstances { specs } => {
                                        relay.load_instances(
                                            specs,
                                            out_sr,
                                            &mut engine,
                                            &errors,
                                            &clap_meta_tx,
                                        );
                                    }
                                    AudioEvent::OpenClapEditor { uid, reply } => {
                                        let _ = reply.send(relay.open_editor(&uid));
                                    }
                                    AudioEvent::CloseClapEditor { uid } => {
                                        relay.close_editor(&uid, &clap_gui_update_tx);
                                    }
                                    AudioEvent::CollectClapState { reply } => {
                                        let blobs = relay
                                            .handles
                                            .iter_mut()
                                            .filter_map(|(uid, h)| h.collect_state().map(|b| (uid.clone(), b)))
                                            .collect();
                                        let _ = reply.send(blobs);
                                    }
                                    other => engine.send(other),
                                }
                            }
                            // Recovery can also happen inside `engine.send`, so check after
                            // the batch. The new mixer has no clips or plugins yet.
                            if engine.take_recovered() {
                                engine.schedule_at = None;
                                out_sr = engine.sample_rate;
                                sample_rate_clone.store(out_sr, Ordering::Relaxed);
                                clip_rev = clip_rev.wrapping_add(1);
                                clip_loader.resubmit(doc_gen, clip_rev, out_sr);
                                relay.reload_all(out_sr, &mut engine, &errors, &clap_meta_tx, &clap_gui_update_tx);
                            }
                            clip_loader.drain_ready(
                                doc_gen,
                                |sched, ev| {
                                    let clips = matches!(ev, AudioEvent::SetAudioClips { .. });
                                    engine.schedule_at = sched;
                                    engine.send(ev);
                                    if clips {
                                        clip_clock.clip_sets.fetch_add(1, Ordering::AcqRel);
                                    }
                                },
                                |err| {
                                    *errors.lock().unwrap() = Some(err);
                                },
                            );
                            for (uid, proc_) in clap_garbage_rx.try_iter() {
                                if let Some(mut h) = relay.retiring.take(&uid) {
                                    h.deactivate(proc_);
                                }
                            }
                            relay.pump_and_sync(&clap_gui_update_tx);
                        }
                        relay.editor_host.close_all(&mut relay.handles);
                    }
                    Err(e) => {
                        *errors.lock().unwrap() = Some(format!("audio engine init failed: {e}"));
                        eprintln!("audio engine init failed: {e}");
                        let _ = audio_ready_tx.send(());
                        while audio_ev_rx.recv().is_ok() {}
                    }
                }
            });
        } else {
            *engine_error.lock().unwrap() = Some(format!("soundfont missing: {}", sf2_path.display()));
            // No soundfont → no audio engine. This is the silent-Play trap when
            // launched from a desktop icon with the wrong working directory.
            eprintln!(
                "warning: soundfont not found at {} (cwd: {}); audio engine disabled — \
                 playback will be silent. Run from the repo root or set the launcher's Path=.",
                sf2_path.display(),
                std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_else(|_| "?".into()),
            );
            thread::spawn(move || while audio_ev_rx.recv().is_ok() {});
            let _ = audio_ready_tx.send(());
        }

        // Sequencer.
        let (cmd_tx, cmd_rx) = unbounded::<SequencerCommand>();
        let mut seq = Sequencer::new(cmd_rx, audio_ev_tx.clone());
        seq.audio_clock = Some(Arc::clone(&audio_clock));
        let playback_tick: Arc<AtomicU32> = Arc::clone(&seq.playback_tick);
        let transport_state = Arc::clone(&seq.transport_state);
        let take_gate = Arc::clone(&seq.take_gate);
        let roll_start_tick = Arc::clone(&seq.roll_start_tick);
        thread::spawn(move || seq.run());
        let _ = cmd_tx.try_send(SequencerCommand::LoadProject(project.clone()));

        // MIDI map + input. The audio sender goes straight into the midir callback for
        // zero-latency note playback.
        let midi_map = Arc::new(MidiMap::load_or_create());
        let midi_channel = Arc::new(AtomicU8::new(0));
        let (midi_ev_rx, midi_tx, midi_handle, midi_device) = connect_midi(
            audio_ev_tx.clone(),
            Arc::clone(&midi_channel),
            Arc::clone(&midi_map),
        );

        // Wait for audio init (5s safety timeout) so device-probe noise prints first.
        let _ = audio_ready_rx.recv_timeout(Duration::from_secs(5));

        let recording = RecordingController::new(
            cmd_tx.clone(),
            Arc::clone(&take_gate),
            Arc::clone(&roll_start_tick),
            Arc::clone(&transport_state),
            Arc::clone(&sample_rate),
            audio_buffer_frames,
        );

        Host {
            session: None,
            engine_error,
            cmd_tx,
            audio_ev_tx,
            playback_tick,
            vis_buf,
            vis_tap_target,
            track_vis_buf,
            midi_ev_rx,
            midi_channel,
            midi_device,
            midi_map,
            midi_tx,
            _midi_handle: midi_handle,
            keylab_daw: None,
            sample_rate,
            audio_clock,
            transport_state,
            roll_start_tick,
            recording,
            capture_slot: CaptureSlot::new(),
            monitor: None,
            guitar_input: None,
            strip_meters,
            master_meter,
            return_meters,
            clap_meta_rx,
            clap_gui_update_rx,
            take_gate,
        }
    }

    /// Open a native graphical editor window for live CLAP slot `uid`.
    pub fn open_clap_editor(&self, uid: &str, timeout: Duration) -> Result<(), String> {
        let (tx, rx) = bounded(1);
        self.audio_ev_tx
            .try_send(AudioEvent::OpenClapEditor {
                uid: uid.to_string(),
                reply: tx,
            })
            .map_err(|_| "audio engine is disconnected".to_string())?;
        rx.recv_timeout(timeout)
            .unwrap_or_else(|_| Err("timed out opening plugin editor".to_string()))
    }

    /// Close the native editor window for CLAP slot `uid`, if open.
    pub fn close_clap_editor(&self, uid: &str) {
        let _ = self.audio_ev_tx.try_send(AudioEvent::CloseClapEditor {
            uid: uid.to_string(),
        });
    }

    /// Round-trip state collection from live CLAP instances (relay thread).
    /// Returns whatever arrived before `timeout` (empty on timeout/no engine).
    pub fn collect_clap_state(&self, timeout: std::time::Duration) -> Vec<(String, Vec<u8>)> {
        let (tx, rx) = bounded(1);
        let _ = self.audio_ev_tx.try_send(AudioEvent::CollectClapState { reply: tx });
        rx.recv_timeout(timeout).unwrap_or_default()
    }

    /// Open the input capture stream per `cfg` (idempotent while armed).
    /// Returns `(device_name, uses_guitar)`.
    pub fn arm_input(&mut self, cfg: &UserConfig, recording_source: RecordingSource) -> anyhow::Result<(String, bool)> {
        self.capture_slot
            .arm_routed(&self.recording, cfg, recording_source, self.guitar_input.as_ref())
    }

    pub fn sync_capture_rig(
        &mut self,
        guitar: Option<&crate::config::GuitarConfig>,
        bpm: f64,
    ) -> anyhow::Result<()> {
        self.capture_slot.sync_rig(guitar, bpm)
    }

    pub fn pump_capture_plugin(&mut self, bpm: f64) {
        self.capture_slot.pump_plugin(bpm);
    }

    /// Attach a synthetic hardware-free `CaptureStream` for frontend tests.
    pub fn attach_synthetic_capture(&mut self, stream: daw_core::audio::input::CaptureStream) {
        self.capture_slot.attach_synthetic(&self.recording, stream);
    }

    pub fn capture_uses_guitar(&self, source: RecordingSource) -> bool {
        self.recording
            .capture_uses_guitar(source, self.guitar_input.as_ref())
    }

    /// Start (or restart with new device settings) the low-latency guitar
    /// monitor: input channel → amp → cabinet → output.
    pub fn start_monitor(&mut self, cfg: &UserConfig, bpm: f64) -> anyhow::Result<&daw_core::audio::monitor::MonitorStream> {
        use daw_core::audio::monitor::{MonitorConfig, MonitorStream};
        let input = cfg.guitar_input();
        // With a sound server running, route through it to the interface the
        // musician picked (it already holds the card for the song's playback,
        // so the card cannot be opened directly). Without one, open devices by name.
        let card = input.device.as_deref().and_then(alsa_card_id);
        let (source, sink) = card.map(server_nodes_for_card).unwrap_or((None, None));
        let route = AudioInputRoute::resolve(input.device.as_deref(), source.as_deref(), InputChannels::Mono(input.channel));
        if self.recording.is_monitoring() {
            anyhow::ensure!(
                !self.recording.capture_input_overlaps(&route),
                "this channel is already playing through an audio track's Monitor. Choose a different guitar input or turn that track monitor off"
            );
        }
        let slot = cfg.guitar.active_ampforge()?;
        let capture = if slot.is_none() {
            cfg.guitar.nam_path.as_deref().map(crate::nam::read_capture).transpose()?
        } else {
            None
        };
        self.stop_monitor(); // release the devices before reopening them
        let mc = MonitorConfig {
            input_device: input.device.clone(),
            input_channel: input.channel,
            source_channels: route.server_channels(),
            output_device: if cfg.guitar.output_same_as_input { input.device } else { None },
            buffer_frames: cfg.guitar.buffer_frames,
            server_sink: if cfg.guitar.output_same_as_input { sink } else { None },
            server_source: source,
        };
        let stream = if let Some(slot) = slot {
            MonitorStream::open_plugin(&mc, slot, bpm)?
        } else if let Some(capture) = capture.as_deref() {
            MonitorStream::open_nam(&mc, cfg.guitar.amp, capture)?
        } else { MonitorStream::open(&mc, cfg.guitar.amp, None)? };
        if !cfg.guitar.ampforge_enabled && (cfg.guitar.ir_path.is_some() || cfg.guitar.cabinet.secondary_ir_path.is_some()) {
            // A missing or unreadable IR leaves the built-in cabinet in use.
            if let Ok(ir) = crate::cabinet::build_ir(&cfg.guitar, stream.sample_rate()) { stream.set_ir(ir); }
        }
        self.monitor = Some(stream);
        self.guitar_input = Some(route);
        Ok(self.monitor.as_ref().expect("just set"))
    }

    pub fn stop_monitor(&mut self) {
        self.monitor = None;
        self.guitar_input = None;
    }

    /// Close the capture stream (finalizes any open take via Drop).
    pub fn disarm_input(&mut self) {
        self.capture_slot.disarm(&self.recording);
    }

    /// Send the armed capture to the audio track's mixer path without changing
    /// which frames or effects the recorder writes to disk.
    pub fn enable_track_monitor(&mut self, track_id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(self.sample_rate.load(Ordering::Acquire) != 0, "audio output is unavailable");
        if let Some(guitar) = &self.guitar_input {
            anyhow::ensure!(
                !self.recording.capture_input_overlaps(guitar),
                "this channel is already playing through the guitar amp. Choose a different input on the track or turn guitar monitoring off"
            );
        }
        if let Some(input) = self.capture_slot.take_monitor_input()? {
            self.audio_ev_tx.send(AudioEvent::SetTrackMonitor {
                track_id: track_id.to_owned(),
                input: Box::new(input),
            }).map_err(|_| anyhow::anyhow!("audio engine is disconnected"))?;
        }
        self.recording.set_monitoring(true);
        Ok(())
    }

    pub fn disable_track_monitor(&self) {
        self.recording.set_monitoring(false);
    }

    /// Switch the live MIDI input to port `idx`. Returns `false` if it can't connect.
    pub fn set_midi_port(&mut self, idx: usize) -> bool {
        match connect_midi_port(
            idx,
            self.audio_ev_tx.clone(),
            self.midi_tx.clone(),
            Arc::clone(&self.midi_channel),
            Arc::clone(&self.midi_map),
        ) {
            Some((handle, name)) => {
                self._midi_handle = Some(handle);
                self.midi_device = Some(name);
                self.keylab_daw = None;
                true
            }
            None => false,
        }
    }

    pub fn enable_keylab_controls(&mut self) {
        if self.keylab_daw.is_none() {
            self.keylab_daw = self.midi_device.as_deref()
                .and_then(|name| connect_keylab_daw(name, self.midi_tx.clone()));
        }
    }

    pub fn keylab_controls_connected(&self) -> bool {
        self.keylab_daw.is_some()
    }
}

/// Recognize the physical input shared by ALSA aliases and the sound server.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AudioInputRoute {
    device: AudioInputDevice,
    channels: InputChannels,
}

#[derive(Debug, PartialEq, Eq)]
enum AudioInputDevice {
    Server(String),
    Alsa(String),
}

impl AudioInputRoute {
    pub(crate) fn resolve(device: Option<&str>, server_node: Option<&str>, channels: InputChannels) -> Self {
        let device = if let Some(node) = server_node {
            AudioInputDevice::Server(node.into())
        } else if matches!(device, None | Some("default" | "pipewire" | "pulse")) {
            std::env::var("PULSE_SOURCE").ok().filter(|name| !name.is_empty())
                .or_else(|| pactl(&["get-default-source"]).map(|name| name.trim().to_owned()).filter(|name| !name.is_empty()))
                .map_or_else(|| AudioInputDevice::Alsa("default".into()), AudioInputDevice::Server)
        } else {
            let name = device.unwrap_or("default");
            AudioInputDevice::Alsa(alsa_card_id(name).unwrap_or(name).into())
        };
        Self { device, channels }
    }

    pub(crate) fn overlaps(&self, other: &Self) -> bool {
        fn selected(channels: InputChannels) -> [u16; 2] {
            match channels {
                InputChannels::Mono(channel) => [channel, channel],
                InputChannels::Stereo(left, right) => [left, right],
            }
        }
        self.device == other.device
            && selected(self.channels).into_iter().any(|channel| selected(other.channels).contains(&channel))
    }

    pub(crate) fn server_channels(&self) -> Option<u16> {
        let AudioInputDevice::Server(source) = &self.device else { return None };
        source_channels(&pactl(&["list", "short", "sources"])?, source)
    }
}

fn pactl(args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("pactl").args(args).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn source_channels(listing: &str, source: &str) -> Option<u16> {
    listing.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.nth(1)? != source { return None; }
        channel_count(fields)
    })
}

fn channel_count<'a>(mut spec: impl Iterator<Item = &'a str>) -> Option<u16> {
    spec.find_map(|field| field.strip_suffix("ch")?.parse::<u16>().ok()).filter(|&count| count > 0)
}

/// Keep the saved ALSA route names while showing the interface names and
/// channel counts that are actually available through the sound server.
pub fn list_input_devices() -> Vec<daw_core::audio::input::InputDeviceInfo> {
    use daw_core::audio::input::InputDeviceInfo;

    #[derive(serde::Deserialize)]
    struct Source {
        name: String,
        description: String,
        sample_specification: String,
        properties: std::collections::HashMap<String, String>,
    }

    let mut devices = daw_core::audio::input::list_input_devices();
    let Some(sources) = pactl(&["--format=json", "list", "sources"])
        .and_then(|json| serde_json::from_str::<Vec<Source>>(&json).ok()) else { return devices };
    let default_source = pactl(&["get-default-source"]);
    for source in sources {
        let Some(channels) = channel_count(source.sample_specification.split_whitespace()) else { continue };
        if default_source.as_deref().is_some_and(|name| name.trim() == source.name) {
            for device in devices.iter_mut().filter(|d| matches!(d.name.as_str(), "default" | "pipewire" | "pulse")) {
                device.channels = channels;
            }
        }
        let Some(card) = source.properties.get("alsa.id").filter(|_| !source.name.ends_with(".monitor")) else { continue };
        let mut aliases = devices.iter_mut().filter(|d| alsa_card_id(&d.name) == Some(card.as_str())).peekable();
        if aliases.peek().is_some() {
            for device in aliases {
                device.label = format!("{} ({})", source.description, device.name);
                device.channels = channels;
            }
        } else {
            let sample_rate = source.sample_specification.split_whitespace()
                .find_map(|field| field.strip_suffix("Hz")?.parse().ok()).unwrap_or(48_000);
            devices.push(InputDeviceInfo {
                name: format!("hw:CARD={card},DEV=0"),
                label: source.description,
                channels,
                sample_rate,
            });
        }
    }
    devices
}

/// ALSA card id from a device name such as `iec958:CARD=U192k,DEV=0` or
/// `hw:CARD=U192k,DEV=0` (`U192k`).
pub fn alsa_card_id(device: &str) -> Option<&str> {
    let rest = &device[device.find("CARD=")? + 5..];
    let id = rest.split([',', ' ']).next().unwrap_or(rest);
    (!id.is_empty()).then_some(id)
}

/// Sound-server node names (capture source, playback sink) for an ALSA card,
/// read from `pactl`. `(None, None)` when no PulseAudio-compatible server
/// answers or the card is not known to it.
pub fn server_nodes_for_card(card: &str) -> (Option<String>, Option<String>) {
    let list = |kind: &str| pactl(&["list", kind]).and_then(|text| node_for_card(&text, card));
    (list("sources"), list("sinks"))
}

/// First non-monitor node in `pactl list sources|sinks` output whose
/// `alsa.id` is `card`.
fn node_for_card(listing: &str, card: &str) -> Option<String> {
    let mut name: Option<&str> = None;
    for line in listing.lines() {
        let line = line.trim();
        if let Some(n) = line.strip_prefix("Name: ") { name = Some(n); }
        else if let Some(id) = line.strip_prefix("alsa.id = ") {
            if id.trim_matches('"') == card {
                if let Some(n) = name.filter(|n| !n.ends_with(".monitor")) { return Some(n.to_string()); }
            }
        }
    }
    None
}

/// Read a cabinet impulse response and fit it to the monitor's sample rate.
pub fn load_cabinet_ir(path: &std::path::Path, sample_rate: u32) -> anyhow::Result<Vec<f32>> {
    let (left, _) = daw_core::audio::load_wav_stereo(path, sample_rate)?;
    let ir = daw_core::audio::amp::prepare_ir(&left, sample_rate, sample_rate);
    anyhow::ensure!(!ir.is_empty(), "{} is silent", path.display());
    Ok(ir)
}

const CLAP_DIRTY_SETTLE: Duration = Duration::from_millis(250);
const CLAP_DRAG_MAX_INTERVAL: Duration = Duration::from_millis(1000);
const CLAP_IDLE_PERIODIC: Duration = Duration::from_millis(1500);
const CLAP_CLOSE_ECHO_GRACE: Duration = Duration::from_millis(500);
const CLAP_KNOWN_DIGEST_CAP: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DigestDecision {
    Match,
    InFlightEcho,
    Stale,
}

#[derive(Default)]
struct ClapSyncTracker {
    known_digests: std::collections::VecDeque<Option<u64>>,
    dirty_since: Option<std::time::Instant>,
    last_dirty: Option<std::time::Instant>,
    last_sync: Option<std::time::Instant>,
    closed_at: Option<std::time::Instant>,
}

impl ClapSyncTracker {
    fn with_initial_digest(digest: Option<u64>) -> Self {
        let mut known_digests = std::collections::VecDeque::with_capacity(8);
        known_digests.push_back(digest);
        Self {
            known_digests,
            ..Default::default()
        }
    }

    fn record_dirty(&mut self, now: std::time::Instant) {
        self.last_dirty = Some(now);
        self.dirty_since.get_or_insert(now);
    }

    fn should_sync(
        &self,
        now: std::time::Instant,
        editor_open: bool,
        in_gesture: bool,
        just_closed: bool,
    ) -> bool {
        if just_closed {
            return true;
        }
        if let Some(started) = self.dirty_since {
            let settled = !in_gesture
                && self
                    .last_dirty
                    .is_some_and(|t| now.duration_since(t) >= CLAP_DIRTY_SETTLE);
            let drag_anchor = self.last_sync.map_or(started, |s| s.max(started));
            let drag_tick = now.duration_since(drag_anchor) >= CLAP_DRAG_MAX_INTERVAL;
            return settled || drag_tick;
        }
        editor_open
            && !in_gesture
            && self
                .last_sync
                .is_none_or(|t| now.duration_since(t) >= CLAP_IDLE_PERIODIC)
    }

    fn record_sync(&mut self, now: std::time::Instant, digest: Option<u64>) {
        self.dirty_since = None;
        self.last_dirty = None;
        self.last_sync = Some(now);
        if self.known_digests.back().copied() != Some(digest) {
            if self.known_digests.len() >= CLAP_KNOWN_DIGEST_CAP {
                self.known_digests.pop_front();
            }
            self.known_digests.push_back(digest);
        }
    }

    fn mark_opened(&mut self, current_digest: Option<u64>) {
        self.closed_at = None;
        if self.known_digests.is_empty() {
            self.known_digests.push_back(current_digest);
        }
    }

    fn mark_closed(&mut self, now: std::time::Instant) {
        self.closed_at = Some(now);
    }

    fn in_close_grace(&self, now: std::time::Instant) -> bool {
        self.closed_at
            .is_some_and(|t| now.duration_since(t) <= CLAP_CLOSE_ECHO_GRACE)
    }

    /// Classify an incoming `LoadClapInstances` state digest against the live slot.
    /// In-flight state echoes emitted from the plugin's own GUI are ignored while
    /// the editor is open (or within close grace), preventing mid-drag teardowns
    /// without blocking external preset loads or Undo past acknowledged states.
    fn classify_desired_digest(
        &mut self,
        current_digest: Option<u64>,
        desired_digest: Option<u64>,
        editor_open: bool,
        now: std::time::Instant,
    ) -> DigestDecision {
        if desired_digest == current_digest {
            if !editor_open {
                self.closed_at = None;
            }
            self.known_digests.clear();
            self.known_digests.push_back(current_digest);
            return DigestDecision::Match;
        }
        let echo_window = editor_open || self.in_close_grace(now);
        if echo_window {
            if let Some(idx) = self.known_digests.iter().position(|d| *d == desired_digest) {
                self.known_digests.drain(..idx);
                return DigestDecision::InFlightEcho;
            }
        } else {
            self.closed_at = None;
            self.known_digests.clear();
            self.known_digests.push_back(current_digest);
        }
        DigestDecision::Stale
    }
}

#[derive(Default)]
struct ClapRelayState {
    handles: std::collections::HashMap<String, daw_core::audio::clap::ClapHandle>,
    fps: std::collections::HashMap<String, daw_core::audio::clap::SlotFingerprint>,
    params: std::collections::HashMap<String, Vec<(u32, f64)>>,
    trackers: std::collections::HashMap<String, ClapSyncTracker>,
    retiring: Retiring<daw_core::audio::clap::ClapHandle>,
    editor_host: crate::clap_window::ClapEditorHost,
    /// The latest requested slots, to refill a reopened audio device.
    specs: Vec<daw_core::audio::clap::ClapSlotSpec>,
}

impl ClapRelayState {
    fn open_editor(&mut self, uid: &str) -> Result<(), String> {
        let Some(handle) = self.handles.get_mut(uid) else {
            return Err(format!("plugin {uid} is not loaded yet"));
        };
        let res = self.editor_host.open(uid, handle);
        if res.is_ok() {
            let current_digest = self.fps.get(uid).and_then(|fp| fp.state_digest);
            self.trackers
                .entry(uid.to_string())
                .or_insert_with(|| ClapSyncTracker::with_initial_digest(current_digest))
                .mark_opened(current_digest);
        }
        res
    }

    fn close_editor(
        &mut self,
        uid: &str,
        clap_gui_update_tx: &Sender<daw_core::audio::clap::ClapGuiUpdate>,
    ) {
        self.sync_slot(uid, clap_gui_update_tx);
        if let Some(handle) = self.handles.get_mut(uid) {
            self.editor_host.close(uid, handle);
        }
        if let Some(tracker) = self.trackers.get_mut(uid) {
            tracker.mark_closed(std::time::Instant::now());
        }
    }

    /// Build every plugin again after the audio device was reopened: their
    /// processors were dropped together with the old stream's mixer.
    fn reload_all(
        &mut self,
        out_sr: u32,
        engine: &mut daw_core::audio::AudioEngine,
        errors: &Arc<Mutex<Option<String>>>,
        clap_meta_tx: &Sender<daw_core::audio::clap::ClapSlotMeta>,
        clap_gui_update_tx: &Sender<daw_core::audio::clap::ClapGuiUpdate>,
    ) {
        // Keep unsaved changes from open editors. Other plugins match the song, and
        // syncing them would write every parameter into it as an edit.
        let edited: Vec<String> = self.handles.keys().filter(|uid| self.editor_host.is_open(uid)).cloned().collect();
        for uid in edited {
            self.sync_slot(&uid, clap_gui_update_tx);
        }
        self.editor_host.close_all(&mut self.handles);
        self.handles.clear();
        self.retiring = Retiring::default();
        self.fps.clear();
        self.params.clear();
        self.trackers.clear();
        let specs = std::mem::take(&mut self.specs);
        if !specs.is_empty() {
            self.load_instances(specs, out_sr, engine, errors, clap_meta_tx);
        }
    }

    fn load_instances(
        &mut self,
        specs: Vec<daw_core::audio::clap::ClapSlotSpec>,
        out_sr: u32,
        engine: &mut daw_core::audio::AudioEngine,
        errors: &Arc<Mutex<Option<String>>>,
        clap_meta_tx: &Sender<daw_core::audio::clap::ClapSlotMeta>,
    ) {
        {
            let mut error = errors.lock().unwrap();
            if error.as_deref().is_some_and(|message| message.starts_with("plugin ")) {
                *error = None;
            }
        }
        self.specs.clone_from(&specs);
        let now = std::time::Instant::now();
        let desired: std::collections::HashMap<String, daw_core::audio::clap::SlotFingerprint> = specs
            .iter()
            .map(|sp| (sp.uid.clone(), daw_core::audio::clap::slot_fingerprint(sp)))
            .collect();
        let mut stale = Vec::new();
        let mut echoed_uids = std::collections::HashSet::new();
        for (uid, fp) in &self.fps {
            match desired.get(uid) {
                None => stale.push(uid.clone()),
                Some(desired_fp) if desired_fp.path != fp.path || desired_fp.id != fp.id => {
                    stale.push(uid.clone());
                }
                Some(desired_fp) => {
                    let editor_open = self.editor_host.is_open(uid);
                    let tracker = self
                        .trackers
                        .entry(uid.clone())
                        .or_insert_with(|| ClapSyncTracker::with_initial_digest(fp.state_digest));
                    match tracker.classify_desired_digest(
                        fp.state_digest,
                        desired_fp.state_digest,
                        editor_open,
                        now,
                    ) {
                        DigestDecision::Match => {}
                        DigestDecision::InFlightEcho => {
                            echoed_uids.insert(uid.clone());
                        }
                        DigestDecision::Stale => {
                            stale.push(uid.clone());
                        }
                    }
                }
            }
        }
        for uid in stale {
            self.fps.remove(&uid);
            self.trackers.remove(&uid);
            if let Some(mut h) = self.handles.remove(&uid) {
                self.editor_host.close(&uid, &mut h);
                self.retiring.retire(&uid, h);
            }
            self.params.remove(&uid);
            engine.send(AudioEvent::RemoveClapInstance { uid });
        }
        for spec in specs {
            if self.fps.contains_key(&spec.uid) {
                if echoed_uids.contains(&spec.uid) {
                    continue;
                }
                let mut next_params = spec.params.clone();
                next_params.sort_unstable_by_key(|(id, _)| *id);
                let previous = self.params.get(&spec.uid).map(Vec::as_slice).unwrap_or(&[]);
                if let Some(handle) = self.handles.get(&spec.uid) {
                    for (param_id, value) in daw_core::audio::clap::parameter_updates(
                        previous,
                        &next_params,
                        &handle.param_infos,
                    ) {
                        engine.send(AudioEvent::SetClapParam {
                            uid: spec.uid.clone(),
                            param_id,
                            value,
                        });
                    }
                }
                self.params.insert(spec.uid.clone(), next_params);
                continue;
            }
            match daw_core::audio::clap::ClapInstance::from_live_spec(&spec, out_sr) {
                Ok(mut inst) => {
                    let processor = inst.processor.take().unwrap();
                    let has_editor = inst.handle.has_editor();
                    let _ = clap_meta_tx.try_send(daw_core::audio::clap::ClapSlotMeta {
                        uid: spec.uid.clone(),
                        name: inst.handle.name.clone(),
                        params: inst.handle.param_infos.clone(),
                        has_editor,
                    });
                    let mut initial_params = spec.params.clone();
                    initial_params.sort_unstable_by_key(|(id, _)| *id);
                    let fp = daw_core::audio::clap::slot_fingerprint(&spec);
                    self.trackers.insert(
                        spec.uid.clone(),
                        ClapSyncTracker::with_initial_digest(fp.state_digest),
                    );
                    self.params.insert(spec.uid.clone(), initial_params);
                    self.fps.insert(spec.uid.clone(), fp);
                    self.handles.insert(spec.uid.clone(), inst.handle);
                    engine.send(AudioEvent::AddClapInstance { uid: spec.uid, processor });
                }
                Err(e) => {
                    *errors.lock().unwrap() = Some(format!("plugin {}: {e}", spec.uid));
                }
            }
        }
    }

    fn pump_and_sync(&mut self, clap_gui_update_tx: &Sender<daw_core::audio::clap::ClapGuiUpdate>) {
        let closed_uids = self.editor_host.poll(&mut self.handles);
        let now = std::time::Instant::now();
        let uids: Vec<String> = self.handles.keys().cloned().collect();
        for uid in uids {
            let (dirty, open, in_gesture) = {
                let Some(handle) = self.handles.get_mut(&uid) else { continue };
                (handle.pump(), handle.is_editor_open(), handle.in_param_gesture())
            };
            let current_digest = self.fps.get(&uid).and_then(|fp| fp.state_digest);
            let tracker = self
                .trackers
                .entry(uid.clone())
                .or_insert_with(|| ClapSyncTracker::with_initial_digest(current_digest));
            if dirty {
                tracker.record_dirty(now);
            }
            let just_closed = closed_uids.contains(&uid);
            if tracker.should_sync(now, open, in_gesture, just_closed) {
                self.sync_slot(&uid, clap_gui_update_tx);
            }
            if just_closed {
                if let Some(tracker) = self.trackers.get_mut(&uid) {
                    tracker.mark_closed(now);
                }
            }
        }
    }

    fn sync_slot(
        &mut self,
        uid: &str,
        clap_gui_update_tx: &Sender<daw_core::audio::clap::ClapGuiUpdate>,
    ) {
        let Some(handle) = self.handles.get_mut(uid) else { return };
        let blob = handle.collect_state();
        let params = handle.snapshot_params();
        let now = std::time::Instant::now();

        let cur_fp = self.fps.get(uid);
        let next_digest = match blob.as_deref() {
            Some(bytes) => daw_core::audio::clap::state_digest(Some(bytes)),
            None => cur_fp.and_then(|fp| fp.state_digest),
        };
        let state_changed = cur_fp.is_some_and(|fp| fp.state_digest != next_digest);
        let params_changed = self.params.get(uid).is_some_and(|prev| *prev != params);

        let fallback_digest = cur_fp.and_then(|fp| fp.state_digest);
        self.trackers
            .entry(uid.to_string())
            .or_insert_with(|| ClapSyncTracker::with_initial_digest(fallback_digest))
            .record_sync(now, next_digest);

        if !state_changed && !params_changed {
            return;
        }
        if let Some(fp) = self.fps.get_mut(uid) {
            fp.state_digest = next_digest;
        }
        self.params.insert(uid.to_string(), params.clone());
        let _ = clap_gui_update_tx.try_send(daw_core::audio::clap::ClapGuiUpdate {
            uid: uid.to_string(),
            state: blob,
            params,
        });
    }
}

#[cfg(feature = "test-support")]
impl Host {
    /// Device-free host for frontend integration tests. Receivers let tests
    /// inspect commands while keeping the simulated engine connected.
    pub fn headless() -> (Self, Receiver<SequencerCommand>, Receiver<AudioEvent>) {
        let (cmd_tx, commands) = unbounded();
        let (audio_ev_tx, audio) = unbounded();
        let (midi_tx, midi_ev_rx) = unbounded();
        let (_, clap_meta_rx) = unbounded();
        let (_, clap_gui_update_rx) = unbounded();
        let playback_tick: Arc<AtomicU32> = Default::default();
        let transport_state: Arc<AtomicU8> = Default::default();
        let roll_start_tick: Arc<AtomicU32> = Default::default();
        let take_gate: Arc<AtomicU32> = Default::default();
        let sample_rate = Arc::new(AtomicU32::new(44100));
        let recording = RecordingController::new(
            cmd_tx.clone(),
            Arc::clone(&take_gate),
            Arc::clone(&roll_start_tick),
            Arc::clone(&transport_state),
            Arc::clone(&sample_rate),
            None,
        );
        (Self {
            session: None,
            engine_error: Default::default(),
            cmd_tx, audio_ev_tx,
            playback_tick,
            vis_buf: Default::default(),
            vis_tap_target: Arc::new(AtomicU8::new(daw_core::audio::mixer::VIS_TAP_NONE)),
            track_vis_buf: Default::default(),
            midi_ev_rx, midi_channel: Default::default(), midi_device: None,
            midi_map: Arc::new(MidiMap::default()), midi_tx, _midi_handle: None, keylab_daw: None,
            sample_rate,
            audio_clock: Default::default(),
            transport_state, roll_start_tick,
            recording, capture_slot: CaptureSlot::new(), monitor: None, guitar_input: None, strip_meters: Default::default(),
            master_meter: Default::default(), return_meters: Default::default(),
            clap_meta_rx, clap_gui_update_rx, take_gate,
        }, commands, audio)
    }
}

#[cfg(test)]
mod monitor_routing_tests {
    use super::*;

    #[test]
    fn uses_the_selected_sound_server_sources_full_channel_count() {
        let listing = "30\tlaptop\tPipeWire\ts32le 2ch 48000Hz\tSUSPENDED\n\
                       31\tinterface\tPipeWire\ts32le 4ch 48000Hz\tRUNNING";
        assert_eq!(source_channels(listing, "interface"), Some(4));
        assert_eq!(source_channels(listing, "laptop"), Some(2));
        assert_eq!(source_channels(listing, "missing"), None);
    }

    #[test]
    fn audio_routes_detect_overlap_without_confusing_other_channels_or_devices() {
        let voice = AudioInputRoute::resolve(Some("hw:CARD=U192k,DEV=0"), Some("usb-source"), InputChannels::Mono(0));
        let same = AudioInputRoute::resolve(Some("plughw:CARD=U192k,DEV=0"), Some("usb-source"), InputChannels::Mono(0));
        let guitar = AudioInputRoute::resolve(Some("plughw:CARD=U192k,DEV=0"), Some("usb-source"), InputChannels::Mono(1));
        let pair = AudioInputRoute::resolve(Some("hw:CARD=U192k,DEV=0"), Some("usb-source"), InputChannels::Stereo(0, 1));
        let other = AudioInputRoute::resolve(Some("hw:CARD=other,DEV=0"), Some("other-source"), InputChannels::Mono(0));
        assert_eq!(voice, same);
        assert!(voice.overlaps(&same));
        assert!(!voice.overlaps(&guitar));
        assert!(pair.overlaps(&guitar));
        assert_ne!(pair, guitar, "auto tone matching requires the exact mono input");
        assert!(!voice.overlaps(&other));
    }

    #[test]
    fn card_id_is_read_from_any_alsa_alias_and_matched_to_server_nodes() {
        assert_eq!(alsa_card_id("iec958:CARD=U192k,DEV=0"), Some("U192k"));
        assert_eq!(alsa_card_id("hw:CARD=Generic_1,DEV=0"), Some("Generic_1"));
        assert_eq!(alsa_card_id("front:CARD=U192k"), Some("U192k"));
        assert_eq!(alsa_card_id("default"), None);
        assert_eq!(alsa_card_id("pipewire"), None);
        let listing = r#"
Source #55
	Name: alsa_output.usb-BEHRINGER_UMC404HD_192k-00.analog-surround-40.monitor
	Properties:
		alsa.id = "U192k"
Source #57
	Name: alsa_input.pci-0000_04_00.6.analog-stereo
	Properties:
		alsa.id = "Generic_1"
Source #703
	Name: alsa_input.usb-BEHRINGER_UMC404HD_192k-00.analog-surround-40
	Properties:
		alsa.id = "U192k"
"#;
        assert_eq!(node_for_card(listing, "U192k").as_deref(), Some("alsa_input.usb-BEHRINGER_UMC404HD_192k-00.analog-surround-40"),
            "the output's monitor source is skipped");
        assert_eq!(node_for_card(listing, "Generic_1").as_deref(), Some("alsa_input.pci-0000_04_00.6.analog-stereo"));
        assert_eq!(node_for_card(listing, "Nope"), None);
    }
}

#[cfg(test)]
mod retiring_tests {
    use super::*;

    #[test]
    fn retired_handles_pair_with_their_own_processors_in_order() {
        // A slot rebuilt twice under the same uid: each returning processor
        // must meet the handle it was created with, oldest first — never
        // the live replacement.
        let mut r: Retiring<&str> = Retiring::default();
        r.retire("c1", "first");
        r.retire("c1", "second");
        r.retire("c2", "other");
        assert_eq!(r.take("c1"), Some("first"));
        assert_eq!(r.take("c1"), Some("second"));
        assert_eq!(r.take("c1"), None);
        assert_eq!(r.take("c2"), Some("other"));
    }
}

#[cfg(test)]
mod clap_sync_tests {
    use super::*;

    #[test]
    fn in_flight_echo_is_ignored_while_external_state_and_post_close_undo_reload() {
        let t0 = std::time::Instant::now();
        let mut tracker = ClapSyncTracker::with_initial_digest(Some(100));
        tracker.mark_opened(Some(100));
        tracker.record_sync(t0 + Duration::from_millis(260), Some(200));
        tracker.record_sync(t0 + Duration::from_millis(520), Some(300));

        // While editor is live at D2 (300), delayed echoes of D0 (100) and D1 (200)
        // must not tear down the editor, while an external digest (999) does reload.
        assert_eq!(
            tracker.classify_desired_digest(Some(300), Some(100), true, t0 + Duration::from_millis(550)),
            DigestDecision::InFlightEcho
        );
        assert_eq!(
            tracker.classify_desired_digest(Some(300), Some(200), true, t0 + Duration::from_millis(560)),
            DigestDecision::InFlightEcho
        );
        // Once D1 superseded D0, D0 is pruned so Undo back to D0 reloads.
        assert_eq!(
            tracker.classify_desired_digest(Some(300), Some(100), true, t0 + Duration::from_millis(570)),
            DigestDecision::Stale
        );
        assert_eq!(
            tracker.classify_desired_digest(Some(300), Some(999), true, t0 + Duration::from_millis(580)),
            DigestDecision::Stale
        );

        // Immediately after closing, D1 within grace is still an echo, whereas
        // acknowledging final D2 (300) resets history so Undo back to D1 reloads.
        let close_at = t0 + Duration::from_millis(600);
        tracker.mark_closed(close_at);
        assert_eq!(
            tracker.classify_desired_digest(Some(300), Some(200), false, close_at + Duration::from_millis(100)),
            DigestDecision::InFlightEcho
        );
        assert_eq!(
            tracker.classify_desired_digest(Some(300), Some(300), false, close_at + Duration::from_millis(150)),
            DigestDecision::Match
        );
        assert_eq!(
            tracker.classify_desired_digest(Some(300), Some(200), false, close_at + Duration::from_millis(200)),
            DigestDecision::Stale
        );

        // Once close grace expires without an explicit ack, any mismatch reloads too.
        tracker.record_sync(close_at + Duration::from_millis(250), Some(400));
        tracker.mark_closed(close_at + Duration::from_millis(260));
        assert_eq!(
            tracker.classify_desired_digest(Some(400), Some(300), false, close_at + Duration::from_millis(900)),
            DigestDecision::Stale
        );
    }

    #[test]
    fn debounce_skips_mid_drag_60hz_flood_and_flushes_on_settle_or_close() {
        let t0 = std::time::Instant::now();
        let mut tracker = ClapSyncTracker::with_initial_digest(Some(1));
        tracker.mark_opened(Some(1));

        // Initial 16 ms drag tick: no immediate state save while gesture is active.
        tracker.record_dirty(t0);
        assert!(!tracker.should_sync(t0 + Duration::from_millis(16), true, true, false));
        // Even 300 ms later while still actively in a gesture and < 1000 ms since last_sync,
        // wait until drag interval elapses or gesture ends.
        assert!(!tracker.should_sync(t0 + Duration::from_millis(300), true, true, false));
        // Closing always flushes immediately.
        assert!(tracker.should_sync(t0 + Duration::from_millis(300), false, true, true));

        // Once gesture ends and dirty has settled for 250 ms, sync triggers.
        tracker.record_sync(t0 + Duration::from_millis(300), Some(2));
        tracker.record_dirty(t0 + Duration::from_millis(400));
        assert!(!tracker.should_sync(t0 + Duration::from_millis(500), true, false, false));
        assert!(tracker.should_sync(t0 + Duration::from_millis(660), true, false, false));

        // While continuously in a gesture (no ParamGestureEnd), still cap at >= 1000 ms.
        tracker.record_sync(t0 + Duration::from_millis(660), Some(3));
        tracker.record_dirty(t0 + Duration::from_millis(700));
        assert!(!tracker.should_sync(t0 + Duration::from_millis(1200), true, true, false));
        assert!(tracker.should_sync(t0 + Duration::from_millis(1700), true, true, false));
    }

    #[test]
    fn reopened_device_gets_its_clips_again_and_keeps_the_waiting_ack() {
        let dir = std::env::temp_dir().join(format!("daw_io_resubmit_{}", crate::session::operation_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("a.wav");
        let spec = hound::WavSpec { channels: 1, sample_rate: 24_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut w = hound::WavWriter::create(&wav, spec).unwrap();
        for _ in 0..240 { w.write_sample(1000i16).unwrap(); }
        w.finalize().unwrap();

        let mut coord = AsyncClipCoordinator::spawn(24_000);
        assert!(coord.submit(1, 1, vec![(0, wav.to_string_lossy().into_owned())]).is_none());
        let ack = AudioEvent::Applied { revision: 7, ack: Arc::new(AtomicU64::new(0)) };
        assert!(coord.defer_or_forward_ack(None, ack).is_none());
        coord.resubmit(1, 2, 48_000);

        let mut adopted = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while coord.has_pending() && std::time::Instant::now() < deadline {
            coord.drain_ready(1, |_, ev| adopted.push(ev), |e| panic!("{e}"));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(matches!(&adopted[..], [AudioEvent::SetAudioClips { clips }, AudioEvent::Applied { revision: 7, .. }]
            if clips.len() == 1 && clips[0].1.len() > 400), "decoded once, at the new rate: {adopted:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn async_clip_coordinator_rejects_stale_and_partial_loads_and_acks_only_adopted_sets() {
        let dir = std::env::temp_dir().join(format!(
            "daw_io_async_clips_{}",
            crate::session::operation_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let write_wav = |name: &str, amp: f32| {
            let p = dir.join(name);
            let mut w = hound::WavWriter::create(
                &p,
                hound::WavSpec {
                    channels: 2,
                    sample_rate: 44_100,
                    bits_per_sample: 32,
                    sample_format: hound::SampleFormat::Float,
                },
            )
            .unwrap();
            for _ in 0..256 {
                w.write_sample(amp).unwrap();
                w.write_sample(amp).unwrap();
            }
            w.finalize().unwrap();
            p.to_string_lossy().into_owned()
        };
        let wav_a = write_wav("a.wav", 0.25);
        let wav_b = write_wav("b.wav", 0.50);
        let missing_path = dir.join("missing.wav").to_string_lossy().into_owned();

        // Hook stalls generation 1 until we release the barrier, simulating a slow load
        // while the relay stays free to continue servicing the running loop and edits.
        let gate_entered = Arc::new(std::sync::Barrier::new(2));
        let gate_release = Arc::new(std::sync::Barrier::new(2));
        let hook_entered = Arc::clone(&gate_entered);
        let hook_release = Arc::clone(&gate_release);
        let mut coord = AsyncClipCoordinator::spawn_with_hook(
            44_100,
            Some(Arc::new(move |key: &ClipPrepKey| {
                if key.generation == 1 {
                    hook_entered.wait();
                    hook_release.wait();
                }
            })),
        );

        let ack = Arc::new(AtomicU64::new(0));
        // 1. Submit slow load #1 (doc 1, rev 1) + defer its Applied ack.
        assert!(coord.submit(1, 1, vec![(0, wav_a.clone())]).is_none());
        assert!(coord.has_pending());
        assert!(
            coord
                .defer_or_forward_ack(None, AudioEvent::Applied { revision: 1, ack: Arc::clone(&ack) })
                .is_none(),
            "ack must wait until clip set is adopted"
        );
        // Wait for worker to start slow load #1.
        gate_entered.wait();

        // 2. While #1 is stalled, a newer edit (#2, doc 1, rev 2) arrives!
        assert!(coord.submit(1, 2, vec![(0, wav_b.clone())]).is_none());
        assert!(coord
            .defer_or_forward_ack(None, AudioEvent::Applied { revision: 2, ack: Arc::clone(&ack) })
            .is_none());
        // Release stalled #1: worker must discard stale #1 and adopt only #2!
        gate_release.wait();

        let mut adopted_events = Vec::new();
        let mut errs = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while coord.has_pending() {
            assert!(std::time::Instant::now() < deadline);
            coord.drain_ready(
                1,
                |_, ev| adopted_events.push(ev),
                |err| errs.push(err),
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(errs.is_empty(), "{errs:?}");
        // Only rev 2's clip set (amp 0.50) and rev 2's Applied ack must be adopted.
        let sets: Vec<_> = adopted_events
            .iter()
            .filter_map(|e| match e {
                AudioEvent::SetAudioClips { clips } => Some(clips),
                _ => None,
            })
            .collect();
        assert_eq!(sets.len(), 1, "stale load #1 must never be adopted");
        assert!((sets[0][0].1[0] - 0.50).abs() < 1e-6);
        let acks: Vec<u64> = adopted_events
            .iter()
            .filter_map(|e| match e {
                AudioEvent::Applied { revision, .. } => Some(*revision),
                _ => None,
            })
            .collect();
        assert_eq!(acks, vec![2], "only adopted revision 2 may be acknowledged");

        // 3. Missing asset in a 2-clip set fails atomically: NO partial swap, NO ack!
        adopted_events.clear();
        errs.clear();
        assert!(coord
            .submit(1, 3, vec![(0, wav_a.clone()), (1, missing_path.clone())])
            .is_none());
        assert!(coord
            .defer_or_forward_ack(None, AudioEvent::Applied { revision: 3, ack: Arc::clone(&ack) })
            .is_none());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while coord.has_pending() {
            assert!(std::time::Instant::now() < deadline);
            coord.drain_ready(1, |_, ev| adopted_events.push(ev), |err| errs.push(err));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(errs.len(), 1, "missing asset must report error");
        assert!(adopted_events.is_empty(), "failed load must neither partially swap nor ack");

        // 4. Retry after creating the missing asset adopts the complete 2-clip set and acks rev 4!
        let _ = write_wav("missing.wav", 0.75);
        errs.clear();
        assert!(coord
            .submit(1, 4, vec![(0, wav_a.clone()), (1, missing_path)])
            .is_none());
        assert!(coord
            .defer_or_forward_ack(None, AudioEvent::Applied { revision: 4, ack: Arc::clone(&ack) })
            .is_none());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while coord.has_pending() {
            assert!(std::time::Instant::now() < deadline);
            coord.drain_ready(1, |_, ev| adopted_events.push(ev), |err| errs.push(err));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(adopted_events.len(), 2); // SetAudioClips(2 clips) + Applied(4)
        match &adopted_events[0] {
            AudioEvent::SetAudioClips { clips } => assert_eq!(clips.len(), 2),
            other => panic!("expected SetAudioClips, got {other:?}"),
        }
        assert!(matches!(adopted_events[1], AudioEvent::Applied { revision: 4, .. }));

        // 5. Document switch (doc 1 -> doc 2) rejects a completed result from doc 1.
        adopted_events.clear();
        assert!(coord.submit(1, 5, vec![(0, wav_a)]).is_none());
        assert!(coord
            .defer_or_forward_ack(None, AudioEvent::Applied { revision: 5, ack })
            .is_none());
        std::thread::sleep(Duration::from_millis(30));
        coord.drain_ready(2, |_, ev| adopted_events.push(ev), |err| errs.push(err));
        assert!(adopted_events.is_empty(), "doc 1 result must be rejected after doc switch to 2");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
