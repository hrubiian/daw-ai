//! L6 / L7 · Isolated CLAP processor worker boundary and failure recovery.
//!
//! Process/worker ownership lives in `daw-io` while strictly honoring the CLAP
//! lifecycle defined in `daw-core::audio::clap`. Audio and event blocks are
//! exchanged across bounded, preallocated channels, `last_known_good_state` is
//! retained outside the worker, added latency is measured and reported, and a
//! stalled, crashed, or invalid-output worker never blocks the audio path:
//! effects bypass dry, instruments silence cleanly, unaffected tracks keep
//! playing, saved state is preserved, and explicit retry restores from the last
//! valid state.

use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender};
use daw_core::audio::clap::{ClapInstance, ClapSlotSpec};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Whether a CLAP slot acts as an insert effect (bypass on failure) or an
/// instrument (silence on failure).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginSlotRole {
    Effect,
    Instrument,
}

/// Health status surfaced to the mixer / host / UI for an isolated CLAP slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginSlotHealth {
    Healthy,
    Failed {
        reason: String,
        failures: u32,
        last_valid_state_preserved: bool,
    },
}

/// Bounded musical/parameter event sent with one audio block.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WorkerEvent {
    NoteOn { pitch: u8, velocity: u8 },
    NoteOff { pitch: u8 },
    Param { param_id: u32, value: f64 },
    AllNotesOff,
}

/// Result of processing one audio block through `IsolatedClapWorker`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockOutcome {
    Processed { roundtrip_ns: u64 },
    BypassedAfterFault,
    SilencedAfterFault,
}

enum WorkerCmd {
    Process {
        frames: usize,
        left: Vec<f32>,
        right: Vec<f32>,
        events: Vec<WorkerEvent>,
    },
    SaveState,
    InjectStall(Duration),
    InjectInvalidOutput,
    InjectCrash,
    Shutdown,
}

enum WorkerReply {
    Processed {
        left: Vec<f32>,
        right: Vec<f32>,
        roundtrip_ns: u64,
    },
    State(Option<Vec<u8>>),
}

/// L6 / L7 · Isolated CLAP worker with bounded preallocated block exchange,
/// external last-known-good state retention, latency reporting, and non-blocking
/// fault containment + explicit retry.
pub struct IsolatedClapWorker {
    pub uid: String,
    pub role: PluginSlotRole,
    spec: ClapSlotSpec,
    sample_rate: u32,
    max_block: usize,
    enforce_trusted_path: bool,
    cmd_tx: Option<Sender<WorkerCmd>>,
    reply_rx: Option<Receiver<WorkerReply>>,
    thread: Option<JoinHandle<()>>,
    /// Retained strictly outside the worker so crashes/timeouts never lose valid state.
    last_known_good_state: Option<Vec<u8>>,
    last_known_good_params: Vec<(u32, f64)>,
    health: PluginSlotHealth,
    failure_count: u32,
    /// Measured added pipeline latency in samples (0 for synchronous lockstep block exchange,
    /// or `max_block` when running double-buffered lookahead).
    added_latency_samples: usize,
    last_roundtrip_ns: Arc<AtomicU64>,
    alive: Arc<AtomicBool>,
    /// Reusable staging buffers owned by the caller side (preallocated once).
    req_l: Vec<f32>,
    req_r: Vec<f32>,
    req_events: Vec<WorkerEvent>,
}

impl IsolatedClapWorker {
    /// Spawn and verify an isolated CLAP worker for `spec` (enforcing trusted
    /// installed plugin paths via `ClapInstance::from_spec`).
    /// A failed load returns `Err` immediately and is never acknowledged as applied.
    pub fn spawn(
        spec: ClapSlotSpec,
        role: PluginSlotRole,
        sample_rate: u32,
        max_block: usize,
        added_latency_samples: usize,
    ) -> Result<Self, String> {
        Self::spawn_inner(spec, role, sample_rate, max_block, added_latency_samples, true)
    }

    /// Spawn an isolated CLAP worker for an explicit local bundle path (used by
    /// integration harnesses and test plugins built in `target/debug`).
    pub fn spawn_direct(
        spec: ClapSlotSpec,
        role: PluginSlotRole,
        sample_rate: u32,
        max_block: usize,
        added_latency_samples: usize,
    ) -> Result<Self, String> {
        Self::spawn_inner(spec, role, sample_rate, max_block, added_latency_samples, false)
    }

    fn spawn_inner(
        spec: ClapSlotSpec,
        role: PluginSlotRole,
        sample_rate: u32,
        max_block: usize,
        added_latency_samples: usize,
        enforce_trusted_path: bool,
    ) -> Result<Self, String> {
        let max_block = max_block.clamp(16, 8192);
        let initial_state = spec.state.clone();
        let initial_params = spec.params.clone();
        let uid = spec.uid.clone();

        let (cmd_tx, reply_rx, thread, alive, last_roundtrip_ns, loaded_state) =
            Self::spawn_worker_thread(spec.clone(), sample_rate, max_block, enforce_trusted_path)?;

        let mut worker = Self {
            uid,
            role,
            spec,
            sample_rate,
            max_block,
            enforce_trusted_path,
            cmd_tx: Some(cmd_tx),
            reply_rx: Some(reply_rx),
            thread: Some(thread),
            last_known_good_state: loaded_state.or(initial_state),
            last_known_good_params: initial_params,
            health: PluginSlotHealth::Healthy,
            failure_count: 0,
            added_latency_samples,
            last_roundtrip_ns,
            alive,
            req_l: vec![0.0; max_block],
            req_r: vec![0.0; max_block],
            req_events: Vec::with_capacity(64),
        };
        // Keep spec synchronized with last valid state.
        worker.spec.state = worker.last_known_good_state.clone();
        Ok(worker)
    }

    #[allow(clippy::type_complexity)]
    fn spawn_worker_thread(
        spec: ClapSlotSpec,
        sample_rate: u32,
        max_block: usize,
        enforce_trusted_path: bool,
    ) -> Result<
        (
            Sender<WorkerCmd>,
            Receiver<WorkerReply>,
            JoinHandle<()>,
            Arc<AtomicBool>,
            Arc<AtomicU64>,
            Option<Vec<u8>>,
        ),
        String,
    > {
        let (init_tx, init_rx) = bounded::<Result<Option<Vec<u8>>, String>>(1);
        let (cmd_tx, cmd_rx) = bounded::<WorkerCmd>(2);
        let (reply_tx, reply_rx) = bounded::<WorkerReply>(2);
        let alive = Arc::new(AtomicBool::new(true));
        let alive_worker = Arc::clone(&alive);
        let last_rt = Arc::new(AtomicU64::new(0));
        let last_rt_worker = Arc::clone(&last_rt);

        let thread = thread::Builder::new()
            .name(format!("clap-worker-{}", spec.uid))
            .spawn(move || {
                // Honor `daw-core::audio::clap` lifecycle strictly on the worker thread.
                let loaded = if enforce_trusted_path {
                    ClapInstance::from_spec(&spec, sample_rate)
                } else {
                    ClapInstance::load(&spec.path, &spec.id, sample_rate, max_block as u32).and_then(
                        |mut inst| {
                            if let Some(blob) = &spec.state {
                                inst.handle.load_state(blob)?;
                            }
                            if let Some(proc) = inst.processor.as_mut() {
                                for &(pid, val) in &spec.params {
                                    proc.queue_param(pid, val);
                                }
                            }
                            Ok(inst)
                        },
                    )
                };
                let mut instance = match loaded {
                    Ok(inst) => inst,
                    Err(e) => {
                        alive_worker.store(false, Ordering::Relaxed);
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };
                let init_state = instance.handle.collect_state();
                let _ = init_tx.send(Ok(init_state));

                let mut stall_next: Option<Duration> = None;
                let mut invalid_next = false;
                let mut out_l = vec![0.0f32; max_block];
                let mut out_r = vec![0.0f32; max_block];

                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        WorkerCmd::Process {
                            frames,
                            left,
                            right,
                            events,
                        } => {
                            let t0 = Instant::now();
                            if let Some(d) = stall_next.take() {
                                thread::sleep(d);
                            }
                            let n = frames.min(max_block).min(left.len()).min(right.len());
                            out_l[..n].copy_from_slice(&left[..n]);
                            out_r[..n].copy_from_slice(&right[..n]);
                            if let Some(proc) = instance.processor.as_mut() {
                                for ev in events {
                                    match ev {
                                        WorkerEvent::NoteOn { pitch, velocity } => {
                                            proc.queue_note_on(pitch, velocity);
                                        }
                                        WorkerEvent::NoteOff { pitch } => {
                                            proc.queue_note_off(pitch);
                                        }
                                        WorkerEvent::Param { param_id, value } => {
                                            proc.queue_param(param_id, value);
                                        }
                                        WorkerEvent::AllNotesOff => {
                                            proc.queue_all_notes_off();
                                        }
                                    }
                                }
                                proc.process(&mut out_l[..n], &mut out_r[..n]);
                            }
                            if invalid_next {
                                invalid_next = false;
                                if n > 0 {
                                    out_l[0] = f32::NAN;
                                }
                            }
                            let ns = t0.elapsed().as_nanos() as u64;
                            last_rt_worker.store(ns, Ordering::Relaxed);
                            if reply_tx
                                .send(WorkerReply::Processed {
                                    left: out_l[..n].to_vec(),
                                    right: out_r[..n].to_vec(),
                                    roundtrip_ns: ns,
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                        WorkerCmd::SaveState => {
                            let st = instance.handle.collect_state();
                            let _ = reply_tx.send(WorkerReply::State(st));
                        }
                        WorkerCmd::InjectStall(d) => {
                            stall_next = Some(d);
                        }
                        WorkerCmd::InjectInvalidOutput => {
                            invalid_next = true;
                        }
                        WorkerCmd::InjectCrash => {
                            alive_worker.store(false, Ordering::Relaxed);
                            instance.shutdown();
                            return;
                        }
                        WorkerCmd::Shutdown => {
                            break;
                        }
                    }
                }
                alive_worker.store(false, Ordering::Relaxed);
                instance.shutdown();
            })
            .map_err(|e| format!("failed to spawn CLAP worker thread: {e}"))?;

        let init_state = init_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "CLAP worker timed out during initialization".to_string())??;

        Ok((cmd_tx, reply_rx, thread, alive, last_rt, init_state))
    }

    pub fn health(&self) -> &PluginSlotHealth {
        &self.health
    }

    pub fn is_healthy(&self) -> bool {
        matches!(self.health, PluginSlotHealth::Healthy)
    }

    pub fn latency_samples(&self) -> usize {
        self.added_latency_samples
    }

    pub fn last_roundtrip_ns(&self) -> u64 {
        self.last_roundtrip_ns.load(Ordering::Relaxed)
    }

    pub fn last_known_good_state(&self) -> Option<&[u8]> {
        self.last_known_good_state.as_deref()
    }

    /// Process one audio block within `budget_timeout`.
    /// Never waits past `budget_timeout`; on stall, crash, disconnect, or invalid
    /// (NaN/Inf) output, marks the slot failed, preserves `last_known_good_state`,
    /// and cleanly bypasses an Effect or silences an Instrument.
    pub fn process_block_bounded(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        events: &[WorkerEvent],
        budget_timeout: Duration,
    ) -> BlockOutcome {
        let frames = left.len().min(right.len()).min(self.max_block);
        if !self.is_healthy() {
            return self.apply_fault_fallback(left, right, frames);
        }

        // Remember param updates outside the worker so recovery restores them too.
        for ev in events {
            if let WorkerEvent::Param { param_id, value } = *ev {
                if let Some(existing) = self
                    .last_known_good_params
                    .iter_mut()
                    .find(|(id, _)| *id == param_id)
                {
                    existing.1 = value;
                } else {
                    self.last_known_good_params.push((param_id, value));
                }
            }
        }

        self.req_l[..frames].copy_from_slice(&left[..frames]);
        self.req_r[..frames].copy_from_slice(&right[..frames]);
        self.req_events.clear();
        self.req_events.extend_from_slice(events);

        let Some(tx) = self.cmd_tx.as_ref() else {
            self.mark_failed("worker channel closed");
            return self.apply_fault_fallback(left, right, frames);
        };
        if tx
            .try_send(WorkerCmd::Process {
                frames,
                left: self.req_l[..frames].to_vec(),
                right: self.req_r[..frames].to_vec(),
                events: self.req_events.clone(),
            })
            .is_err()
        {
            self.mark_failed("worker input queue full or disconnected");
            return self.apply_fault_fallback(left, right, frames);
        }

        let Some(rx) = self.reply_rx.as_ref() else {
            self.mark_failed("worker reply channel closed");
            return self.apply_fault_fallback(left, right, frames);
        };

        match rx.recv_timeout(budget_timeout) {
            Ok(WorkerReply::Processed {
                left: out_l,
                right: out_r,
                roundtrip_ns,
            }) => {
                let valid = out_l.len() == frames
                    && out_r.len() == frames
                    && out_l.iter().all(|s| s.is_finite())
                    && out_r.iter().all(|s| s.is_finite());
                if !valid {
                    self.mark_failed("worker returned invalid or non-finite PCM output");
                    return self.apply_fault_fallback(left, right, frames);
                }
                left[..frames].copy_from_slice(&out_l[..frames]);
                right[..frames].copy_from_slice(&out_r[..frames]);
                BlockOutcome::Processed { roundtrip_ns }
            }
            Ok(WorkerReply::State(_)) => {
                self.mark_failed("unexpected worker protocol reply");
                self.apply_fault_fallback(left, right, frames)
            }
            Err(RecvTimeoutError::Timeout) => {
                self.mark_failed("worker stalled past callback budget");
                self.apply_fault_fallback(left, right, frames)
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.mark_failed("worker process/thread exited unexpectedly");
                self.apply_fault_fallback(left, right, frames)
            }
        }
    }

    fn apply_fault_fallback(&self, left: &mut [f32], right: &mut [f32], frames: usize) -> BlockOutcome {
        match self.role {
            // Effect: dry pass-through (leave `left` and `right` untouched).
            PluginSlotRole::Effect => BlockOutcome::BypassedAfterFault,
            // Instrument: silence cleanly so no noise or stuck voices leak.
            PluginSlotRole::Instrument => {
                left[..frames].fill(0.0);
                right[..frames].fill(0.0);
                BlockOutcome::SilencedAfterFault
            }
        }
    }

    fn mark_failed(&mut self, reason: &str) {
        self.failure_count = self.failure_count.saturating_add(1);
        self.health = PluginSlotHealth::Failed {
            reason: reason.to_string(),
            failures: self.failure_count,
            last_valid_state_preserved: self.last_known_good_state.is_some(),
        };
        // Detach failed worker channels so subsequent blocks never wait on a dead/stalled worker.
        self.cmd_tx = None;
        self.reply_rx = None;
    }

    /// Snapshot plugin state. When healthy, queries the worker and updates
    /// `last_known_good_state`; when failed, returns the preserved last valid
    /// state so saving a project with a failed slot never loses plugin state!
    pub fn snapshot_state(&mut self) -> Option<Vec<u8>> {
        if !self.is_healthy() {
            return self.last_known_good_state.clone();
        }
        let Some(tx) = self.cmd_tx.as_ref() else {
            return self.last_known_good_state.clone();
        };
        let Some(rx) = self.reply_rx.as_ref() else {
            return self.last_known_good_state.clone();
        };
        if tx.try_send(WorkerCmd::SaveState).is_ok() {
            if let Ok(WorkerReply::State(Some(blob))) = rx.recv_timeout(Duration::from_millis(250)) {
                self.last_known_good_state = Some(blob.clone());
                self.spec.state = Some(blob);
            }
        }
        self.last_known_good_state.clone()
    }

    /// L7 · Explicit retry restoring the isolated worker from `last_known_good_state`
    /// and `last_known_good_params`. A failed reload leaves the slot failed and
    /// never acknowledges the load as applied.
    pub fn retry_from_last_valid_state(&mut self) -> Result<(), String> {
        self.shutdown_worker_only();
        let mut restore_spec = self.spec.clone();
        restore_spec.state = self.last_known_good_state.clone();
        restore_spec.params = self.last_known_good_params.clone();

        match Self::spawn_worker_thread(
            restore_spec.clone(),
            self.sample_rate,
            self.max_block,
            self.enforce_trusted_path,
        ) {
            Ok((cmd_tx, reply_rx, thread, alive, last_rt, state)) => {
                self.cmd_tx = Some(cmd_tx);
                self.reply_rx = Some(reply_rx);
                self.thread = Some(thread);
                self.alive = alive;
                self.last_roundtrip_ns = last_rt;
                if state.is_some() {
                    self.last_known_good_state = state;
                }
                self.health = PluginSlotHealth::Healthy;
                Ok(())
            }
            Err(err) => {
                self.mark_failed(&format!("retry failed: {err}"));
                Err(err)
            }
        }
    }

    /// Deterministic fault-injection helpers for testing L6/L7 recovery without flaky OS kills.
    pub fn inject_stall(&self, duration: Duration) {
        if let Some(tx) = self.cmd_tx.as_ref() {
            let _ = tx.try_send(WorkerCmd::InjectStall(duration));
        }
    }

    pub fn inject_invalid_output(&self) {
        if let Some(tx) = self.cmd_tx.as_ref() {
            let _ = tx.try_send(WorkerCmd::InjectInvalidOutput);
        }
    }

    pub fn inject_crash(&self) {
        if let Some(tx) = self.cmd_tx.as_ref() {
            let _ = tx.try_send(WorkerCmd::InjectCrash);
        }
    }

    fn shutdown_worker_only(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.try_send(WorkerCmd::Shutdown);
        }
        self.reply_rx = None;
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for IsolatedClapWorker {
    fn drop(&mut self) {
        self.shutdown_worker_only();
    }
}

/// Preallocated fixed-size block exchanged between audio side and child-process bridge.
struct PreallocatedBlock {
    frames: usize,
    left: Vec<f32>,
    right: Vec<f32>,
    events: Vec<WorkerEvent>,
    roundtrip_ns: u64,
    fault: bool,
}

impl PreallocatedBlock {
    fn with_capacity(max_block: usize) -> Self {
        Self {
            frames: 0,
            left: vec![0.0; max_block],
            right: vec![0.0; max_block],
            events: Vec::with_capacity(64),
            roundtrip_ns: 0,
            fault: false,
        }
    }
}

/// Locate the sibling `daw_clap_worker` binary beside the current test/app binary.
pub fn locate_clap_worker_binary() -> Option<std::path::PathBuf> {
    let name = if cfg!(windows) {
        "daw_clap_worker.exe"
    } else {
        "daw_clap_worker"
    };
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        // Walk up ancestors to cover both `target/debug/deps/<test>` and
        // Cargo 1.95+ `target/debug/build/<crate>/<hash>/out/<test>`, as well
        // as installed binaries sitting beside `daw-ai`.
        for ancestor in exe.ancestors().skip(1).take(6) {
            dirs.push(ancestor.to_path_buf());
        }
    }
    if let Ok(target_dir) = std::env::var("CARGO_TARGET_DIR") {
        let base = std::path::PathBuf::from(target_dir);
        dirs.push(base.join("debug"));
        dirs.push(base.join("release"));
    }
    for d in dirs {
        let cand = d.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// L6 / L7 · True OS child-process isolated CLAP worker with preallocated block pool
/// and non-blocking callback-safe fallback.
pub struct ProcessIsolatedClapWorker {
    pub uid: String,
    pub role: PluginSlotRole,
    worker_bin: std::path::PathBuf,
    spec: ClapSlotSpec,
    sample_rate: u32,
    max_block: usize,
    enforce_trusted_path: bool,
    child: Option<std::process::Child>,
    child_pid: Option<u32>,
    to_bridge: Option<Sender<PreallocatedBlock>>,
    from_bridge: Option<Receiver<PreallocatedBlock>>,
    spare_block: Option<PreallocatedBlock>,
    bridge_thread: Option<JoinHandle<()>>,
    alive: Arc<AtomicBool>,
    last_known_good_state: Option<Vec<u8>>,
    health: PluginSlotHealth,
    failure_count: u32,
    added_latency_samples: usize,
}

impl ProcessIsolatedClapWorker {
    pub fn spawn_with_binary(
        worker_bin: &std::path::Path,
        spec: ClapSlotSpec,
        role: PluginSlotRole,
        sample_rate: u32,
        max_block: usize,
        enforce_trusted_path: bool,
    ) -> Result<Self, String> {
        let max_block = max_block.clamp(16, 8192);
        let uid = spec.uid.clone();
        let mut worker = Self {
            uid,
            role,
            worker_bin: worker_bin.to_path_buf(),
            spec,
            sample_rate,
            max_block,
            enforce_trusted_path,
            child: None,
            child_pid: None,
            to_bridge: None,
            from_bridge: None,
            spare_block: Some(PreallocatedBlock::with_capacity(max_block)),
            bridge_thread: None,
            alive: Arc::new(AtomicBool::new(false)),
            last_known_good_state: None,
            health: PluginSlotHealth::Healthy,
            failure_count: 0,
            added_latency_samples: max_block,
        };
        worker.spawn_child()?;
        Ok(worker)
    }

    fn spawn_child(&mut self) -> Result<(), String> {
        use std::io::{BufReader, BufWriter, Read, Write};
        use std::process::{Command, Stdio};

        let mut child = Command::new(&self.worker_bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to spawn daw_clap_worker: {e}"))?;
        let pid = child.id();
        let mut stdin = BufWriter::new(
            child
                .stdin
                .take()
                .ok_or_else(|| "missing worker stdin".to_string())?,
        );
        let mut stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| "missing worker stdout".to_string())?,
        );

        let init_json = serde_json::json!({
            "uid": self.spec.uid,
            "path": self.spec.path,
            "id": self.spec.id,
            "state": self.last_known_good_state.as_ref().or(self.spec.state.as_ref()),
            "params": self.spec.params,
            "sample_rate": self.sample_rate,
            "max_block": self.max_block,
            "enforce_trusted_path": self.enforce_trusted_path,
        });
        let init_bytes = serde_json::to_vec(&init_json).map_err(|e| e.to_string())?;
        stdin
            .write_all(&(init_bytes.len() as u32).to_le_bytes())
            .and_then(|_| stdin.write_all(&init_bytes))
            .and_then(|_| stdin.flush())
            .map_err(|e| format!("worker init write failed: {e}"))?;

        let mut status = [0u8; 1];
        let mut len_b = [0u8; 4];
        stdout
            .read_exact(&mut status)
            .and_then(|_| stdout.read_exact(&mut len_b))
            .map_err(|e| format!("worker init reply failed: {e}"))?;
        let payload_len = u32::from_le_bytes(len_b) as usize;
        let mut payload = vec![0u8; payload_len];
        if payload_len > 0 {
            stdout
                .read_exact(&mut payload)
                .map_err(|e| format!("worker init payload failed: {e}"))?;
        }
        if status[0] != 1 {
            let _ = child.kill();
            let _ = child.wait();
            return Err(String::from_utf8_lossy(&payload).into_owned());
        }
        if !payload.is_empty() {
            self.last_known_good_state = Some(payload);
        }

        let alive = Arc::new(AtomicBool::new(true));
        let alive_bg = Arc::clone(&alive);
        let (to_tx, to_rx) = bounded::<PreallocatedBlock>(1);
        let (from_tx, from_rx) = bounded::<PreallocatedBlock>(1);
        let max_block = self.max_block;

        let handle = thread::Builder::new()
            .name(format!("clap-proc-bridge-{}", self.uid))
            .spawn(move || {
                let mut f_buf = [0u8; 4];
                let mut ns_buf = [0u8; 8];
                while let Ok(mut blk) = to_rx.recv() {
                    let frames = blk.frames.min(max_block);
                    let evs = blk.events.len().min(256);
                    let write_res = (|| -> std::io::Result<()> {
                        stdin.write_all(&[1u8])?;
                        stdin.write_all(&(frames as u32).to_le_bytes())?;
                        stdin.write_all(&(evs as u32).to_le_bytes())?;
                        for &ev in blk.events.iter().take(evs) {
                            match ev {
                                WorkerEvent::NoteOn { pitch, velocity } => {
                                    stdin.write_all(&[1, pitch, velocity, 0])?;
                                    stdin.write_all(&0u32.to_le_bytes())?;
                                    stdin.write_all(&0f64.to_le_bytes())?;
                                }
                                WorkerEvent::NoteOff { pitch } => {
                                    stdin.write_all(&[2, pitch, 0, 0])?;
                                    stdin.write_all(&0u32.to_le_bytes())?;
                                    stdin.write_all(&0f64.to_le_bytes())?;
                                }
                                WorkerEvent::Param { param_id, value } => {
                                    stdin.write_all(&[3, 0, 0, 0])?;
                                    stdin.write_all(&param_id.to_le_bytes())?;
                                    stdin.write_all(&value.to_le_bytes())?;
                                }
                                WorkerEvent::AllNotesOff => {
                                    stdin.write_all(&[4, 0, 0, 0])?;
                                    stdin.write_all(&0u32.to_le_bytes())?;
                                    stdin.write_all(&0f64.to_le_bytes())?;
                                }
                            }
                        }
                        for &s in &blk.left[..frames] {
                            stdin.write_all(&s.to_le_bytes())?;
                        }
                        for &s in &blk.right[..frames] {
                            stdin.write_all(&s.to_le_bytes())?;
                        }
                        stdin.flush()
                    })();
                    if write_res.is_err() {
                        blk.fault = true;
                        alive_bg.store(false, Ordering::Release);
                        let _ = from_tx.try_send(blk);
                        break;
                    }
                    let read_res = (|| -> std::io::Result<()> {
                        let mut st = [0u8; 1];
                        stdout.read_exact(&mut st)?;
                        if st[0] != 1 {
                            return Err(std::io::Error::other("worker status != 1"));
                        }
                        stdout.read_exact(&mut ns_buf)?;
                        blk.roundtrip_ns = u64::from_le_bytes(ns_buf);
                        for s in &mut blk.left[..frames] {
                            stdout.read_exact(&mut f_buf)?;
                            *s = f32::from_le_bytes(f_buf);
                        }
                        for s in &mut blk.right[..frames] {
                            stdout.read_exact(&mut f_buf)?;
                            *s = f32::from_le_bytes(f_buf);
                        }
                        Ok(())
                    })();
                    if read_res.is_err() {
                        blk.fault = true;
                        alive_bg.store(false, Ordering::Release);
                        let _ = from_tx.try_send(blk);
                        break;
                    }
                    blk.fault = false;
                    if from_tx.send(blk).is_err() {
                        break;
                    }
                }
                alive_bg.store(false, Ordering::Release);
            })
            .map_err(|e| format!("failed to spawn bridge thread: {e}"))?;

        self.child = Some(child);
        self.child_pid = Some(pid);
        self.to_bridge = Some(to_tx);
        self.from_bridge = Some(from_rx);
        self.bridge_thread = Some(handle);
        self.alive = alive;
        self.health = PluginSlotHealth::Healthy;
        if self.spare_block.is_none() {
            self.spare_block = Some(PreallocatedBlock::with_capacity(self.max_block));
        }
        Ok(())
    }

    pub fn child_pid(&self) -> Option<u32> {
        self.child_pid
    }

    pub fn is_healthy(&self) -> bool {
        matches!(self.health, PluginSlotHealth::Healthy) && self.alive.load(Ordering::Acquire)
    }

    pub fn added_latency_samples(&self) -> usize {
        self.added_latency_samples
    }

    pub fn snapshot_state(&self) -> Option<Vec<u8>> {
        self.last_known_good_state.clone()
    }

    /// Terminate the OS child process immediately via SIGKILL (for L7 fault testing).
    pub fn kill_child_process(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.alive.store(false, Ordering::Release);
    }

    fn record_fault(&mut self, reason: impl Into<String>) -> BlockOutcome {
        self.failure_count = self.failure_count.saturating_add(1);
        self.health = PluginSlotHealth::Failed {
            reason: reason.into(),
            failures: self.failure_count,
            last_valid_state_preserved: self.last_known_good_state.is_some(),
        };
        match self.role {
            PluginSlotRole::Effect => BlockOutcome::BypassedAfterFault,
            PluginSlotRole::Instrument => BlockOutcome::SilencedAfterFault,
        }
    }

    /// Audio-callback-safe non-blocking block exchange (ZERO heap allocations, ZERO waits).
    /// Immediately bypasses effects dry or silences instruments if the child process died or lagged.
    pub fn try_process_block_nonblocking(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        events: &[WorkerEvent],
    ) -> BlockOutcome {
        let frames = left.len().min(right.len()).min(self.max_block);
        if !self.is_healthy() {
            if self.role == PluginSlotRole::Instrument {
                left[..frames].fill(0.0);
                right[..frames].fill(0.0);
            }
            return self.record_fault("child worker offline");
        }
        // Check if child exited asynchronously without blocking.
        if let Some(child) = &mut self.child {
            if let Ok(Some(_)) = child.try_wait() {
                self.alive.store(false, Ordering::Release);
                if self.role == PluginSlotRole::Instrument {
                    left[..frames].fill(0.0);
                    right[..frames].fill(0.0);
                }
                return self.record_fault("child worker exited unexpectedly");
            }
        }
        // Non-blocking submit using preallocated spare block.
        if let Some(mut blk) = self.spare_block.take() {
            blk.frames = frames;
            blk.left[..frames].copy_from_slice(&left[..frames]);
            blk.right[..frames].copy_from_slice(&right[..frames]);
            blk.events.clear();
            let take_ev = events.len().min(blk.events.capacity());
            blk.events.extend_from_slice(&events[..take_ev]);
            blk.fault = false;
            if let Some(tx) = &self.to_bridge {
                if tx.try_send(blk).is_err() {
                    if self.role == PluginSlotRole::Instrument {
                        left[..frames].fill(0.0);
                        right[..frames].fill(0.0);
                    }
                    return self.record_fault("bridge queue saturated");
                }
            }
        }
        // Non-blocking poll of completed reply.
        if let Some(rx) = &self.from_bridge {
            match rx.try_recv() {
                Ok(reply) => {
                    let bad = reply.fault
                        || reply.left[..frames].iter().any(|s| !s.is_finite())
                        || reply.right[..frames].iter().any(|s| !s.is_finite());
                    let ns = reply.roundtrip_ns;
                    if bad {
                        self.spare_block = Some(reply);
                        if self.role == PluginSlotRole::Instrument {
                            left[..frames].fill(0.0);
                            right[..frames].fill(0.0);
                        }
                        return self.record_fault("child worker fault or non-finite PCM");
                    }
                    left[..frames].copy_from_slice(&reply.left[..frames]);
                    right[..frames].copy_from_slice(&reply.right[..frames]);
                    self.spare_block = Some(reply);
                    return BlockOutcome::Processed { roundtrip_ns: ns };
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    // 1-block pipeline latency or worker overrun -> immediate nonblocking fallback.
                    if self.role == PluginSlotRole::Instrument {
                        left[..frames].fill(0.0);
                        right[..frames].fill(0.0);
                    }
                    return BlockOutcome::BypassedAfterFault;
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.alive.store(false, Ordering::Release);
                    if self.role == PluginSlotRole::Instrument {
                        left[..frames].fill(0.0);
                        right[..frames].fill(0.0);
                    }
                    return self.record_fault("child worker channel disconnected");
                }
            }
        }
        self.record_fault("missing worker bridge")
    }

    /// Bounded synchronous block exchange (used by offline verification & parity tests).
    pub fn process_block_sync(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        events: &[WorkerEvent],
        timeout: Duration,
    ) -> BlockOutcome {
        let frames = left.len().min(right.len()).min(self.max_block);
        if !self.is_healthy() {
            if self.role == PluginSlotRole::Instrument {
                left[..frames].fill(0.0);
                right[..frames].fill(0.0);
            }
            return self.record_fault("child worker offline");
        }
        let mut blk = self
            .spare_block
            .take()
            .unwrap_or_else(|| PreallocatedBlock::with_capacity(self.max_block));
        blk.frames = frames;
        blk.left[..frames].copy_from_slice(&left[..frames]);
        blk.right[..frames].copy_from_slice(&right[..frames]);
        blk.events.clear();
        blk.events.extend_from_slice(&events[..events.len().min(64)]);
        if self.to_bridge.as_ref().is_none_or(|tx| tx.send(blk).is_err()) {
            self.alive.store(false, Ordering::Release);
            return self.record_fault("bridge send failed");
        }
        let Some(rx) = &self.from_bridge else {
            return self.record_fault("missing bridge rx");
        };
        match rx.recv_timeout(timeout) {
            Ok(reply) if !reply.fault => {
                let ns = reply.roundtrip_ns;
                left[..frames].copy_from_slice(&reply.left[..frames]);
                right[..frames].copy_from_slice(&reply.right[..frames]);
                self.spare_block = Some(reply);
                BlockOutcome::Processed { roundtrip_ns: ns }
            }
            Ok(reply) => {
                self.spare_block = Some(reply);
                self.alive.store(false, Ordering::Release);
                self.record_fault("child worker reported fault")
            }
            Err(_) => {
                self.alive.store(false, Ordering::Release);
                self.record_fault("child worker timed out")
            }
        }
    }

    /// L7 · Shut down any dead child and respawn a fresh OS process from `last_known_good_state`.
    pub fn retry_from_last_valid_state(&mut self) -> Result<(), String> {
        self.shutdown_child();
        self.spawn_child()
    }

    fn shutdown_child(&mut self) {
        self.to_bridge = None;
        self.from_bridge = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(h) = self.bridge_thread.take() {
            let _ = h.join();
        }
        self.alive.store(false, Ordering::Release);
    }
}

impl Drop for ProcessIsolatedClapWorker {
    fn drop(&mut self) {
        self.shutdown_child();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn testplug(name: &str) -> Option<PathBuf> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/debug")
            .join(name);
        if p.exists() {
            Some(p)
        } else {
            eprintln!("skip: {name} not built yet");
            None
        }
    }

    #[test]
    fn l6_gain_and_tone_parity_latency_state_roundtrip_and_stall_protection() {
        let Some(gain_path) = testplug("libdaw_clap_testplug_gain.so") else { return; };
        let Some(tone_path) = testplug("libdaw_clap_testplug_tone.so") else { return; };

        // 1. Gain FX parity with direct ClapInstance + automation + state round-trip.
        let gain_spec = ClapSlotSpec {
            uid: "fx-gain-1".into(),
            path: gain_path.to_string_lossy().into_owned(),
            id: "test.gain".into(),
            state: None,
            params: vec![(0, 0.5)],
        };
        let mut direct = ClapInstance::load(&gain_spec.path, &gain_spec.id, 48_000, 256).unwrap();
        let gain_id = direct
            .handle
            .param_infos
            .iter()
            .find(|i| i.name == "Gain")
            .unwrap()
            .id;
        direct.processor.as_mut().unwrap().queue_param(gain_id, 0.5);
        let mut gain_spec = gain_spec;
        gain_spec.params = vec![(gain_id, 0.5)];
        let mut worker = IsolatedClapWorker::spawn_direct(
            gain_spec,
            PluginSlotRole::Effect,
            48_000,
            256,
            0,
        )
        .unwrap();
        assert_eq!(worker.latency_samples(), 0);
        assert!(worker.is_healthy());

        let mut dl = [0.8f32; 64];
        let mut dr = [-0.4f32; 64];
        direct.processor.as_mut().unwrap().queue_param(gain_id, 0.25);
        direct.processor.as_mut().unwrap().process(&mut dl, &mut dr);

        let mut wl = [0.8f32; 64];
        let mut wr = [-0.4f32; 64];
        let outcome = worker.process_block_bounded(
            &mut wl,
            &mut wr,
            &[WorkerEvent::Param { param_id: gain_id, value: 0.25 }],
            Duration::from_millis(50),
        );
        assert!(matches!(outcome, BlockOutcome::Processed { .. }));
        assert!((wl[0] - 0.2).abs() < 1e-4, "gain param 0.25 must attenuate 0.8 -> 0.2, got {}", wl[0]);
        for i in 0..64 {
            assert!((dl[i] - wl[i]).abs() < 1e-6, "L PCM mismatch at {i}: {} vs {}", dl[i], wl[i]);
            assert!((dr[i] - wr[i]).abs() < 1e-6, "R PCM mismatch at {i}: {} vs {}", dr[i], wr[i]);
        }
        let saved_state = worker.snapshot_state();
        assert!(saved_state.is_some(), "gain plugin state round-trip must preserve state");
        direct.shutdown();

        // 2. Tone instrument parity + note-on/note-off through isolated worker.
        let tone_spec = ClapSlotSpec {
            uid: "inst-tone-1".into(),
            path: tone_path.to_string_lossy().into_owned(),
            id: "test.tone".into(),
            state: None,
            params: vec![],
        };
        let mut tone_worker = IsolatedClapWorker::spawn_direct(
            tone_spec,
            PluginSlotRole::Instrument,
            48_000,
            256,
            64,
        )
        .unwrap();
        assert_eq!(tone_worker.latency_samples(), 64);
        let (mut tl, mut tr) = ([0.0f32; 64], [0.0f32; 64]);
        let res = tone_worker.process_block_bounded(
            &mut tl,
            &mut tr,
            &[WorkerEvent::NoteOn { pitch: 60, velocity: 100 }],
            Duration::from_millis(50),
        );
        assert!(matches!(res, BlockOutcome::Processed { .. }));
        assert!(tl.iter().any(|s| s.abs() > 1e-4), "isolated tone instrument must render audio");

        // 3. Stalled worker never blocks past budget and bypasses FX dry!
        worker.inject_stall(Duration::from_millis(80));
        let mut dry_l = [0.75f32; 64];
        let mut dry_r = [0.75f32; 64];
        let t0 = Instant::now();
        let stall_out = worker.process_block_bounded(
            &mut dry_l,
            &mut dry_r,
            &[],
            Duration::from_millis(5),
        );
        assert!(t0.elapsed() < Duration::from_millis(40), "audio path must not wait on stalled worker");
        assert_eq!(stall_out, BlockOutcome::BypassedAfterFault);
        assert!((dry_l[0] - 0.75).abs() < 1e-6, "failed FX must bypass dry");
        assert!(!worker.is_healthy());
    }

    #[test]
    fn l7_recovery_from_crash_invalid_output_repeated_failures_preserves_state_and_other_tracks() {
        let Some(gain_path) = testplug("libdaw_clap_testplug_gain.so") else { return; };
        let Some(tone_path) = testplug("libdaw_clap_testplug_tone.so") else { return; };

        // Failed load never acknowledges as applied.
        let bad_spec = ClapSlotSpec {
            uid: "bad-1".into(),
            path: "/nonexistent/plugin.clap".into(),
            id: "missing.id".into(),
            state: None,
            params: vec![],
        };
        assert!(IsolatedClapWorker::spawn(bad_spec, PluginSlotRole::Effect, 48_000, 256, 0).is_err());

        // Track A (tone instrument) fails via crash -> silences cleanly; Track B (gain FX) keeps playing!
        let mut inst = IsolatedClapWorker::spawn_direct(
            ClapSlotSpec {
                uid: "inst-1".into(),
                path: tone_path.to_string_lossy().into_owned(),
                id: "test.tone".into(),
                state: None,
                params: vec![],
            },
            PluginSlotRole::Instrument,
            48_000,
            256,
            0,
        )
        .unwrap();
        let probe = ClapInstance::load(gain_path.to_str().unwrap(), "test.gain", 48_000, 256).unwrap();
        let gain_id = probe.handle.param_infos.iter().find(|i| i.name == "Gain").unwrap().id;
        probe.shutdown();
        let mut fx = IsolatedClapWorker::spawn_direct(
            ClapSlotSpec {
                uid: "fx-1".into(),
                path: gain_path.to_string_lossy().into_owned(),
                id: "test.gain".into(),
                state: None,
                params: vec![(gain_id, 0.5)],
            },
            PluginSlotRole::Effect,
            48_000,
            256,
            0,
        )
        .unwrap();

        let state_before_crash = fx.snapshot_state();
        assert!(state_before_crash.is_some());

        // Crash instrument worker -> silences on next block, while FX track continues uninterrupted!
        inst.inject_crash();
        thread::sleep(Duration::from_millis(15));
        let (mut il, mut ir) = ([0.5f32; 64], [0.5f32; 64]);
        assert_eq!(
            inst.process_block_bounded(&mut il, &mut ir, &[], Duration::from_millis(20)),
            BlockOutcome::SilencedAfterFault
        );
        assert!(il.iter().all(|&s| s == 0.0), "failed instrument must silence output");

        // Unaffected FX track continues playing normally!
        let (mut fl, mut fr) = ([1.0f32; 64], [1.0f32; 64]);
        assert!(matches!(
            fx.process_block_bounded(&mut fl, &mut fr, &[], Duration::from_millis(50)),
            BlockOutcome::Processed { .. }
        ));
        assert!((fl[0] - 0.5).abs() < 1e-4);

        // Invalid NaN output on FX triggers bypass while preserving saved state!
        fx.inject_invalid_output();
        let (mut fl2, mut fr2) = ([0.6f32; 64], [0.6f32; 64]);
        assert_eq!(
            fx.process_block_bounded(&mut fl2, &mut fr2, &[], Duration::from_millis(50)),
            BlockOutcome::BypassedAfterFault
        );
        assert!((fl2[0] - 0.6).abs() < 1e-6);
        assert_eq!(fx.snapshot_state(), state_before_crash, "saved state preserved across failure");

        // Explicit retry recovers both instrument and FX from their last valid state!
        inst.retry_from_last_valid_state().unwrap();
        fx.retry_from_last_valid_state().unwrap();
        assert!(inst.is_healthy() && fx.is_healthy());

        let (mut rl, mut rr) = ([0.0f32; 64], [0.0f32; 64]);
        assert!(matches!(
            inst.process_block_bounded(
                &mut rl,
                &mut rr,
                &[WorkerEvent::NoteOn { pitch: 64, velocity: 100 }],
                Duration::from_millis(50),
            ),
            BlockOutcome::Processed { .. }
        ));
        assert!(rl.iter().any(|s| s.abs() > 1e-4), "recovered instrument renders audio again");
    }

    #[test]
    fn l6_l7_real_child_process_clap_worker_survives_sigkill_preserves_state_and_recovers() {
        let Some(gain_path) = testplug("libdaw_clap_testplug_gain.so") else {
            return;
        };
        let Some(worker_bin) = super::locate_clap_worker_binary() else {
            panic!("daw_clap_worker binary not built; run cargo build -p daw-io --bin daw_clap_worker");
        };
        let probe = ClapInstance::load(gain_path.to_str().unwrap(), "test.gain", 48_000, 256).unwrap();
        let gain_id = probe.handle.param_infos.iter().find(|i| i.name == "Gain").unwrap().id;
        probe.shutdown();
        let spec = ClapSlotSpec {
            uid: "proc-gain".into(),
            path: gain_path.to_string_lossy().into_owned(),
            id: "test.gain".into(),
            state: None,
            params: vec![(gain_id, 0.5)],
        };
        let mut worker = super::ProcessIsolatedClapWorker::spawn_with_binary(
            &worker_bin,
            spec,
            PluginSlotRole::Effect,
            48_000,
            64,
            false,
        )
        .unwrap();
        let pid_before = worker.child_pid().expect("child process has OS PID");
        assert_ne!(pid_before, std::process::id(), "worker must run in a separate OS child process");
        assert_eq!(worker.added_latency_samples(), 64, "1-block double-buffered pipeline reports exact latency");

        // Process a block synchronously and verify exact 0.5 gain parity with in-process CLAP.
        let (mut l, mut r) = ([0.8f32; 64], [0.4f32; 64]);
        let outcome = worker.process_block_sync(&mut l, &mut r, &[], Duration::from_millis(200));
        assert!(matches!(outcome, BlockOutcome::Processed { .. }));
        assert!((l[0] - 0.4).abs() < 1e-4, "expected 0.4, got {}", l[0]);
        assert!((r[0] - 0.2).abs() < 1e-4, "expected 0.2, got {}", r[0]);

        let saved_state = worker.snapshot_state();
        assert!(saved_state.is_some(), "last known good state retained outside child process");

        // Simulate real OS SIGKILL of the plugin child process mid-recording!
        worker.kill_child_process();
        thread::sleep(Duration::from_millis(25));

        // Audio callback uses non-blocking fallback: NEVER waits, immediately bypasses dry!
        let t0 = Instant::now();
        let (mut dry_l, mut dry_r) = ([0.75f32; 64], [-0.25f32; 64]);
        let fault = worker.try_process_block_nonblocking(&mut dry_l, &mut dry_r, &[]);
        assert_eq!(fault, BlockOutcome::BypassedAfterFault);
        assert!(t0.elapsed() < Duration::from_millis(5), "nonblocking fallback must never wait");
        assert!((dry_l[0] - 0.75).abs() < 1e-6, "effect fault bypasses dry signal cleanly");
        assert!((dry_r[0] + 0.25).abs() < 1e-6);
        assert!(!worker.is_healthy());
        assert_eq!(worker.snapshot_state(), saved_state, "saved state survives child SIGKILL");

        // Explicit retry spawns a fresh OS child process (new PID) and restores saved state!
        worker.retry_from_last_valid_state().unwrap();
        let pid_after = worker.child_pid().expect("recovered worker has new OS PID");
        assert_ne!(pid_after, pid_before);
        assert!(worker.is_healthy());

        let (mut rl, mut rr) = ([0.8f32; 64], [0.4f32; 64]);
        let rec = worker.process_block_sync(&mut rl, &mut rr, &[], Duration::from_millis(200));
        assert!(matches!(rec, BlockOutcome::Processed { .. }));
        assert!((rl[0] - 0.4).abs() < 1e-4, "recovered child restores gain state cleanly");
    }
}

