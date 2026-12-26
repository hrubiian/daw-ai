//! CLAP plugin hosting (effects + instruments) built on clack-host.
//!
//! Lifecycle: `ClapInstance::load` (any non-RT thread) → split into a
//! main-thread `ClapHandle` (params/state/deactivation; must stay on the
//! creating thread) and a `Send` `ClapProcessor` that the mixer drives on
//! the RT thread. Processors are returned to their creating thread for
//! teardown — never dropped on the RT thread.

use clack_extensions::params::{ParamInfoBuffer, ParamInfoFlags, PluginParams};
use clack_extensions::state::{PluginState, HostState, HostStateImpl};
use clack_extensions::audio_ports::{PluginAudioPorts, AudioPortInfoBuffer};
use clack_extensions::gui::{PluginGui, HostGui, HostGuiImpl, GuiConfiguration, GuiApiType, GuiSize, Window as ClapGuiWindow};
use clack_extensions::timer::{HostTimer, HostTimerImpl, PluginTimer, TimerId};
#[cfg(unix)]
use clack_extensions::posix_fd::{FdFlags, HostPosixFd, HostPosixFdImpl, PluginPosixFd};
use clack_extensions::params::{HostParams, HostParamsImplShared, HostParamsImplMainThread, ParamRescanFlags, ParamClearFlags};
use clack_extensions::thread_check::{HostThreadCheck, HostThreadCheckImpl};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread::ThreadId;
use clack_host::events::{UnknownEvent, EventHeader};
use clack_host::events::io::{OutputEventBuffer, TryPushError};
use clack_host::events::event_types::{
    NoteOffEvent, NoteOnEvent, ParamGestureBeginEvent, ParamGestureEndEvent, ParamValueEvent,
    TransportEvent, TransportFlags,
};
use clack_host::events::Match;
use clack_host::utils::Cookie;
use clack_host::prelude::*;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::flow;

/// Max frames per process call — matches the mixer's block cap.
const CLAP_MAX_FRAMES: u32 = 8192;
/// Most channels accepted on one plugin audio port.
const MAX_PORT_CHANNELS: usize = 64;
/// Most audio ports accepted on one side of a plugin.
const MAX_AUDIO_PORTS: u32 = 64;

pub static DROPPED_CLAP_EVENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static CLAP_PROCESS_ERRORS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const MAX_INPUT_EVENTS: u32 = 512;

// ── Host handler boilerplate ──────────────────────────────────────────────────

thread_local! {
    static IN_AUDIO_PROCESS: Cell<bool> = const { Cell::new(false) };
}

struct AudioThreadGuard(bool);

impl AudioThreadGuard {
    fn enter() -> Self {
        let prev = IN_AUDIO_PROCESS.with(|flag| flag.replace(true));
        Self(prev)
    }
}

impl Drop for AudioThreadGuard {
    fn drop(&mut self) {
        IN_AUDIO_PROCESS.with(|flag| flag.set(self.0));
    }
}

pub struct DawClapShared {
    allow_gui: bool,
    main_thread_id: ThreadId,
    callback: AtomicBool,
    gui_action: AtomicU8,
    pending_resize: AtomicU64,
    dirty: Arc<AtomicBool>,
    gesture_depth: Arc<AtomicU32>,
}

impl DawClapShared {
    fn new(allow_gui: bool) -> Self {
        Self {
            allow_gui,
            main_thread_id: std::thread::current().id(),
            callback: AtomicBool::new(false),
            gui_action: AtomicU8::new(0),
            pending_resize: AtomicU64::new(0),
            dirty: Arc::new(AtomicBool::new(false)),
            gesture_depth: Arc::new(AtomicU32::new(0)),
        }
    }
}

impl<'a> SharedHandler<'a> for DawClapShared {
    fn request_restart(&self) {
        eprintln!("clap: plugin requested restart (ignored this slice)");
    }
    fn request_process(&self) {}
    fn request_callback(&self) { self.callback.store(true, Ordering::Release); }
}

impl HostThreadCheckImpl for DawClapShared {
    fn is_main_thread(&self) -> bool {
        std::thread::current().id() == self.main_thread_id
    }
    fn is_audio_thread(&self) -> bool {
        IN_AUDIO_PROCESS.with(Cell::get)
    }
}

impl HostGuiImpl for DawClapShared {
    fn resize_hints_changed(&self) {}
    fn request_resize(&self, size: GuiSize) -> Result<(), HostError> {
        if size.width == 0 || size.height == 0 {
            return Err(HostError::Message("invalid zero GUI size"));
        }
        let packed = (u64::from(size.width) << 32) | u64::from(size.height);
        self.pending_resize.store(packed, Ordering::Release);
        Ok(())
    }
    fn request_show(&self) -> Result<(), HostError> { self.gui_action.store(1, Ordering::Release); Ok(()) }
    fn request_hide(&self) -> Result<(), HostError> { self.gui_action.store(2, Ordering::Release); Ok(()) }
    fn closed(&self, destroyed: bool) { self.gui_action.store(if destroyed { 3 } else { 2 }, Ordering::Release); }
}
impl HostParamsImplShared for DawClapShared {
    fn request_flush(&self) { self.dirty.store(true, Ordering::Release); }
}

#[derive(Default)]
pub struct DawClapMainThread<'a> {
    plugin: Option<InitializedPluginHandle<'a>>,
    params: Option<PluginParams>,
    state: Option<PluginState>,
    timers: Vec<(TimerId, Duration, Instant)>,
    next_timer: u32,
    #[cfg(unix)]
    fds: Vec<(std::os::unix::io::RawFd, FdFlags)>,
    dirty: bool,
}
impl<'a> MainThreadHandler<'a> for DawClapMainThread<'a> {
    fn initialized(&mut self, instance: InitializedPluginHandle<'a>) {
        self.params = instance.get_extension();
        self.state = instance.get_extension();
        self.plugin = Some(instance);
    }
}

impl HostTimerImpl for DawClapMainThread<'_> {
    fn register_timer(&mut self, period_ms: u32) -> Result<TimerId, HostError> {
        self.next_timer = self.next_timer.wrapping_add(1);
        let id = TimerId(self.next_timer);
        self.timers.push((id, Duration::from_millis(period_ms.max(10) as u64), Instant::now()));
        Ok(id)
    }
    fn unregister_timer(&mut self, id: TimerId) -> Result<(), HostError> {
        self.timers.retain(|t| t.0 != id); Ok(())
    }
}
#[cfg(unix)]
impl HostPosixFdImpl for DawClapMainThread<'_> {
    fn register_fd(&mut self, fd: std::os::unix::io::RawFd, flags: FdFlags) -> Result<(), HostError> {
        if let Some(entry) = self.fds.iter_mut().find(|(existing, _)| *existing == fd) {
            entry.1 = flags;
        } else {
            self.fds.push((fd, flags));
        }
        Ok(())
    }
    fn modify_fd(&mut self, fd: std::os::unix::io::RawFd, flags: FdFlags) -> Result<(), HostError> {
        if let Some(entry) = self.fds.iter_mut().find(|(existing, _)| *existing == fd) {
            entry.1 = flags;
            Ok(())
        } else {
            Err(HostError::Message("unregistered file descriptor"))
        }
    }
    fn unregister_fd(&mut self, fd: std::os::unix::io::RawFd) -> Result<(), HostError> {
        self.fds.retain(|(existing, _)| *existing != fd);
        Ok(())
    }
}
impl HostParamsImplMainThread for DawClapMainThread<'_> {
    fn rescan(&mut self, _flags: ParamRescanFlags) { self.dirty = true; }
    fn clear(&mut self, _id: ClapId, _flags: ParamClearFlags) {}
}
impl HostStateImpl for DawClapMainThread<'_> {
    fn mark_dirty(&mut self) { self.dirty = true; }
}

pub struct DawClapHost;
impl HostHandlers for DawClapHost {
    type Shared<'a> = DawClapShared;
    type MainThread<'a> = DawClapMainThread<'a>;
    type AudioProcessor<'a> = ();
    fn declare_extensions(builder: &mut HostExtensions<Self>, shared: &Self::Shared<'_>) {
        builder
            .register::<HostParams>()
            .register::<HostState>()
            .register::<HostThreadCheck>();
        // Only live interactive frontends service native UI, timers, and FD callbacks.
        if shared.allow_gui {
            builder.register::<HostGui>().register::<HostTimer>();
            #[cfg(unix)]
            builder.register::<HostPosixFd>();
        }
    }
}

fn host_info() -> HostInfo {
    HostInfo::new("daw-ai", "daw-ai", "https://github.com/hrubiian/daw-ai", env!("CARGO_PKG_VERSION"))
        .expect("static host info")
}

// ── Discovery ─────────────────────────────────────────────────────────────────

/// One plugin found during discovery.
#[derive(Debug, Clone)]
pub struct ClapPluginDesc {
    pub path: String,
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub features: Vec<String>,
    pub is_instrument: bool,
    pub is_effect: bool,
}

/// Standard CLAP locations, explicit overrides, and known builds
/// in the checkout that produced daw-ai.
pub fn standard_paths() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(p) = std::env::var("CLAP_PATH") {
        v.extend(std::env::split_paths(&p));
    }
    if let Ok(executable) = std::env::current_exe() {
        for location in [checkout_model_m_root(&executable), checkout_faust_kit(&executable)]
            .into_iter()
            .flatten()
        {
            if !v.contains(&location) {
                v.push(location);
            }
        }
    }
    #[cfg(windows)]
    {
        if let Some(common) = std::env::var_os("CommonProgramFiles") {
            v.push(PathBuf::from(common).join("CLAP"));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            v.push(PathBuf::from(local).join("Programs/Common/CLAP"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            v.push(PathBuf::from(home).join("Library/Audio/Plug-Ins/CLAP"));
        }
        v.push(PathBuf::from("/Library/Audio/Plug-Ins/CLAP"));
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if let Some(home) = std::env::var_os("HOME") {
            v.push(PathBuf::from(home).join(".clap"));
        }
        v.push(PathBuf::from("/usr/lib/clap"));
        v.push(PathBuf::from("/usr/local/lib/clap"));
    }
    v
}

fn checkout_model_m_root(executable: &std::path::Path) -> Option<PathBuf> {
    // The executable, not the project file or working directory, selects the
    // checkout. This is the dedicated output of the local Model-M builder.
    let checkout = development_checkout(executable)?;
    if !checkout.join("plugins/flow-model-m/build.py").is_file() {
        return None;
    }
    let root = checkout.join("outputs/model-m/clap").canonicalize().ok()?;
    (root.starts_with(checkout) && root.join("Model-M.clap").is_file()).then_some(root)
}

fn checkout_faust_kit(executable: &Path) -> Option<PathBuf> {
    let checkout = development_checkout(executable)?;
    if !checkout.join("plugins/faust-drums/build.sh").is_file() {
        return None;
    }
    let bundle = checkout.join("outputs/faust-drums/West-African-Drum-Kit.clap");
    (bundle.is_file() && bundle.canonicalize().ok()? == bundle).then_some(bundle)
}

fn development_checkout(executable: &Path) -> Option<&Path> {
    let profile = executable.parent()?;
    let target = profile.parent()?;
    if target.file_name()? != "target"
        || !matches!(profile.file_name()?.to_str()?, "debug" | "release")
    {
        return None;
    }
    target.parent()
}

pub fn discover() -> Vec<ClapPluginDesc> {
    let mut plugins = discover_in(&standard_paths());
    if let Some(root) = flow::library_dir() {
        if let Ok(entries) = std::fs::read_dir(&root) {
            for file in entries.flatten().map(|entry| entry.path()) {
                if flow::is_fmx(&file)
                    && file.to_str().is_some_and(|p| is_trusted_plugin_path(p, std::slice::from_ref(&root)))
                {
                    scan_bundle(&file, &mut plugins);
                }
            }
        }
    }
    sort_and_deduplicate(&mut plugins);
    plugins
}

/// This computer's copy of a plugin whose saved path does not exist here. Songs
/// come from computers that keep plugins in other folders.
pub fn installed_copy(path: &Path) -> Option<PathBuf> {
    copy_in(path.file_name()?, standard_paths().into_iter().chain(flow::library_dir()))
}

fn copy_in(name: &std::ffi::OsStr, folders: impl Iterator<Item = PathBuf>) -> Option<PathBuf> {
    folders.into_iter().find_map(|folder| {
        // Some makers put their plugins in a folder of their own.
        let inner = std::fs::read_dir(&folder).into_iter().flatten().flatten().map(|entry| entry.path().join(name));
        std::iter::once(folder.join(name)).chain(inner).find(|path| path.exists())
    })
}

pub fn is_available_plugin_path(path: &str) -> bool {
    if flow::is_fmx(Path::new(path)) {
        return flow::library_dir().is_some_and(|root| is_trusted_plugin_path(path, &[root]));
    }
    is_trusted_plugin_path(path, &standard_paths())
}

/// True if `path` resolves (symlinks followed) to a file inside one of
/// `roots`, which may also name individual allowed files. Project files are
/// shareable and LLM-editable, so a slot's `path`
/// is untrusted input: loading it unchecked would `dlopen` (and run the
/// constructors of) any shared library named in a downloaded song.
pub fn is_trusted_plugin_path(path: &str, roots: &[PathBuf]) -> bool {
    let Ok(real) = std::fs::canonicalize(path) else { return false };
    if !real.is_file() {
        return false;
    }
    roots
        .iter()
        .filter_map(|r| std::fs::canonicalize(r).ok())
        .any(|root| real.starts_with(root))
}

/// Scan explicit bundles and search directories for their plugin descriptors.
/// Unloadable files are skipped silently.
pub fn discover_in(paths: &[PathBuf]) -> Vec<ClapPluginDesc> {
    let mut out = Vec::new();
    for root in paths {
        if root.is_file() {
            if is_clap_bundle(root) {
                scan_bundle(root, &mut out);
            }
            continue;
        }
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if is_clap_bundle(&p) {
                    scan_bundle(&p, &mut out);
                }
            }
        }
    }
    sort_and_deduplicate(&mut out);
    out
}

fn is_clap_bundle(path: &Path) -> bool {
    path.extension().is_some_and(|x| x == "clap" || x == "so")
}

fn sort_and_deduplicate(out: &mut Vec<ClapPluginDesc>) {
    // The same plugin can appear at several paths (e.g. a build dir and its
    // deps/ copies) — keep the first occurrence of each plugin id.
    out.sort_by(|a, b| a.name.cmp(&b.name));
    let mut seen = std::collections::HashSet::new();
    out.retain(|d| seen.insert(d.id.clone()));
}

fn load_entry(path: &Path) -> Result<PluginEntry, String> {
    if flow::is_fmx(path) {
        return flow::load_entry(path).map_err(|error| format!("{error:#}"));
    }
    // SAFETY: loading a plugin dylib runs its constructors — inherent to
    // CLAP hosting; paths come from the user's plugin directories.
    unsafe { PluginEntry::load(path) }.map_err(|error| error.to_string())
}

fn scan_bundle(path: &Path, out: &mut Vec<ClapPluginDesc>) {
    let Ok(entry) = load_entry(path) else { return };
    let Some(factory) = entry.get_plugin_factory() else { return };
    for d in factory.plugin_descriptors() {
        let (Some(id), Some(name)) = (d.id(), d.name()) else { continue };
        let feats: Vec<String> = d
            .features()
            .map(|f| f.to_string_lossy().to_string())
            .collect();
        out.push(ClapPluginDesc {
            path: path.to_string_lossy().to_string(),
            id: id.to_string_lossy().to_string(),
            name: name.to_string_lossy().to_string(),
            vendor: d
                .vendor()
                .map(|v| v.to_string_lossy().to_string())
                .unwrap_or_default(),
            is_instrument: feats.iter().any(|f| f == "instrument"),
            is_effect: feats.iter().any(|f| f == "audio-effect" || f == "audio_effect"),
            features: feats,
        });
    }
}

// ── Param metadata ────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct ClapParamInfo {
    pub id: u32,
    pub name: String,
    pub min: f64,
    pub max: f64,
    pub default: f64,
    pub stepped: bool,
    pub readonly: bool,
}

/// Metadata sent from the relay thread to the UI when a CLAP slot loads.
#[derive(Debug, Clone)]
pub struct ClapSlotMeta {
    pub uid: String,
    pub name: String,
    pub params: Vec<ClapParamInfo>,
    pub has_editor: bool,
}

/// Live parameter/state snapshot pushed from a running native CLAP editor.
#[derive(Debug, Clone)]
pub struct ClapGuiUpdate {
    pub uid: String,
    pub state: Option<Vec<u8>>,
    pub params: Vec<(u32, f64)>,
}

// ── Spec for building instances (sequencer → relay / exporter) ───────────────

/// Everything needed to (re)build one plugin instance from the project.
#[derive(Debug, Clone)]
pub struct ClapSlotSpec {
    pub uid: String,
    pub path: String,
    pub id: String,
    /// Raw state blob (already base64-decoded).
    pub state: Option<Vec<u8>>,
    pub params: Vec<(u32, f64)>,
}

/// The opaque chunk of an FXP "FPCh" preset file (the layout Surge XT's
/// `.fxp` patches use): `CcnK` at 0, `FPCh` at 8, big-endian chunk size at
/// 56, chunk data from 60. Loading that chunk as plugin state loads the patch.
pub fn fxp_chunk(bytes: &[u8]) -> Result<&[u8], String> {
    if bytes.len() < 60 || &bytes[0..4] != b"CcnK" {
        return Err("not an FXP preset file".into());
    }
    if &bytes[8..12] != b"FPCh" {
        return Err("FXP preset has no opaque chunk (only FPCh presets are supported)".into());
    }
    let size = u32::from_be_bytes([bytes[56], bytes[57], bytes[58], bytes[59]]) as usize;
    bytes.get(60..60usize.saturating_add(size)).ok_or_else(|| "FXP chunk size runs past the end of the file".into())
}

/// What identifies a running plugin instance for reuse across live edits:
/// its bundle, plugin id and saved state. Param overrides are left out
/// (they're applied to a running instance as parameter changes); a new
/// state (e.g. a loaded patch) requires rebuilding the instance.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SlotFingerprint {
    pub path: String,
    pub id: String,
    pub state_digest: Option<u64>,
}

pub fn state_digest(blob: Option<&[u8]>) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    blob.map(|bytes| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut h);
        h.finish()
    })
}

pub fn slot_fingerprint(spec: &ClapSlotSpec) -> SlotFingerprint {
    SlotFingerprint {
        path: spec.path.clone(),
        id: spec.id.clone(),
        state_digest: state_digest(spec.state.as_deref()),
    }
}

/// All CLAP slots in a project, decoded and ready to instantiate.
pub fn slot_specs(project: &crate::project::Project) -> Vec<ClapSlotSpec> {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut out = Vec::new();
    let mut push = |s: &crate::project::ClapSlot| {
        let mut params: Vec<(u32, f64)> = s
            .params
            .iter()
            .filter_map(|(k, v)| k.parse::<u32>().ok().map(|id| (id, *v)))
            .collect();
        params.sort_unstable_by_key(|(id, _)| *id);
        out.push(ClapSlotSpec {
            uid: s.uid.clone(),
            path: s.path.clone(),
            id: s.id.clone(),
            state: s.state.as_deref().and_then(|b| b64.decode(b).ok()),
            params,
        });
    };
    for t in &project.tracks {
        if let crate::project::Instrument::Clap(s) = &t.instrument {
            push(s);
        }
        for s in &t.clap_fx {
            push(s);
        }
    }
    out
}

// ── Live instance ─────────────────────────────────────────────────────────────

/// Main-thread half: keep on the creating thread.
pub struct ClapHandle {
    instance: PluginInstance<DawClapHost>,
    pub name: String,
    pub param_infos: Vec<ClapParamInfo>,
    gui_created: bool,
}

/// RT half: drives audio. `Send`; owned by the Mixer while live.
pub struct ClapProcessor {
    /// `Some` until the processor is stopped or dropped.
    started: Option<clack_host::process::StartedPluginAudioProcessor<DawClapHost>>,
    events_in: EventBuffer,
    ports_in: AudioPorts,
    ports_out: AudioPorts,
    /// One buffer per channel of every declared port, because plugins may read any
    /// of them (LSP's sidechain plugins crash on a missing one). Port 0 is the main
    /// bus; other inputs stay silent and other outputs are not used.
    buf_in: Vec<Vec<Vec<f32>>>,
    buf_out: Vec<Vec<Vec<f32>>>,
    frames: usize,
    steady: u64,
    dirty: Arc<AtomicBool>,
    gesture_depth: Arc<AtomicU32>,
    tempo: Option<f64>,
    time_signature: [u8; 2],
    sample_rate: f64,
    pub process_failed: bool,
}

/// A processor can be dropped without `deactivate`, together with the mixer of a
/// stalled audio stream. Stop it here: plugins expect that on the audio thread,
/// and the handle would otherwise do it later on the main thread.
impl Drop for ClapProcessor {
    fn drop(&mut self) {
        if let Some(started) = self.started.take() {
            let _audio_thread = AudioThreadGuard::enter();
            drop(started.stop_processing());
        }
    }
}

impl std::fmt::Debug for ClapProcessor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ClapProcessor")
    }
}

/// A loaded, activated plugin (both halves together, pre-split).
pub struct ClapInstance {
    pub handle: ClapHandle,
    pub processor: Option<ClapProcessor>,
}

impl ClapInstance {
    /// Load a bundle, instantiate `plugin_id`, activate at `sample_rate`,
    /// start processing, and read param metadata. Errors are stringly —
    /// callers report them on the status line.
    pub fn load(
        path: &str,
        plugin_id: &str,
        sample_rate: u32,
        max_frames: u32,
    ) -> Result<Self, String> {
        Self::load_with_editor(path, plugin_id, sample_rate, max_frames, false)
    }

    fn load_with_editor(path: &str, plugin_id: &str, sample_rate: u32, max_frames: u32, allow_gui: bool) -> Result<Self, String> {
        let entry = load_entry(Path::new(path)).map_err(|e| format!("load {path}: {e}"))?;
        // Display name from the bundle's descriptor (fall back to the id).
        let name = entry
            .get_plugin_factory()
            .and_then(|f| {
                f.plugin_descriptors()
                    .find(|d| d.id().is_some_and(|i| i.to_string_lossy() == plugin_id))
                    .and_then(|d| d.name().map(|n| n.to_string_lossy().to_string()))
            })
            .unwrap_or_else(|| plugin_id.to_string());
        let id_c = CString::new(plugin_id).map_err(|_| "bad plugin id".to_string())?;
        let mut instance = PluginInstance::<DawClapHost>::new(
            |_| DawClapShared::new(allow_gui),
            |_| DawClapMainThread::default(),
            &entry,
            &id_c,
            &host_info(),
        )
        .map_err(|e| format!("instantiate {plugin_id}: {e}"))?;

        let (input_ports, output_ports) = {
            let mut plugin = instance.plugin_handle();
            if let Some(ports) = plugin.get_extension::<PluginAudioPorts>() {
                let mut channels = |input| -> Result<Vec<usize>, String> {
                    let count = ports.count(&mut plugin, input);
                    if count > MAX_AUDIO_PORTS { return Err(format!("unsupported CLAP audio port count: {count}")); }
                    (0..count).map(|index| {
                        let mut buffer = AudioPortInfoBuffer::new();
                        let n = ports.get(&mut plugin, index, input, &mut buffer).ok_or("missing CLAP audio port")?.channel_count as usize;
                        let supported = if index == 0 { 1..=2 } else { 0..=MAX_PORT_CHANNELS };
                        if !supported.contains(&n) { return Err(format!("unsupported CLAP channel count: {n}")); }
                        Ok(n)
                    }).collect()
                };
                (channels(true)?, channels(false)?)
            } else { (vec![2], vec![2]) }
        };
        if output_ports.is_empty() { return Err("CLAP plugin has no audio output".into()); }

        let config = PluginAudioConfiguration {
            sample_rate: sample_rate as f64,
            min_frames_count: 1,
            max_frames_count: max_frames.min(CLAP_MAX_FRAMES),
        };
        let stopped = instance
            .activate(|_, _| (), config)
            .map_err(|e| format!("activate {plugin_id}: {e}"))?;
        let started = {
            let _audio_thread = AudioThreadGuard::enter();
            stopped
                .start_processing()
                .map_err(|e| format!("start {plugin_id}: {e}"))?
        };

        // Param metadata (main thread).
        let mut param_infos = Vec::new();
        let params_ext = instance.access_handler(|mt: &DawClapMainThread| mt.params);
        if let Some(params) = params_ext {
            let mut handle = instance.plugin_handle();
            let count = params.count(&mut handle);
            let mut buf = ParamInfoBuffer::new();
            for i in 0..count {
                if let Some(info) = params.get_info(&mut handle, i, &mut buf) {
                    param_infos.push(ClapParamInfo {
                        id: info.id.into(),
                        name: String::from_utf8_lossy(info.name).to_string(),
                        min: info.min_value,
                        max: info.max_value,
                        default: info.default_value,
                        stepped: info.flags.contains(ParamInfoFlags::IS_STEPPED),
                        readonly: info.flags.contains(ParamInfoFlags::IS_READONLY),
                    });
                }
            }
        }

        let dirty = instance.access_shared_handler(|s| Arc::clone(&s.dirty));
        let gesture_depth = instance.access_shared_handler(|s| Arc::clone(&s.gesture_depth));
        let frames = max_frames.min(CLAP_MAX_FRAMES) as usize;
        Ok(ClapInstance {
            handle: ClapHandle { instance, name, param_infos, gui_created: false },
            processor: Some(ClapProcessor {
                started: Some(started),
                events_in: EventBuffer::with_capacity(MAX_INPUT_EVENTS as usize),
                // Never empty: some instruments look at an input they do not declare.
                ports_in: AudioPorts::with_capacity(input_ports.iter().sum::<usize>().max(2), input_ports.len().max(1)),
                ports_out: AudioPorts::with_capacity(output_ports.iter().sum(), output_ports.len()),
                buf_in: port_buffers(&input_ports, frames),
                buf_out: port_buffers(&output_ports, frames),
                frames,
                steady: 0,
                dirty,
                gesture_depth,
                tempo: None,
                time_signature: [4, 4],
                sample_rate: sample_rate as f64,
                process_failed: false,
            }),
        })
    }

    /// Build from a slot spec: load, then apply state + param overrides.
    /// The spec comes from a project file, so its path must lie inside the
    /// standard CLAP search paths (`$CLAP_PATH`, `~/.clap`, `/usr/lib/clap`…).
    pub fn from_spec(spec: &ClapSlotSpec, sample_rate: u32) -> Result<Self, String> {
        Self::from_spec_with_editor(spec, sample_rate, false)
    }

    pub fn from_live_spec(spec: &ClapSlotSpec, sample_rate: u32) -> Result<Self, String> {
        Self::from_spec_with_editor(spec, sample_rate, true)
    }

    fn from_spec_with_editor(spec: &ClapSlotSpec, sample_rate: u32, allow_gui: bool) -> Result<Self, String> {
        if !is_available_plugin_path(&spec.path) {
            return Err(format!(
                "refusing to load {}: missing or outside the installed plugin directories",
                spec.path
            ));
        }
        let mut inst = Self::load_with_editor(&spec.path, &spec.id, sample_rate, CLAP_MAX_FRAMES, allow_gui)?;
        if let Some(blob) = &spec.state {
            if let Err(e) = inst.handle.load_state(blob) {
                inst.shutdown();
                return Err(format!("clap {}: state load failed: {e}", spec.uid));
            }
        }
        inst.queue_params(&spec.params);
        Ok(inst)
    }

    /// Queue saved parameter values. After a session with the plugin's own editor
    /// the song holds every parameter, often more than the event queue does, but
    /// the loaded state already contains them. Send only what differs.
    fn queue_params(&mut self, params: &[(u32, f64)]) {
        for &(id, value) in params {
            let current = self.handle.param_value(id);
            if current.is_some_and(|now| (now - value).abs() <= 1e-6) {
                continue;
            }
            if let Some(p) = self.processor.as_mut() {
                p.queue_param(id, value);
            }
        }
    }

    /// Stop, deactivate, and drop everything (call on the creating thread).
    pub fn shutdown(mut self) {
        if let Some(p) = self.processor.take() {
            self.handle.deactivate(p);
        }
    }
}

impl ClapHandle {
    /// Service main-thread callbacks, GUI timers, and POSIX FDs from the frontend's pump.
    pub fn pump(&mut self) -> bool {
        if self.instance.access_shared_handler(|s| s.callback.swap(false, Ordering::AcqRel)) {
            self.instance.call_on_main_thread_callback();
        }
        let due = self.instance.access_handler_mut(|mt| {
            let now = Instant::now();
            mt.timers.iter_mut().filter_map(|(id, period, last)| {
                if now.duration_since(*last) >= *period { *last = now; Some(*id) } else { None }
            }).collect::<Vec<_>>()
        });
        #[cfg(unix)]
        let ready_fds = {
            let registered = self.instance.access_handler(|mt: &DawClapMainThread| mt.fds.clone());
            poll_ready_fds(&registered)
        };
        if let Some(timer) = self.instance.plugin_handle().get_extension::<PluginTimer>() {
            for id in due {
                let still_registered = self
                    .instance
                    .access_handler(|mt: &DawClapMainThread| mt.timers.iter().any(|t| t.0 == id));
                if still_registered {
                    let mut plugin = self.instance.plugin_handle();
                    timer.on_timer(&mut plugin, id);
                }
            }
        }
        #[cfg(unix)]
        if !ready_fds.is_empty() {
            if let Some(posix_fd) = self.instance.plugin_handle().get_extension::<PluginPosixFd>() {
                for (fd, flags) in ready_fds {
                    let still_registered = self
                        .instance
                        .access_handler(|mt: &DawClapMainThread| mt.fds.iter().any(|(existing, _)| *existing == fd));
                    if still_registered {
                        let mut plugin = self.instance.plugin_handle();
                        posix_fd.on_fd(&mut plugin, fd, flags);
                    }
                }
            }
        }
        let action = self.instance.access_shared_handler(|s| s.gui_action.swap(0, Ordering::AcqRel));
        match action {
            1 => { let _ = self.show_editor(); },
            2 => self.hide_editor(),
            3 => self.close_editor(),
            _ => {}
        }
        let dirty = self.instance.access_shared_handler(|s| s.dirty.swap(false, Ordering::AcqRel));
        self.instance.access_handler_mut(|mt| std::mem::take(&mut mt.dirty)) || dirty
    }

    fn platform_gui_api() -> GuiApiType<'static> {
        if cfg!(target_os = "windows") {
            GuiApiType::WIN32
        } else if cfg!(target_os = "macos") {
            GuiApiType::COCOA
        } else {
            GuiApiType::X11
        }
    }

    pub fn supports_embedded_editor(&mut self) -> bool {
        let mut plugin = self.instance.plugin_handle();
        let Some(gui) = plugin.get_extension::<PluginGui>() else { return false };
        gui.is_api_supported(&mut plugin, GuiConfiguration { api_type: Self::platform_gui_api(), is_floating: false })
    }

    pub fn supports_floating_editor(&mut self) -> bool {
        let mut plugin = self.instance.plugin_handle();
        let Some(gui) = plugin.get_extension::<PluginGui>() else { return false };
        gui.is_api_supported(&mut plugin, GuiConfiguration { api_type: Self::platform_gui_api(), is_floating: true })
    }

    pub fn has_editor(&mut self) -> bool {
        self.supports_embedded_editor() || self.supports_floating_editor()
    }

    pub fn is_editor_open(&self) -> bool {
        self.gui_created
    }

    pub fn in_param_gesture(&self) -> bool {
        self.instance
            .access_shared_handler(|s| s.gesture_depth.load(Ordering::Acquire) > 0)
    }

    pub fn create_embedded_editor(&mut self) -> Result<(u32, u32, bool), String> {
        let mut plugin = self.instance.plugin_handle();
        let gui = plugin.get_extension::<PluginGui>().ok_or("plugin has no native editor")?;
        let config = GuiConfiguration { api_type: Self::platform_gui_api(), is_floating: false };
        if !gui.is_api_supported(&mut plugin, config) {
            return Err("plugin does not support an embedded editor on this desktop".into());
        }
        if !self.gui_created {
            gui.create(&mut plugin, config).map_err(|e| e.to_string())?;
            self.gui_created = true;
            let _ = gui.set_scale(&mut plugin, 1.0);
        }
        let size = gui.get_size(&mut plugin).unwrap_or(GuiSize { width: 800, height: 600 });
        let can_resize = gui.can_resize(&mut plugin);
        Ok((size.width.max(200), size.height.max(120), can_resize))
    }

    pub fn set_editor_parent_x11(&mut self, xid: u64) -> Result<(), String> {
        let res = {
            let mut plugin = self.instance.plugin_handle();
            let gui = plugin.get_extension::<PluginGui>().ok_or("plugin has no native editor")?;
            let window = ClapGuiWindow::from_x11_handle(xid as _);
            // SAFETY: Caller guarantees `xid` is a live X11 window until `close_editor()`.
            unsafe { gui.set_parent(&mut plugin, window) }.map_err(|e| e.to_string())?;
            let _ = gui.show(&mut plugin);
            Ok(())
        };
        if res.is_err() {
            self.close_editor();
        }
        res
    }

    pub fn resize_editor(&mut self, width: u32, height: u32) -> Option<(u32, u32)> {
        if !self.gui_created {
            return None;
        }
        let mut plugin = self.instance.plugin_handle();
        let gui = plugin.get_extension::<PluginGui>()?;
        let req = GuiSize { width, height };
        let adjusted = gui.adjust_size(&mut plugin, req).unwrap_or(req);
        gui.set_size(&mut plugin, adjusted).ok()?;
        Some((adjusted.width, adjusted.height))
    }

    pub fn take_pending_resize(&self) -> Option<(u32, u32)> {
        let packed = self.instance.access_shared_handler(|s| s.pending_resize.swap(0, Ordering::AcqRel));
        if packed == 0 {
            None
        } else {
            Some(((packed >> 32) as u32, packed as u32))
        }
    }

    pub fn snapshot_params(&mut self) -> Vec<(u32, f64)> {
        let ids: Vec<u32> = self
            .param_infos
            .iter()
            .filter(|info| !info.readonly)
            .map(|info| info.id)
            .collect();
        let mut out: Vec<(u32, f64)> = ids
            .into_iter()
            .filter_map(|id| self.param_value(id).filter(|v| v.is_finite()).map(|val| (id, val)))
            .collect();
        out.sort_unstable_by_key(|(id, _)| *id);
        out
    }

    pub fn show_editor(&mut self) -> Result<(), String> {
        let mut plugin = self.instance.plugin_handle();
        let gui = plugin.get_extension::<PluginGui>().ok_or("plugin has no native editor")?;
        if !self.gui_created {
            let config = GuiConfiguration { api_type: Self::platform_gui_api(), is_floating: true };
            if !gui.is_api_supported(&mut plugin, config) { return Err("plugin does not support a floating editor on this desktop".into()); }
            gui.create(&mut plugin, config).map_err(|e| e.to_string())?;
            self.gui_created = true;
            let title = CString::new(format!("daw-ai · {}", self.name)).map_err(|e| e.to_string())?;
            gui.suggest_title(&mut plugin, &title);
        }
        gui.show(&mut plugin).map_err(|e| e.to_string())
    }

    pub fn hide_editor(&mut self) {
        if self.gui_created {
            let mut plugin = self.instance.plugin_handle();
            if let Some(gui) = plugin.get_extension::<PluginGui>() { let _ = gui.hide(&mut plugin); }
        }
    }

    pub fn close_editor(&mut self) {
        if self.gui_created {
            let mut plugin = self.instance.plugin_handle();
            if let Some(gui) = plugin.get_extension::<PluginGui>() { gui.destroy(&mut plugin); }
            self.gui_created = false;
        }
    }

    pub fn collect_state(&mut self) -> Option<Vec<u8>> {
        let state = self.instance.access_handler(|mt: &DawClapMainThread| mt.state)?;
        let mut out = Vec::new();
        let mut handle = self.instance.plugin_handle();
        state.save(&mut handle, &mut out).ok()?;
        Some(out)
    }

    pub fn load_state(&mut self, blob: &[u8]) -> Result<(), String> {
        let Some(state) = self.instance.access_handler(|mt: &DawClapMainThread| mt.state) else {
            return Err("plugin has no state extension".into());
        };
        let mut handle = self.instance.plugin_handle();
        let mut cursor = std::io::Cursor::new(blob);
        state
            .load(&mut handle, &mut cursor)
            .map_err(|e| e.to_string())
    }

    /// The plugin's current value of parameter `id`.
    pub fn param_value(&mut self, id: u32) -> Option<f64> {
        let params = self.instance.access_handler(|mt: &DawClapMainThread| mt.params)?;
        let mut handle = self.instance.plugin_handle();
        params.get_value(&mut handle, ClapId::new(id))
    }

    /// The plugin's own display text for `value` of parameter `id`
    /// (e.g. "800 Hz"), or `None` when it can't format it.
    pub fn value_to_text(&mut self, id: u32, value: f64) -> Option<String> {
        let params = self.instance.access_handler(|mt: &DawClapMainThread| mt.params)?;
        let mut handle = self.instance.plugin_handle();
        let mut buf = [0u8; 256];
        let text = params.value_to_text(&mut handle, ClapId::new(id), value, &mut buf).ok()?;
        Some(String::from_utf8_lossy(text).trim().to_string())
    }

    /// Parse display text (e.g. "800 Hz") into a value of parameter `id`,
    /// as the plugin itself does; `None` when it rejects the text.
    pub fn text_to_value(&mut self, id: u32, text: &str) -> Option<f64> {
        let params = self.instance.access_handler(|mt: &DawClapMainThread| mt.params)?;
        let text = CString::new(text).ok()?;
        let mut handle = self.instance.plugin_handle();
        params.text_to_value(&mut handle, ClapId::new(id), &text)
    }

    /// Tear down a returned processor (stop → deactivate).
    pub fn deactivate(&mut self, mut processor: ClapProcessor) {
        self.close_editor();
        let Some(started) = processor.started.take() else { return };
        let stopped = {
            let _audio_thread = AudioThreadGuard::enter();
            started.stop_processing()
        };
        self.instance.deactivate(stopped);
    }
}

#[cfg(unix)]
fn poll_ready_fds(fds: &[(std::os::unix::io::RawFd, FdFlags)]) -> Vec<(std::os::unix::io::RawFd, FdFlags)> {
    if fds.is_empty() {
        return Vec::new();
    }
    let mut pollfds: Vec<libc::pollfd> = fds
        .iter()
        .map(|&(fd, flags)| {
            let mut events = 0i16;
            if flags.contains(FdFlags::READ) { events |= libc::POLLIN; }
            if flags.contains(FdFlags::WRITE) { events |= libc::POLLOUT; }
            libc::pollfd { fd, events, revents: 0 }
        })
        .collect();
    // SAFETY: `pollfds` is a valid contiguous slice of `libc::pollfd` structs for this call.
    let rc = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, 0) };
    if rc <= 0 {
        return Vec::new();
    }
    pollfds
        .into_iter()
        .filter_map(|p| {
            let mut out = FdFlags::empty();
            if p.revents & libc::POLLIN != 0 { out |= FdFlags::READ; }
            if p.revents & libc::POLLOUT != 0 { out |= FdFlags::WRITE; }
            if p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                out |= FdFlags::ERROR;
            }
            (!out.is_empty()).then_some((p.fd, out))
        })
        .collect()
}

/// Compute saved-project parameter changes for an already running plugin.
/// Removing a saved override restores the plugin's declared default (undo).
pub fn parameter_updates(previous: &[(u32, f64)], next: &[(u32, f64)], infos: &[ClapParamInfo]) -> Vec<(u32, f64)> {
    let mut updates: Vec<_> = next.iter().copied()
        .filter(|(id, value)| previous.iter().find(|(old_id, _)| old_id == id).map(|(_, old)| old) != Some(value))
        .collect();
    for (id, _) in previous {
        if !next.iter().any(|(new_id, _)| new_id == id) {
            if let Some(info) = infos.iter().find(|info| info.id == *id) { updates.push((*id, info.default)); }
        }
    }
    updates
}

// Notice native-editor parameter changes and active automation gestures without
// allocating an event list on the audio thread. The frontend snapshots state/values
// on its own thread once gestures settle.
struct ParameterNotice<'a> {
    dirty: &'a AtomicBool,
    gesture_depth: &'a AtomicU32,
}
impl OutputEventBuffer for ParameterNotice<'_> {
    fn try_push(&mut self, event: &UnknownEvent) -> Result<(), TryPushError> {
        if event.as_event::<ParamValueEvent>().is_some() {
            self.dirty.store(true, Ordering::Release);
        } else if event.as_event::<ParamGestureBeginEvent>().is_some() {
            self.gesture_depth.fetch_add(1, Ordering::AcqRel);
        } else if event.as_event::<ParamGestureEndEvent>().is_some() {
            // Saturating decrement. A compare-and-swap loop instead of
            // `fetch_update`, which newer Rust deprecates under a name older
            // Rust lacks.
            let mut depth = self.gesture_depth.load(Ordering::Acquire);
            while depth > 0 {
                match self.gesture_depth.compare_exchange_weak(depth, depth - 1, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => break,
                    Err(current) => depth = current,
                }
            }
            self.dirty.store(true, Ordering::Release);
        }
        Ok(())
    }
}

impl ClapProcessor {
    pub fn set_tempo(&mut self, bpm: f64) {
        self.tempo = bpm.is_finite().then_some(bpm.clamp(crate::musical_time::MIN_BPM, crate::musical_time::MAX_BPM));
    }
    pub fn set_time_signature(&mut self, numerator: u8, denominator: u8) {
        if crate::musical_time::is_valid_time_signature([numerator, denominator]) {
            self.time_signature = [numerator, denominator];
        }
    }
    fn reserve_event(&self) -> bool {
        if self.events_in.len() < MAX_INPUT_EVENTS { return true; }
        DROPPED_CLAP_EVENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        false
    }
    pub fn queue_note_on(&mut self, key: u8, velocity: u8) {
        if key > 127 || !self.reserve_event() { return; }
        self.events_in.push(&NoteOnEvent::new(
            0,
            Pckn::new(0u16, 0u16, key as u16, Match::All),
            velocity as f64 / 127.0,
        ));
    }

    pub fn queue_note_off(&mut self, key: u8) {
        if key > 127 { return; }
        if !self.reserve_event() { self.queue_all_notes_off(); return; }
        self.events_in.push(&NoteOffEvent::new(
            0,
            Pckn::new(0u16, 0u16, key as u16, Match::All),
            0.0,
        ));
    }

    /// Release everything (transport panic / strip mute).
    pub fn queue_all_notes_off(&mut self) {
        // Emergency release takes priority over queued notes/parameters. Using
        // all MIDI keys also covers releases already queued before this panic.
        self.events_in.clear();
        for key in 0..128u16 {
            self.events_in.push(&NoteOffEvent::new(
                0,
                Pckn::new(0u16, 0u16, key, Match::All),
                0.0,
            ));
        }
    }

    pub fn queue_param(&mut self, param_id: u32, value: f64) {
        if !self.reserve_event() { return; }
        self.events_in.push(&ParamValueEvent::new(
            0,
            ClapId::new(param_id),
            Pckn::match_all(),
            value,
            Cookie::empty(),
        ));
    }

    /// Process one block in place (effect: filters `l`/`r`; instrument:
    /// overwrites them). `l.len() == r.len()` and both fit `max_frames`.
    pub fn process(&mut self, l: &mut [f32], r: &mut [f32]) {
        let frames = l.len().min(r.len()).min(self.frames);
        // A plugin may write to its inputs, so silence the other ports every time.
        for channel in self.buf_in.iter_mut().skip(1).flatten().chain(self.buf_out.iter_mut().flatten()) {
            channel[..frames].fill(0.0);
        }
        match self.buf_in.first_mut().map(Vec::as_mut_slice) {
            Some([mono]) => for i in 0..frames { mono[i] = 0.5 * (l[i] + r[i]); },
            Some([left, right, ..]) => {
                left[..frames].copy_from_slice(&l[..frames]);
                right[..frames].copy_from_slice(&r[..frames]);
            }
            _ => {}
        }

        {
            let input_events = InputEvents::from_buffer(&self.events_in);
            let mut notice = ParameterNotice {
                dirty: &self.dirty,
                gesture_depth: &self.gesture_depth,
            };
            let mut output_events = OutputEvents::from_buffer(&mut notice);

            let input_audio = self.ports_in.with_input_buffers(self.buf_in.iter_mut().map(|port| AudioPortBuffer {
                latency: 0,
                channels: AudioPortBufferType::f32_input_only(
                    port.iter_mut().map(|b| InputChannel::variable(&mut b[..frames])),
                ),
            }));
            let mut output_audio = self.ports_out.with_output_buffers(self.buf_out.iter_mut().map(|port| AudioPortBuffer {
                latency: 0,
                channels: AudioPortBufferType::f32_output_only(port.iter_mut().map(|b| &mut b[..frames])),
            }));

            let transport = self.tempo.map(|tempo| {
                let seconds = self.steady as f64 / self.sample_rate;
                let beats = seconds * tempo / 60.;
                let num = f64::from(self.time_signature[0].max(1));
                let den = f64::from(self.time_signature[1].max(1));
                let beats_per_bar = (num * 4.0 / den).max(0.25);
                TransportEvent {
                    header: EventHeader::default(),
                    flags: TransportFlags::HAS_TEMPO | TransportFlags::HAS_TIME_SIGNATURE
                        | TransportFlags::HAS_BEATS_TIMELINE | TransportFlags::HAS_SECONDS_TIMELINE,
                    tempo, tempo_inc: 0., song_pos_beats: beats.into(), song_pos_seconds: seconds.into(),
                    loop_start_beats: Default::default(), loop_end_beats: Default::default(),
                    loop_start_seconds: Default::default(), loop_end_seconds: Default::default(),
                    bar_start: ((beats / beats_per_bar).floor() * beats_per_bar).into(),
                    bar_number: (beats / beats_per_bar) as i32,
                    time_signature_numerator: self.time_signature[0].into(),
                    time_signature_denominator: self.time_signature[1].into(),
                }
            });
            let _audio_thread = AudioThreadGuard::enter();
            let Some(started) = self.started.as_mut() else { return };
            if started.process(
                &input_audio,
                &mut output_audio,
                &input_events,
                &mut output_events,
                Some(self.steady),
                transport.as_ref(),
            ).is_err() {
                self.process_failed = true;
                CLAP_PROCESS_ERRORS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                for channel in &mut self.buf_out[0] { channel[..frames].fill(0.0); }
            }
        }

        self.events_in.clear();
        self.steady = self.steady.wrapping_add(frames as u64);
        let main = &self.buf_out[0];
        l[..frames].copy_from_slice(&main[0][..frames]);
        r[..frames].copy_from_slice(&main[main.len() - 1][..frames]);
    }
}

fn port_buffers(channels: &[usize], frames: usize) -> Vec<Vec<Vec<f32>>> {
    channels.iter().map(|&n| vec![vec![0.0; frames]; n]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plugin_is_found_by_name_in_this_computers_folders() {
        let root = std::env::temp_dir().join(format!("daw-plugin-copy-{}", std::process::id()));
        for folder in ["one", "two/Maker"] { std::fs::create_dir_all(root.join(folder)).unwrap(); }
        std::fs::write(root.join("two/Maker/Synth.clap"), "").unwrap();
        let find = |name: &str| copy_in(name.as_ref(), [root.join("gone"), root.join("one"), root.join("two")].into_iter());
        assert_eq!(find("Synth.clap"), Some(root.join("two/Maker/Synth.clap")));
        assert_eq!(find("Other.clap"), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fingerprint_changes_with_state_not_params() {
        let spec = |state: Option<Vec<u8>>, params: Vec<(u32, f64)>| ClapSlotSpec {
            uid: "c1".into(), path: "/p.clap".into(), id: "x".into(), state, params,
        };
        assert_eq!(
            slot_fingerprint(&spec(Some(vec![1]), vec![])),
            slot_fingerprint(&spec(Some(vec![1]), vec![(3, 0.5)])),
            "param overrides alone don't rebuild the plugin"
        );
        assert_ne!(slot_fingerprint(&spec(Some(vec![1]), vec![])), slot_fingerprint(&spec(Some(vec![2]), vec![])));
        assert_ne!(slot_fingerprint(&spec(None, vec![])), slot_fingerprint(&spec(Some(vec![]), vec![])));
    }

    #[test]
    fn fxp_chunk_extracts_opaque_chunk() {
        let fxp = |magic: &[u8; 4], size: u32, data: &[u8]| {
            let mut b = b"CcnK".to_vec();
            b.extend_from_slice(&[0; 4]);
            b.extend_from_slice(magic);
            b.resize(56, 0);
            b.extend_from_slice(&size.to_be_bytes());
            b.extend_from_slice(data);
            b
        };
        let b = fxp(b"FPCh", 5, b"hello");
        assert_eq!(fxp_chunk(&b), Ok(&b"hello"[..]));
        assert!(fxp_chunk(b"CcnK").is_err(), "truncated header");
        assert!(fxp_chunk(&fxp(b"FxCk", 5, b"hello")).is_err(), "parameter preset, not a chunk");
        assert!(fxp_chunk(&fxp(b"FPCh", 9, b"hello")).is_err(), "size past the end");
    }

    #[test]
    fn saved_params_the_plugin_already_has_are_not_queued_again() {
        let Some(p) = testplug("libdaw_clap_testplug_gain.so") else { return };
        let mut inst = ClapInstance::load(p.to_str().unwrap(), "test.gain", 48_000, 256).unwrap();
        let (id, current) = (inst.handle.param_infos[0].id, inst.handle.param_infos[0].default);
        inst.queue_params(&[(id, current)]);
        assert_eq!(inst.processor.as_ref().unwrap().events_in.len(), 0);
        inst.queue_params(&[(id, current * 0.5)]);
        assert_eq!(inst.processor.as_ref().unwrap().events_in.len(), 1);
        inst.shutdown();
    }

    fn testplug(name: &str) -> Option<std::path::PathBuf> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/debug")
            .join(name);
        if p.exists() {
            Some(p)
        } else {
            assert!(std::env::var_os("DAW_REQUIRE_TEST_ASSETS").is_none(), "required audio test assets missing"); eprintln!("skip: {name} not built (cargo build --workspace)");
            None
        }
    }

    #[test]
    fn plugins_get_a_buffer_for_every_declared_port() {
        // test.gain declares a sidechain input, like the real plugins that crash the
        // app when its buffer is missing.
        let Some(p) = testplug("libdaw_clap_testplug_gain.so") else { return };
        let mut inst = ClapInstance::load(p.to_str().unwrap(), "test.gain", 48_000, 256).unwrap();
        let processor = inst.processor.as_mut().unwrap();
        let (mut l, mut r) = ([0.5f32; 64], [0.25f32; 64]);
        processor.process(&mut l, &mut r);
        assert!(!processor.process_failed, "the sidechain input has no buffer");
        assert!((l[0] - 0.5).abs() < 1e-6 && (r[0] - 0.25).abs() < 1e-6, "{} {}", l[0], r[0]);
        inst.shutdown();
    }

    #[test]
    fn event_overload_is_bounded_and_note_off_still_releases() {
        let Some(path) = testplug("libdaw_clap_testplug_tone.so") else { return; };
        let mut instance = ClapInstance::load(path.to_str().unwrap(), "test.tone", 48000, 256).unwrap();
        let processor = instance.processor.as_mut().unwrap();
        let (mut left, mut right) = ([0.; 64], [0.; 64]);
        processor.queue_note_on(60, 100);
        processor.process(&mut left, &mut right);
        assert!(left.iter().any(|sample| *sample != 0.));
        for _ in 0..MAX_INPUT_EVENTS { processor.queue_param(999, 0.); }
        assert_eq!(processor.events_in.len(), MAX_INPUT_EVENTS);
        let before = DROPPED_CLAP_EVENTS.load(std::sync::atomic::Ordering::Relaxed);
        processor.queue_note_off(60);
        assert_eq!(processor.events_in.len(), 128, "overload prioritizes bounded all-notes-off");
        assert!(DROPPED_CLAP_EVENTS.load(std::sync::atomic::Ordering::Relaxed) > before);
        processor.process(&mut left, &mut right);
        assert!(left.iter().all(|sample| *sample == 0.));
        processor.queue_note_on(64, 100);
        processor.queue_note_off(64);
        processor.queue_all_notes_off();
        assert_eq!(processor.events_in.len(), 128);
        instance.shutdown();
    }

    #[test]
    fn slot_specs_collects_and_decodes() {
        use base64::Engine as _;
        let mut p = crate::project::Project::default_project();
        let t0 = p.tracks[0].id.clone();
        let uid = p.add_clap_fx(&t0, "/x.clap", "test.gain").unwrap();
        p.set_clap_param(&uid, 1, 0.5);
        p.set_clap_state(
            &uid,
            base64::engine::general_purpose::STANDARD.encode([1u8, 2, 3]),
        );
        let specs = slot_specs(&p);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].state.as_deref(), Some(&[1u8, 2, 3][..]));
        assert_eq!(specs[0].params, vec![(1, 0.5)]);
    }

    #[test]
    fn untrusted_plugin_paths_are_rejected() {
        let dir = std::env::temp_dir().join(format!("daw_clap_trust_{}", std::process::id()));
        let root = dir.join("plugins");
        std::fs::create_dir_all(&root).unwrap();
        let inside = root.join("ok.clap");
        let outside = dir.join("evil.so");
        std::fs::write(&inside, b"").unwrap();
        std::fs::write(&outside, b"").unwrap();
        let roots = vec![root.clone()];
        assert!(is_trusted_plugin_path(inside.to_str().unwrap(), &roots));
        assert!(!is_trusted_plugin_path(outside.to_str().unwrap(), &roots));
        // `..` escapes are resolved before the prefix check.
        let escape = root.join("../evil.so");
        assert!(!is_trusted_plugin_path(escape.to_str().unwrap(), &roots));
        assert!(!is_trusted_plugin_path("/nonexistent/x.clap", &roots));
        // from_spec refuses before any dlopen.
        let spec = ClapSlotSpec {
            uid: "c1".into(),
            path: outside.to_string_lossy().into_owned(),
            id: "x".into(),
            state: None,
            params: vec![],
        };
        let err = ClapInstance::from_spec(&spec, 48_000).err().expect("refused");
        assert!(err.contains("refusing"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn discovers_test_plugins() {
        let Some(p) = testplug("libdaw_clap_testplug_gain.so") else { return };
        let dir = p.parent().unwrap();
        let found = discover_in(&[dir.to_path_buf()]);
        let gain = found.iter().find(|d| d.id == "test.gain").expect("test.gain found");
        assert!(gain.is_effect && !gain.is_instrument);
        assert_eq!(gain.name, "DAW Test Gain");
        if testplug("libdaw_clap_testplug_tone.so").is_some() {
            let tone = found.iter().find(|d| d.id == "test.tone").expect("test.tone found");
            assert!(tone.is_instrument);
        }
    }

    #[test]
    fn handle_reads_param_value() {
        let Some(p) = testplug("libdaw_clap_testplug_gain.so") else { return };
        let mut inst = ClapInstance::load(p.to_str().unwrap(), "test.gain", 48_000, 256).expect("load test.gain");
        let id = inst.handle.param_infos.iter().find(|i| i.name == "Gain").expect("Gain").id;
        assert_eq!(inst.handle.param_value(id), Some(1.0));
        assert_eq!(inst.handle.value_to_text(id, 1.5).as_deref(), Some("1.50"));
        assert_eq!(inst.handle.text_to_value(id, "0.25"), Some(0.25));
        assert_eq!(inst.handle.text_to_value(id, "loud"), None, "unparseable text");
        inst.shutdown();
    }

    #[test]
    fn gain_plugin_processes_and_takes_params() {
        let Some(p) = testplug("libdaw_clap_testplug_gain.so") else { return };
        let mut inst = ClapInstance::load(p.to_str().unwrap(), "test.gain", 48_000, 256)
            .expect("load test.gain");
        let gi = inst
            .handle
            .param_infos
            .iter()
            .find(|i| i.name == "Gain")
            .expect("Gain param listed")
            .clone();
        assert_eq!(gi.default, 1.0);
        assert_eq!(parameter_updates(&[(gi.id, 2.0)], &[], std::slice::from_ref(&gi)), vec![(gi.id, 1.0)]);
        assert!(parameter_updates(&[(gi.id, 2.0)], &[(gi.id, 2.0)], std::slice::from_ref(&gi)).is_empty());
        assert_eq!(parameter_updates(&[(gi.id, 1.0)], &[(gi.id, 2.0)], std::slice::from_ref(&gi)), vec![(gi.id, 2.0)]);

        let proc_ = inst.processor.as_mut().unwrap();
        let (mut l, mut r) = (vec![0.5f32; 64], vec![0.5f32; 64]);
        proc_.process(&mut l, &mut r);
        assert!((l[0] - 0.5).abs() < 1e-6, "unity gain passes through, got {}", l[0]);

        proc_.queue_param(gi.id, 2.0);
        let (mut l, mut r) = (vec![0.5f32; 64], vec![0.5f32; 64]);
        proc_.process(&mut l, &mut r);
        assert!((l[0] - 1.0).abs() < 1e-6, "gain 2.0 doubles, got {}", l[0]);
        inst.shutdown();
    }

    #[test]
    fn tone_instrument_follows_notes() {
        let Some(p) = testplug("libdaw_clap_testplug_tone.so") else { return };
        let mut inst = ClapInstance::load(p.to_str().unwrap(), "test.tone", 48_000, 256)
            .expect("load test.tone");
        {
            let proc_ = inst.processor.as_mut().unwrap();
            let (mut l, mut r) = (vec![0f32; 64], vec![0f32; 64]);
            proc_.process(&mut l, &mut r);
            assert_eq!(l[0], 0.0, "silent before note");
            proc_.queue_note_on(60, 100);
            proc_.process(&mut l, &mut r);
            assert!((l[0] - 0.25).abs() < 1e-6, "tone while held, got {}", l[0]);
            proc_.queue_note_off(60);
            proc_.process(&mut l, &mut r);
            assert_eq!(l[0], 0.0, "silent after note off");
        }
        inst.shutdown();
    }

    #[test]
    fn state_round_trip_restores_param() {
        let Some(p) = testplug("libdaw_clap_testplug_gain.so") else { return };
        let path = p.to_str().unwrap();
        let mut a = ClapInstance::load(path, "test.gain", 48_000, 256).unwrap();
        let gid = a.handle.param_infos[0].id;
        a.processor.as_mut().unwrap().queue_param(gid, 1.5);
        let (mut l, mut r) = (vec![1.0f32; 8], vec![1.0f32; 8]);
        a.processor.as_mut().unwrap().process(&mut l, &mut r);

        let blob = a.handle.collect_state().expect("state blob");
        let mut b = ClapInstance::load(path, "test.gain", 48_000, 256).unwrap();
        b.handle.load_state(&blob).expect("state load");
        let (mut l, mut r) = (vec![1.0f32; 8], vec![1.0f32; 8]);
        b.processor.as_mut().unwrap().process(&mut l, &mut r);
        assert!((l[0] - 1.5).abs() < 1e-6, "restored gain 1.5, got {}", l[0]);
        a.shutdown();
        b.shutdown();
    }

    #[test]
    fn test_gain_reports_no_editor_and_snapshots_params() {
        let Some(p) = testplug("libdaw_clap_testplug_gain.so") else { return };
        let mut inst = ClapInstance::load_with_editor(p.to_str().unwrap(), "test.gain", 48_000, 256, true).unwrap();
        assert!(!inst.handle.has_editor());
        assert!(!inst.handle.is_editor_open());
        let params = inst.handle.snapshot_params();
        assert_eq!(params.len(), 1);
        assert!((params[0].1 - 1.0).abs() < 1e-6);
        assert_eq!(inst.handle.take_pending_resize(), None);
        let shared_resize = GuiSize { width: 920, height: 640 };
        inst.handle.instance.access_shared_handler(|s| {
            HostGuiImpl::request_resize(s, shared_resize).unwrap();
        });
        assert_eq!(inst.handle.take_pending_resize(), Some((920, 640)));
        assert_eq!(inst.handle.take_pending_resize(), None);
        inst.shutdown();
    }

    #[test]
    fn slot_specs_sorts_params_numerically_by_id() {
        let mut p = crate::project::Project::default_project();
        let t0 = p.tracks[0].id.clone();
        let uid = p.add_clap_fx(&t0, "/x.clap", "test.gain").unwrap();
        p.set_clap_param(&uid, 10, 0.25);
        p.set_clap_param(&uid, 2, 0.75);
        p.set_clap_param(&uid, 1, 0.5);
        let specs = slot_specs(&p);
        assert_eq!(specs[0].params, vec![(1, 0.5), (2, 0.75), (10, 0.25)]);
    }

    #[test]
    fn thread_check_tracks_creating_thread_and_audio_guard() {
        let shared = DawClapShared::new(false);
        assert!(HostThreadCheckImpl::is_main_thread(&shared));
        assert!(!HostThreadCheckImpl::is_audio_thread(&shared));
        {
            let _guard = AudioThreadGuard::enter();
            assert!(HostThreadCheckImpl::is_audio_thread(&shared));
        }
        assert!(!HostThreadCheckImpl::is_audio_thread(&shared));
        let other_is_main = std::thread::spawn(move || HostThreadCheckImpl::is_main_thread(&shared))
            .join()
            .unwrap();
        assert!(!other_is_main);
    }

    #[test]
    fn parameter_notice_tracks_dirty_and_gestures() {
        let dirty = AtomicBool::new(false);
        let gesture_depth = AtomicU32::new(0);
        let mut notice = ParameterNotice {
            dirty: &dirty,
            gesture_depth: &gesture_depth,
        };
        let mut out = OutputEvents::from_buffer(&mut notice);
        out.try_push(ParamGestureBeginEvent::new(0, ClapId::new(1))).unwrap();
        assert_eq!(gesture_depth.load(Ordering::Acquire), 1);
        assert!(!dirty.load(Ordering::Acquire));

        out.try_push(ParamValueEvent::new(0, ClapId::new(1), Pckn::match_all(), 0.5, Cookie::empty()))
            .unwrap();
        assert!(dirty.swap(false, Ordering::AcqRel));

        out.try_push(ParamGestureEndEvent::new(0, ClapId::new(1))).unwrap();
        assert_eq!(gesture_depth.load(Ordering::Acquire), 0);
        assert!(dirty.swap(false, Ordering::AcqRel));

        // Unmatched end event saturates cleanly at 0.
        out.try_push(ParamGestureEndEvent::new(0, ClapId::new(1))).unwrap();
        assert_eq!(gesture_depth.load(Ordering::Acquire), 0);
    }

    #[test]
    fn bounded_clap_teardown_preserves_ownership_and_fifo_order_for_repeated_uids() {
        use crate::audio::{
            engine::apply_callback_event,
            mixer::{AudioEvent, Mixer, StripMeter},
        };
        use ringbuf::{traits::Split, HeapRb};

        let Some(p) = testplug("libdaw_clap_testplug_gain.so") else { return };
        let path = p.to_str().unwrap();
        let mut i1 = ClapInstance::load(path, "test.gain", 48_000, 256).unwrap();
        let mut i2 = ClapInstance::load(path, "test.gain", 48_000, 256).unwrap();
        let mut i3 = ClapInstance::load(path, "test.gain", 48_000, 256).unwrap();

        let mut mixer = Mixer::new(
            48_000,
            None,
            Arc::new(StripMeter::new()),
            [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())],
        );
        let (mut retire_tx, _retire_rx) = HeapRb::new(32).split();
        // Capacity 1 forces i2 and i3 to defer in mixer.deferred_clap_garbage!
        let (garbage_tx, garbage_rx) = crossbeam_channel::bounded(1);

        apply_callback_event(
            AudioEvent::AddClapInstance { uid: "c1".into(), processor: i1.processor.take().unwrap() },
            &mut mixer,
            &mut retire_tx,
            &garbage_tx,
        );
        // Replace under the same UID "c1" -> retires i1 into garbage_tx (now full!).
        apply_callback_event(
            AudioEvent::AddClapInstance { uid: "c1".into(), processor: i2.processor.take().unwrap() },
            &mut mixer,
            &mut retire_tx,
            &garbage_tx,
        );
        // Replace again under the same UID "c1" -> defers i2 without dropping on RT.
        apply_callback_event(
            AudioEvent::AddClapInstance { uid: "c1".into(), processor: i3.processor.take().unwrap() },
            &mut mixer,
            &mut retire_tx,
            &garbage_tx,
        );
        // Remove "c1" -> defers i3 in strict FIFO order after i2.
        apply_callback_event(
            AudioEvent::RemoveClapInstance { uid: "c1".into() },
            &mut mixer,
            &mut retire_tx,
            &garbage_tx,
        );
        assert_eq!(mixer.deferred_clap_count(), 2);

        // Drain one by one and deactivate each with its exact matching handle in FIFO order!
        let (u1, p1) = garbage_rx.try_recv().unwrap();
        assert_eq!(u1, "c1");
        i1.handle.deactivate(p1);

        mixer.flush_deferred_clap(&garbage_tx);
        assert_eq!(mixer.deferred_clap_count(), 1);
        let (u2, p2) = garbage_rx.try_recv().unwrap();
        assert_eq!(u2, "c1");
        i2.handle.deactivate(p2);

        mixer.flush_deferred_clap(&garbage_tx);
        assert_eq!(mixer.deferred_clap_count(), 0);
        let (u3, p3) = garbage_rx.try_recv().unwrap();
        assert_eq!(u3, "c1");
        i3.handle.deactivate(p3);
    }
}
