//! Local live-session bridge. One request per connection, bounded framing and
//! timeouts; never falls back to editing a file when the session disappears.
#[cfg(unix)]
use anyhow::ensure;
use anyhow::Result;
use crate::recording::{RecordedClipCommit, RecordingController, TakeCommitSink};
use daw_core::sequencer::engine::{CuePlayback, CuePreview};
use daw_core::{
    audio::input::TRANSPORT_STOPPED,
    project::{format, ClapSlot, Instrument, Project, TrackType},
    sequencer::SequencerCommand,
    session::{
        validate_cue_draft_edits, Command, CueDraftReply, CueEntry, CueRequest, CueStatus, Edit,
        Request, Response, Session, SessionError, SharedHistoryEntry,
    },
};
#[cfg(unix)]
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        io::{AsRawFd, RawFd},
        net::{UnixListener, UnixStream},
    },
    time::Duration,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex,
    },
};
static NEXT: AtomicU64 = AtomicU64::new(0);
#[cfg(unix)]
const MAX_MESSAGE: u64 = 16 * 1024 * 1024;
/// These commands describe persisted edits. Frontends must publish their staged
/// project through revision checks before the engine receives the edit.
pub fn is_project_edit(command: &SequencerCommand) -> bool {
    matches!(
        command,
        SequencerCommand::UpdateLive(_)
            | SequencerCommand::SetBpm(_)
            | SequencerCommand::SetSwing(_)
            | SequencerCommand::SetTiming(_)
            | SequencerCommand::SetMetronome(_)
            | SequencerCommand::SetTrackEffects { .. }
            | SequencerCommand::SetReturns(_)
            | SequencerCommand::SetLoopRegion(_)
            | SequencerCommand::SetClapParam { .. }
            | SequencerCommand::SetTrackVolume { .. }
            | SequencerCommand::SetTrackPan { .. }
            | SequencerCommand::SetTrackMute { .. }
    )
}
pub fn operation_id() -> String {
    format!(
        "{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}
#[cfg(unix)]
pub fn runtime_dir() -> Result<PathBuf> {
    // SAFETY: geteuid reads the process's effective UID without a pointer.
    let uid = unsafe { libc::geteuid() };
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("daw-ai-{uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let meta = std::fs::symlink_metadata(&dir)?;
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.permissions().mode() & 0o077 == 0,
        "unsafe session directory"
    );
    Ok(dir)
}
#[cfg(unix)]
fn is_session_socket(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "sock")
        && !path.file_name().is_some_and(|n| {
            let s = n.to_string_lossy();
            s.ends_with(".pcm.sock") || s.ends_with(".jam-hud.sock")
        })
}

#[cfg(unix)]
pub fn discover() -> Result<Vec<PathBuf>> {
    Ok(std::fs::read_dir(runtime_dir()?)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| is_session_socket(p) && UnixStream::connect(p).is_ok())
        .collect())
}
#[cfg(unix)]
pub fn call(path: &Path, request: &Request) -> Result<Response> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut bytes = serde_json::to_vec(request)?;
    bytes.push(b'\n');
    ensure!(
        bytes.len() <= MAX_MESSAGE as usize,
        "session request too large"
    );
    stream.write_all(&bytes)?;
    stream.flush()?;
    let mut text = String::new();
    BufReader::new(stream)
        .take(MAX_MESSAGE)
        .read_line(&mut text)?;
    ensure!(
        text.ends_with('\n'),
        "session response truncated or exceeds 16 MiB limit"
    );
    Ok(serde_json::from_str(&text)?)
}

#[cfg(not(unix))]
pub fn discover() -> Result<Vec<PathBuf>> {
    anyhow::bail!("live MCP sessions require Unix sockets; open a .daw.json project file instead")
}

#[cfg(not(unix))]
pub fn call(_: &Path, _: &Request) -> Result<Response> {
    anyhow::bail!("live MCP sessions require Unix sockets; open a .daw.json project file instead")
}
#[cfg(unix)]
struct WakeReceiver {
    read_fd: RawFd,
}

#[cfg(unix)]
impl Drop for WakeReceiver {
    fn drop(&mut self) {
        // SAFETY: `read_fd` is exclusively owned by `self` and closed once here.
        unsafe {
            libc::close(self.read_fd);
        }
    }
}

#[cfg(unix)]
struct WakeSender {
    write_fd: RawFd,
}

#[cfg(unix)]
impl Drop for WakeSender {
    fn drop(&mut self) {
        let byte = [1u8];
        // SAFETY: `write_fd` is exclusively owned by `self`; wake any blocked `poll(2)` then close.
        unsafe {
            libc::write(self.write_fd, byte.as_ptr().cast(), 1);
            libc::close(self.write_fd);
        }
    }
}

#[cfg(unix)]
fn wake_pipe() -> Result<(WakeReceiver, WakeSender)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: `fds` is a valid 2-element array for `pipe(2)`.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    for fd in fds {
        // SAFETY: `fd` was just returned by `pipe(2)`.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            let fd_flags = libc::fcntl(fd, libc::F_GETFD);
            if fd_flags >= 0 {
                libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
            }
        }
    }
    Ok((WakeReceiver { read_fd: fds[0] }, WakeSender { write_fd: fds[1] }))
}

/// Continuous mix control previewed directly to the engine during a gesture
/// and committed once as a checked `Edit::Track` on release / end of burst.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MixPreviewParam {
    Volume,
    Pan,
}

#[derive(Clone, Copy, Debug)]
struct ActiveMixPreview {
    document_generation: u64,
    gesture_generation: u64,
    value: f32,
}

/// SR4 · Maximum pending/active cues retained in the Studio Room queue.
pub const MAX_QUEUED_CUES: usize = 16;
/// SR4 · Maximum competing validated drafts kept per cue.
pub const MAX_DRAFTS_PER_CUE: usize = 4;
/// SR5 · Verified client heartbeat window (ms) for advertising AI connectivity.
pub const CLIENT_HEARTBEAT_WINDOW_MS: u64 = 30_000;
/// Maximum shared history entries retained in memory.
pub const MAX_SHARED_HISTORY: usize = 256;

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Small render model. Never clone a candidate project into the GUI frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CueRow {
    pub id: String,
    pub name: String,
    pub bars: [u32; 2],
    pub status: CueStatus,
    pub error: Option<String>,
    pub drafts: Vec<DraftRow>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftRow {
    pub reply_id: String,
    pub label: String,
    pub status: CueStatus,
    pub compared: bool,
}

#[derive(Default)]
struct CueQueue {
    entries: std::collections::VecDeque<CueEntry>,
    /// Verified client IDs -> last seen epoch ms (only set after real claim/return).
    verified_clients: HashMap<String, u64>,
    preview: Option<(String, String, CuePlayback)>,
    held: Arc<AtomicBool>,
}

impl CueQueue {
    fn stop_preview(&mut self) {
        if let Some((id, reply, playback)) = self.preview.take() {
            playback.cancelled.store(true, Ordering::Release);
            if let Some(entry) = self.entries.iter_mut().find(|e| e.request.id == id) {
                if entry.status == CueStatus::Auditioning {
                    entry.status = CueStatus::DraftReady;
                }
                if let Some(d) = entry.drafts.iter_mut().find(|d| d.reply_id == reply && d.status == CueStatus::Auditioning) {
                    d.status = CueStatus::DraftReady;
                }
            }
        }
    }

    fn poll_preview(&mut self) {
        let Some((cue, reply, playback)) = &self.preview else { return };
        if playback.cancelled.load(Ordering::Acquire) {
            self.stop_preview();
            return;
        }
        if playback.entered.load(Ordering::Acquire) == 0 { return; }
        let Some(entry) = self.entries.iter_mut().find(|e| &e.request.id == cue) else { return };
        let Some(d) = entry.drafts.iter_mut().find(|d| &d.reply_id == reply) else { return };
        if d.status == CueStatus::DraftReady {
            d.compared_render_id = Some(d.draft_hash.clone());
            d.compared_base_render_id = Some(d.base_hash.clone());
            d.status = CueStatus::Auditioning;
            entry.status = CueStatus::Auditioning;
        }
    }

    fn expire_timed_out(&mut self, now_ms: u64) {
        for entry in &mut self.entries {
            if matches!(entry.status, CueStatus::Queued | CueStatus::Claimed) {
                let deadline = entry
                    .request
                    .created_epoch_ms
                    .saturating_add(entry.request.timeout_ms.max(1));
                if now_ms >= deadline {
                    entry.status = CueStatus::Expired;
                    entry.error = Some("cue timed out waiting for client reply".into());
                }
            }
        }
    }

    fn clear_for_document_switch(&mut self) {
        for entry in &mut self.entries {
            if matches!(
                entry.status,
                CueStatus::Preparing
                    | CueStatus::Queued
                    | CueStatus::Claimed
                    | CueStatus::DraftReady
                    | CueStatus::Auditioning
            ) {
                entry.status = CueStatus::Cancelled;
                entry.error = Some("document switched".into());
            }
        }
        self.stop_preview();
        self.entries.clear();
        self.verified_clients.clear();
        self.held.store(false, Ordering::Release);
    }

    fn has_verified_client(&self, now_ms: u64) -> bool {
        self.verified_clients
            .values()
            .any(|&seen| now_ms.saturating_sub(seen) <= CLIENT_HEARTBEAT_WINDOW_MS)
    }

    fn note_verified_client(&mut self, client_id: &str, now_ms: u64) {
        if !client_id.trim().is_empty() {
            self.verified_clients.retain(|_, t| now_ms.saturating_sub(*t) <= CLIENT_HEARTBEAT_WINDOW_MS);
            self.verified_clients.insert(client_id.to_string(), now_ms);
        }
    }

    fn enqueue(&mut self, req: CueRequest, now_ms: u64) -> Result<CueEntry> {
        self.expire_timed_out(now_ms);
        anyhow::ensure!(!req.id.trim().is_empty(), "cue id must not be empty");
        anyhow::ensure!(
            req.start_bar < req.end_bar,
            "cue range requires start_bar < end_bar"
        );
        anyhow::ensure!(
            !self.entries.iter().any(|e| e.request.id == req.id),
            "cue '{}' already exists",
            req.id
        );
        // Prune finished entries first if at capacity, then enforce active bound.
        while self.entries.len() >= MAX_QUEUED_CUES {
            if let Some(pos) = self.entries.iter().position(|e| {
                matches!(
                    e.status,
                    CueStatus::Applied
                        | CueStatus::Superseded
                        | CueStatus::Cancelled
                        | CueStatus::Expired
                        | CueStatus::Rejected
                )
            }) {
                self.entries.remove(pos);
            } else {
                anyhow::bail!(
                    "cue queue is full ({MAX_QUEUED_CUES} active cues); cancel or resolve a cue first"
                );
            }
        }
        let entry = CueEntry {
            request: req,
            status: CueStatus::Queued,
            claimed_by: None,
            drafts: Vec::new(),
            error: None,
        };
        self.entries.push_back(entry.clone());
        Ok(entry)
    }

    fn cancel(&mut self, cue_id: &str) -> Result<CueEntry> {
        if self.preview.as_ref().is_some_and(|(c, _, _)| c == cue_id) {
            self.stop_preview();
        }
        let entry = self
            .entries
            .iter_mut()
            .find(|e| e.request.id == cue_id)
            .ok_or_else(|| anyhow::anyhow!("unknown cue '{cue_id}'"))?;
        anyhow::ensure!(!matches!(entry.status, CueStatus::Kept | CueStatus::Applied | CueStatus::Superseded), "already kept. Use Undo");
        entry.status = CueStatus::Cancelled;
        entry.error = Some("cancelled by musician".into());
        for d in &mut entry.drafts {
            if !matches!(d.status, CueStatus::Applied) {
                d.status = CueStatus::Cancelled;
            }
        }
        Ok(entry.clone())
    }

    fn claim(
        &mut self,
        client_id: &str,
        cue_id: Option<&str>,
        current_gen: u64,
        now_ms: u64,
    ) -> Result<Option<CueRequest>> {
        anyhow::ensure!(!client_id.trim().is_empty(), "client_id must not be empty");
        self.expire_timed_out(now_ms);
        let found = self.entries.iter_mut().find(|e| {
            e.status == CueStatus::Queued
                && e.request
                    .document_generation
                    .is_none_or(|g| g == current_gen)
                && cue_id.is_none_or(|wanted| e.request.id == wanted)
        });
        if let Some(entry) = found {
            entry.status = CueStatus::Claimed;
            entry.claimed_by = Some(client_id.to_string());
            let request = entry.request.clone();
            self.note_verified_client(client_id, now_ms);
            return Ok(Some(request));
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn return_draft(
        &mut self,
        base_project: &Project,
        current_revision: u64,
        current_hash: &str,
        current_gen: u64,
        reply_id: String,
        cue_id: String,
        client_id: String,
        actor: String,
        label: String,
        base_revision: u64,
        base_hash: String,
        edits: Vec<Edit>,
        diff_summary: Vec<String>,
        _compared_render_id: Option<String>,
        _compared_base_render_id: Option<String>,
        now_ms: u64,
    ) -> Result<CueDraftReply> {
        anyhow::ensure!(!reply_id.trim().is_empty(), "reply_id must not be empty");
        self.expire_timed_out(now_ms);

        let entry = self
            .entries
            .iter_mut()
            .find(|e| e.request.id == cue_id)
            .ok_or_else(|| anyhow::anyhow!("unknown cue '{cue_id}'"))?;

        anyhow::ensure!(entry.status != CueStatus::Cancelled, "cue '{cue_id}' was cancelled");
        anyhow::ensure!(entry.status != CueStatus::Expired, "cue '{cue_id}' timed out");
        anyhow::ensure!(entry.claimed_by.as_deref() == Some(client_id.as_str()), "cue must be claimed by this client");
        anyhow::ensure!(matches!(entry.status, CueStatus::Claimed | CueStatus::DraftReady | CueStatus::Auditioning),
            "cue has already been resolved");
        if entry
            .request
            .document_generation
            .is_some_and(|g| g != current_gen)
        {
            anyhow::bail!("cue '{cue_id}' belongs to a previous document generation");
        }
        if base_revision != entry.request.base_revision || base_hash != entry.request.base_hash {
            anyhow::bail!(
                "reply base ({base_revision}/{base_hash}) does not match pinned cue base ({}/{})",
                entry.request.base_revision,
                entry.request.base_hash
            );
        }
        if current_revision != entry.request.base_revision || current_hash != entry.request.base_hash
        {
            anyhow::bail!(
                "stale document: song moved to revision {current_revision} (cue pinned revision {})",
                entry.request.base_revision
            );
        }
        if let Some(existing) = entry.drafts.iter().find(|d| d.reply_id == reply_id) {
            anyhow::ensure!(existing.status != CueStatus::Rejected
                && existing.base_revision == base_revision && existing.base_hash == base_hash
                && existing.diff_summary == diff_summary
                && (actor.trim().is_empty() || actor == existing.actor)
                && (label.trim().is_empty() || label == existing.label)
                && serde_json::to_vec(&existing.edits)? == serde_json::to_vec(&edits)?,
                "reply ID already used for a different or discarded take");
            return Ok(existing.clone());
        }
        if entry.drafts.len() >= MAX_DRAFTS_PER_CUE {
            anyhow::bail!(
                "cue '{cue_id}' already has the maximum {MAX_DRAFTS_PER_CUE} competing drafts"
            );
        }

        let draft_project = validate_cue_draft_edits(base_project, &entry.request, &edits)?;
        let draft_hash = format::project_revision(&draft_project)?;
        let draft = CueDraftReply {
            reply_id,
            cue_id: cue_id.clone(),
            client_id,
            actor: if actor.trim().is_empty() {
                format!("player:{}", entry.request.track_name)
            } else {
                actor
            },
            label: if label.trim().is_empty() {
                format!("Take {}", entry.drafts.len() + 1)
            } else {
                label
            },
            base_revision,
            base_hash,
            document_generation: Some(current_gen),
            edits,
            draft_project,
            draft_hash,
            diff_summary,
            // Only the local playback acknowledgement can establish comparison.
            compared_render_id: None,
            compared_base_render_id: None,
            status: CueStatus::DraftReady,
            kept_revision: None,
        };
        entry.drafts.push(draft.clone());
        if !matches!(entry.status, CueStatus::Auditioning | CueStatus::Kept | CueStatus::Applied) {
            entry.status = CueStatus::DraftReady;
        }
        self.note_verified_client(&draft.client_id, now_ms);
        Ok(draft)
    }

    fn poll_acks(&mut self, applied_revision: u64) {
        self.poll_preview();
        for entry in &mut self.entries {
            let mut any_applied = false;
            let mut any_superseded = None;
            for draft in &mut entry.drafts {
                if draft.status == CueStatus::Kept {
                    if let Some(kept) = draft.kept_revision {
                        if applied_revision == kept {
                            draft.status = CueStatus::Applied;
                            any_applied = true;
                        } else if applied_revision > kept {
                            draft.status = CueStatus::Superseded;
                            any_superseded = Some(kept);
                        }
                    }
                }
            }
            if any_applied && entry.status == CueStatus::Kept {
                entry.status = CueStatus::Applied;
            } else if let Some(kept) = any_superseded {
                if entry.status == CueStatus::Kept {
                    entry.status = CueStatus::Superseded;
                    entry.error = Some(format!(
                        "kept revision {kept} superseded by revision {applied_revision}"
                    ));
                }
            }
        }
    }
}

const MAX_LIVE_ACTIVITY: usize = 100;

/// One entry in `LiveSession`'s live MCP/chat activity feed displayed in the GUI Live Log bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveActivityEntry {
    pub seq: u64,
    pub kind: String,
    pub text: String,
    pub detail: Option<String>,
}

struct Service {
    session: Mutex<Session>,
    tx: crossbeam_channel::Sender<SequencerCommand>,
    ack: Arc<AtomicU64>,
    sample_rate: Arc<AtomicU32>,
    audio_clock: Arc<daw_core::audio::scheduling::AudioClock>,
    tick: Arc<AtomicU32>,
    transport: Arc<AtomicU8>,
    play_requested: AtomicBool,
    resources_pending_at: AtomicU64,
    error: Arc<Mutex<Option<String>>>,
    master_scope: Arc<Mutex<daw_core::dsp::output::OutputHistory>>,
    base: Mutex<PathBuf>,
    project_file: Mutex<Option<String>>,
    expected_disk_hash: Mutex<Option<String>>,
    legacy: PathBuf,
    document_generation: AtomicU64,
    inspect_count: AtomicU64,
    hash_count: AtomicU64,
    active_previews: Mutex<HashMap<(String, MixPreviewParam), ActiveMixPreview>>,
    cue_queue: Mutex<CueQueue>,
    shared_history: Mutex<Vec<SharedHistoryEntry>>,
    recording: RecordingController,
    live_activity: Mutex<std::collections::VecDeque<LiveActivityEntry>>,
    live_activity_version: AtomicU64,
    last_mcp_activity_ms: AtomicU64,
    #[cfg(unix)]
    shutdown_wake: Mutex<Option<WakeSender>>,
}

struct ServiceCommitSink(std::sync::Weak<Service>);

impl TakeCommitSink for ServiceCommitSink {
    fn timing(&self) -> (f64, Vec<daw_core::musical_time::TempoPoint>, Vec<daw_core::project::Track>) {
        let Some(service) = self.0.upgrade() else {
            return (120.0, Vec::new(), Vec::new());
        };
        let session = service.session.lock().unwrap_or_else(|e| e.into_inner());
        (
            session.project.project.bpm,
            session.project.tempo_changes.clone(),
            session.project.tracks.clone(),
        )
    }

    fn commit_recorded_take(&self, commit: RecordedClipCommit) -> Result<usize> {
        let service = self
            .0
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("session closed before take could commit"))?;
        service.commit_recorded_take(commit)
    }
}

fn sanitize_checkpoint_id(base: &Path, label: &str, revision: u64) -> String {
    let mut cleaned: String = label
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    while cleaned.starts_with('.') {
        cleaned.remove(0);
    }
    if cleaned.is_empty() {
        cleaned = "checkpoint".into();
    }
    cleaned.truncate(64);
    if !format::versions_dir(base).join(&cleaned).exists() {
        return cleaned;
    }
    let suffix = format!("-r{revision}-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let keep = 64usize.saturating_sub(suffix.len());
    cleaned.truncate(keep);
    cleaned.push_str(&suffix);
    cleaned
}

/// Where a song keeps its recordings, exports and versions: beside its file.
fn song_folder(project_path: Option<&Path>) -> Result<PathBuf> {
    Ok(match project_path.and_then(Path::parent) {
        Some(folder) => std::path::absolute(folder)?,
        None => unsaved_song_folder(&std::env::current_dir()?, crate::config::music_folder()),
    })
}

/// A song without a file uses the folder daw-ai runs in. An installed daw-ai runs
/// in a system folder it cannot write to, so there the song uses `daw-ai` in the
/// music folder.
fn unsaved_song_folder(running_in: &Path, music: Option<PathBuf>) -> PathBuf {
    if tempfile::tempfile_in(running_in).is_ok() {
        return running_in.to_path_buf();
    }
    music
        .map(|music| music.join("daw-ai"))
        .filter(|folder| std::fs::create_dir_all(folder).is_ok())
        .unwrap_or_else(|| running_in.to_path_buf())
}

/// Lightweight live-session status read without cloning or hashing the project.
#[derive(Clone, Debug)]
pub struct SessionStatus {
    pub playing: bool,
    pub playback_tick: u32,
    pub revision: u64,
    pub applied_revision: u64,
    pub document_generation: u64,
    pub loading_audio_resources: bool,
    pub engine_status: String,
    pub recent_edit: String,
    pub audio_diagnostics: daw_core::audio::engine::AudioDiagnostics,
}

// This comparison is deliberately conservative. The sequencer/relay can load
// assets for any of these differences, even when a track is currently muted.
fn changes_playback_resources(current: &Project, next: &Project) -> bool {
    fn same_plugin(a: &ClapSlot, b: &ClapSlot) -> bool {
        a.uid == b.uid && a.path == b.path && a.id == b.id && a.state == b.state
    }

    current.tracks.len() != next.tracks.len()
        || current.tracks.iter().zip(&next.tracks).any(|(a, b)| {
            let same_instrument = match (&a.instrument, &b.instrument) {
                (Instrument::Clap(a), Instrument::Clap(b)) => same_plugin(a, b),
                (a, b) => a == b,
            };
            a.id != b.id
                || a.track_type != b.track_type
                || a.tuning_cents != b.tuning_cents
                || a.freeze != b.freeze
                || !same_instrument
                || a.clap_fx.len() != b.clap_fx.len()
                || a.clap_fx
                    .iter()
                    .zip(&b.clap_fx)
                    .any(|(a, b)| !same_plugin(a, b))
        })
        || current.audio_clips.len() != next.audio_clips.len()
        || current
            .audio_clips
            .iter()
            .zip(&next.audio_clips)
            .any(|(a, b)| a.path != b.path)
}

impl Service {
    fn resources_loading(&self) -> bool {
        self.ack.load(Ordering::Acquire) < self.resources_pending_at.load(Ordering::Relaxed)
    }

    /// Translate a capture-epoch `target_device_frame` into the output
    /// `AudioClock::frame` epoch so scheduled starts fire after the intended
    /// delta regardless of when each stream started or whether rates differ.
    fn map_target_device_frame(&self, target: Option<u64>) -> Option<u64> {
        target.map(|target| {
            let Some(capture_frame) = self.recording.capture_frames_consumed() else {
                return target;
            };
            let out_frame = self.audio_clock.frame.load(Ordering::Acquire);
            let delta_capture = target.saturating_sub(capture_frame);
            let out_sr = self.audio_clock.sample_rate.load(Ordering::Acquire);
            let cap_sr = self.recording.capture_sample_rate().unwrap_or(out_sr);
            let delta_out = if out_sr > 0 && cap_sr > 0 && out_sr != cap_sr {
                ((delta_capture as u128) * (out_sr as u128) / (cap_sr as u128)) as u64
            } else {
                delta_capture
            };
            out_frame.saturating_add(delta_out)
        })
    }

    fn emit_mix_param(&self, track_id: &str, param: MixPreviewParam, value: f32) {
        let cmd = match param {
            MixPreviewParam::Volume => SequencerCommand::SetTrackVolume {
                track_id: track_id.to_string(),
                volume: value,
            },
            MixPreviewParam::Pan => SequencerCommand::SetTrackPan {
                track_id: track_id.to_string(),
                pan: value,
            },
        };
        let _ = self.tx.send(cmd);
    }

    fn reconcile_previews_locked(&self, session: &Session) {
        let cleared: Vec<((String, MixPreviewParam), ActiveMixPreview)> = {
            let mut previews = self.active_previews.lock().unwrap();
            previews.drain().collect()
        };
        for ((track_id, param), _prev) in cleared {
            if let Some(track) = session.project.tracks.iter().find(|t| t.id == track_id) {
                let auth = match param {
                    MixPreviewParam::Volume => track.volume,
                    MixPreviewParam::Pan => track.pan,
                };
                self.emit_mix_param(&track_id, param, auth);
            }
        }
    }

    fn prune_stale_previews_locked(&self, session: &Session, current_gen: u64) {
        let mut to_reconcile = Vec::new();
        {
            let mut previews = self.active_previews.lock().unwrap();
            previews.retain(|(track_id, param), prev| {
                let track_exists = session.project.tracks.iter().any(|t| t.id == *track_id);
                if prev.document_generation != current_gen || !track_exists {
                    if track_exists {
                        to_reconcile.push((track_id.clone(), *param));
                    }
                    false
                } else {
                    true
                }
            });
        }
        for (track_id, param) in to_reconcile {
            if let Some(track) = session.project.tracks.iter().find(|t| t.id == track_id) {
                let auth = match param {
                    MixPreviewParam::Volume => track.volume,
                    MixPreviewParam::Pan => track.pan,
                };
                self.emit_mix_param(&track_id, param, auth);
            }
        }
    }

    fn check_audio_ready(&self) -> std::result::Result<(), SessionError> {
        if self.resources_loading() {
            return Err(SessionError {
                code: "resources_loading".into(),
                message:
                    "Wait for the audio engine to finish loading the latest edit before playing."
                        .into(),
            });
        }
        Ok(())
    }

    fn check_request_envelope(
        &self,
        session: &Session,
        request: &Request,
    ) -> Option<SessionError> {
        if request.version != daw_core::session::PROTOCOL_VERSION {
            return Some(SessionError {
                code: "protocol_version".into(),
                message: "unsupported session protocol version".into(),
            });
        }
        if request.operation_id.is_empty() || request.operation_id.len() > 128 {
            return Some(SessionError {
                code: "invalid_operation_id".into(),
                message: "operation id must contain 1–128 bytes".into(),
            });
        }
        if request.expected_revision != Some(session.revision) {
            return Some(SessionError {
                code: "revision_conflict".into(),
                message: "refresh the project before retrying; nothing changed".into(),
            });
        }
        None
    }

    /// Dedicated internal commit path for finalized recorded audio takes.
    /// Bypasses `resources_require_pause` so Loop Jam passes land atomically
    /// on top of the latest revision while playback keeps rolling.
    pub(crate) fn commit_recorded_take(&self, commit: RecordedClipCommit) -> Result<usize> {
        let mut session = self
            .session
            .lock()
            .map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
        anyhow::ensure!(
            session
                .project
                .tracks
                .iter()
                .any(|t| t.id == commit.track_id && t.track_type == TrackType::Audio),
            "missing audio track '{}'",
            commit.track_id
        );
        let clip_track = commit.track_id.clone();
        let clip_path = commit.path.clone();
        let clip_len_sec = commit.len_sec;
        let mut next = session.project.clone();
        next.audio_clips.push(daw_core::project::AudioClip {
            track: commit.track_id,
            path: commit.path,
            start_sec: commit.start_sec,
            offset_sec: commit.offset_sec,
            len_sec: commit.len_sec,
            gain: 1.0,
            ..Default::default()
        });
        let new_index = next.audio_clips.len() - 1;
        if let Some(prev) = commit.silence_clip_index {
            next.set_audio_clip_gain(prev, 0.0);
        }
        next.validate()?;

        let req = Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: operation_id(),
            expected_revision: Some(session.revision),
            expected_document_generation: None,
            command: Command::Batch {
                label: "record take".into(),
                edits: vec![Edit::Replace { project: next }],
            },
        };
        let previous = session.revision;
        let response = session.execute_checked(&req, |_, _| Ok(()));
        if let Some(err) = response.error {
            anyhow::bail!("{}: {}", err.code, err.message);
        }
        if session.revision != previous {
            let current_gen = self.document_generation.load(Ordering::Acquire);
            if let Ok(mut q) = self.cue_queue.lock() {
                q.stop_preview();
            }
            self.prune_stale_previews_locked(&session, current_gen);
            let runtime = format::resolve_assets(
                &session.project,
                &self.base.lock().unwrap(),
                &self.legacy,
            );
            if let Err(e) = self.tx.send(SequencerCommand::UpdateRevision {
                project: runtime,
                revision: session.revision,
                ack: self.ack.clone(),
            }) {
                *self.error.lock().unwrap() = Some(format!("sequencer disconnected: {e}"));
            }
            let clip_name = std::path::Path::new(&clip_path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or(clip_path);
            self.record_live_activity(
                "REC",
                format!("Committed take {clip_name} ({clip_len_sec:.1}s) on {clip_track}"),
                Some(format!("clip #{new_index} · r{}", session.revision)),
            );
        }
        Ok(new_index)
    }

    fn engine_status_for(&self, revision: u64, applied_revision: u64) -> String {
        let dropped = daw_core::audio::engine::DROPPED_AUDIO_EVENTS.load(Ordering::Relaxed);
        if let Some(e) = self.error.lock().unwrap().clone() {
            format!("failed: {e}")
        } else if self.sample_rate.load(Ordering::Relaxed) == 0 {
            "unavailable: audio output not initialized".into()
        } else if daw_core::audio::engine::AUDIO_STREAM_ERRORS.load(Ordering::Relaxed) > 0 {
            "failed: audio output stream error".into()
        } else if daw_core::audio::clap::CLAP_PROCESS_ERRORS.load(Ordering::Relaxed) > 0 {
            "failed: plugin processing error; inspect audio diagnostics".into()
        } else if daw_core::audio::clap::DROPPED_CLAP_EVENTS.load(Ordering::Relaxed) > 0 {
            "failed: plugin event overflow; inspect audio diagnostics".into()
        } else if daw_core::audio::mixer::SAMPLER_VOICE_STEALS.load(Ordering::Relaxed) > 0 {
            "overloaded: sampler voice limit reached; inspect audio diagnostics".into()
        } else if dropped > 0 {
            format!("failed: {dropped} audio events dropped; restart engine")
        } else if applied_revision < revision {
            "pending".into()
        } else {
            "applied".into()
        }
    }

    fn populate_host_fields(
        &self,
        response: &mut Response,
        command: &Command,
        document_generation: u64,
    ) {
        response.audio_diagnostics = Some(daw_core::audio::engine::diagnostics());
        if matches!(command, Command::InspectScope) {
            if let Ok(samples) = self.master_scope.try_lock() {
                response.master_scope = Some(
                    samples.recent_mono(1024).step_by(4).collect(),
                );
            }
        }
        response.project_directory = Some(self.base.lock().unwrap().clone());
        response.document_generation = Some(document_generation);
        response.project_file = self.project_file.lock().unwrap().clone();
        response.applied_revision = self.ack.load(Ordering::Acquire);
        response.loading_audio_resources =
            response.applied_revision < self.resources_pending_at.load(Ordering::Relaxed);
        response.playback_tick = self.tick.load(Ordering::Relaxed);
        response.playing =
            self.transport.load(Ordering::Relaxed) == daw_core::audio::input::TRANSPORT_ROLLING;
        response.engine_status =
            self.engine_status_for(response.revision, response.applied_revision);
        if let Ok(mut q) = self.cue_queue.lock() {
            q.poll_acks(response.applied_revision);
            if matches!(command, Command::Inspect | Command::ListCues) {
                q.expire_timed_out(now_epoch_ms());
                response.cues = q.entries.iter().cloned().collect();
            }
        }
        response.recording_phase = Some(
            match self.recording.status().phase {
                daw_core::audio::input::RecordPhase::Idle => "idle",
                daw_core::audio::input::RecordPhase::Armed => "armed",
                daw_core::audio::input::RecordPhase::AwaitingRoll => "awaiting_roll",
                daw_core::audio::input::RecordPhase::Recording => "recording",
            }
            .to_owned(),
        );
        response.live_clock = self.recording.poll_live_clock(response.project.project.time_signature);
        if matches!(
            command,
            Command::Inspect | Command::ListCues | Command::Batch { .. } | Command::Undo | Command::Redo
        ) {
            if let Ok(hist) = self.shared_history.lock() {
                response.shared_history = hist.clone();
            }
        }
    }

    fn record_live_activity(
        &self,
        kind: impl Into<String>,
        text: impl Into<String>,
        detail: Option<String>,
    ) {
        let seq = self.live_activity_version.fetch_add(1, Ordering::AcqRel) + 1;
        let mut guard = self
            .live_activity
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.push_front(LiveActivityEntry {
            seq,
            kind: kind.into(),
            text: text.into(),
            detail,
        });
        while guard.len() > MAX_LIVE_ACTIVITY {
            guard.pop_back();
        }
    }

    fn log_external_command(&self, cmd: &Command, resp: &Response, latency_ms: f64) {
        self.last_mcp_activity_ms
            .store(now_epoch_ms(), Ordering::Release);
        if let Some(ref err) = resp.error {
            self.record_live_activity(
                "ERR",
                format!("{}: {}", err.code, err.message),
                Some(format!("{latency_ms:.0} ms")),
            );
            return;
        }
        match cmd {
            Command::Inspect
            | Command::InspectScope
            | Command::ListCues
            | Command::LogLiveActivity { .. } => {}
            Command::Batch { label, .. } => {
                self.record_live_activity(
                    "EDIT",
                    label.clone(),
                    Some(format!("r{} · {latency_ms:.0} ms", resp.revision)),
                );
            }
            Command::ExtendHorizon { label, .. } => {
                self.record_live_activity(
                    "HORIZON",
                    label.clone(),
                    Some(format!("r{} · {latency_ms:.0} ms", resp.revision)),
                );
            }
            Command::ScheduledStartRecording { track_id, .. } => {
                self.record_live_activity(
                    "REC",
                    format!("Live jam start + recording on {track_id}"),
                    Some(format!("r{} · {latency_ms:.0} ms", resp.revision)),
                );
            }
            Command::StartRecording {
                track_id,
                count_in_bars,
            } => {
                self.record_live_activity(
                    "REC",
                    format!("Start recording on {track_id} ({count_in_bars}-bar count-in)"),
                    Some(format!("{latency_ms:.0} ms")),
                );
            }
            Command::StopRecording => {
                self.record_live_activity(
                    "REC",
                    "Stopped recording & committed take",
                    Some(format!("r{} · {latency_ms:.0} ms", resp.revision)),
                );
            }
            Command::SaveCheckpoint { label } => {
                self.record_live_activity(
                    "SAVE",
                    format!("Saved checkpoint “{label}”"),
                    Some(format!("r{}", resp.revision)),
                );
            }
            Command::SaveProject => {
                self.record_live_activity(
                    "SAVE",
                    "Saved .daw.json",
                    Some(format!("r{}", resp.revision)),
                );
            }
            Command::Undo | Command::Redo => {
                self.record_live_activity(
                    "HIST",
                    resp.recent_edit.clone(),
                    Some(format!("r{} · {latency_ms:.0} ms", resp.revision)),
                );
            }
            Command::Play => self.record_live_activity("TRANSPORT", "Play", None),
            Command::Pause => self.record_live_activity("TRANSPORT", "Pause", None),
            Command::Stop => self.record_live_activity("TRANSPORT", "Stop", None),
            Command::Seek { tick } => {
                self.record_live_activity("TRANSPORT", format!("Seek to tick {tick}"), None)
            }
            Command::Audition { track_id, notes } => {
                self.record_live_activity(
                    "AUDITION",
                    format!("Audition {} note(s) on {track_id}", notes.len()),
                    None,
                );
            }
            Command::Preview { label, .. } => {
                self.record_live_activity("PREVIEW", label.clone(), None);
            }
            Command::ClaimCue { client_id, .. } => {
                self.record_live_activity("CUE", format!("Claimed cue ({client_id})"), None);
            }
            Command::ReturnCueDraft { label, actor, .. } => {
                self.record_live_activity("CUE", format!("{actor}: {label}"), None);
            }
            Command::CancelCue { cue_id } => {
                self.record_live_activity("CUE", format!("Cancelled cue {cue_id}"), None);
            }
        }
    }

    fn execute(&self, request: &Request) -> Result<Response> {
        self.execute_at(request, None, false, false)
    }
    fn execute_at(
        &self,
        request: &Request,
        base: Option<&Path>,
        external: bool,
        replace_document: bool,
    ) -> Result<Response> {
        let t0 = std::time::Instant::now();
        let (mut response, wait_for_writer) = {
            let mut session = self
                .session
                .lock()
                .map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
            self.execute_locked(&mut session, request, base, external, replace_document, None)?
        };
        if wait_for_writer {
            self.recording
                .wait_until_take_finished(Duration::from_millis(2000));
            let current_gen = self.document_generation.load(Ordering::Acquire);
            let mut session = self
                .session
                .lock()
                .map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
            let mut refreshed = session.snapshot(&request.operation_id);
            self.populate_host_fields(&mut refreshed, &request.command, current_gen);
            session.cache_operation(request, &refreshed);
            response = refreshed;
        }
        if external {
            self.log_external_command(
                &request.command,
                &response,
                t0.elapsed().as_secs_f64() * 1000.0,
            );
        }
        Ok(response)
    }

    fn execute_locked(&self, session: &mut Session, request: &Request, base: Option<&Path>,
                      external: bool, replace_document: bool,
                      keeping: Option<(&str, &str)>) -> Result<(Response, bool)> {
        if matches!(request.command, Command::Inspect | Command::InspectScope) {
            self.inspect_count.fetch_add(1, Ordering::Relaxed);
        }
        let mut current_gen = self.document_generation.load(Ordering::Acquire);
        if !matches!(
            request.command,
            Command::Inspect | Command::InspectScope | Command::ListCues
        ) {
            if let Some(expected_gen) = request.expected_document_generation {
                if expected_gen != current_gen {
                    let mut response = session.snapshot(&request.operation_id);
                    response.error = Some(SessionError {
                        code: "document_changed".into(),
                        message: "The open document changed; reinspect session_state or project_summary before editing.".into(),
                    });
                    self.populate_host_fields(&mut response, &request.command, current_gen);
                    return Ok((response, false));
                }
            }
        }

        // SR4 · Handle cue queue commands directly against the bounded live queue.
        match &request.command {
            Command::ListCues => {
                let mut response = session.snapshot(&request.operation_id);
                self.populate_host_fields(&mut response, &request.command, current_gen);
                return Ok((response, false));
            }
            Command::LogLiveActivity { kind, text, detail } => {
                self.record_live_activity(kind.clone(), text.clone(), detail.clone());
                let mut response = session.snapshot(&request.operation_id);
                self.populate_host_fields(&mut response, &request.command, current_gen);
                return Ok((response, false));
            }
            Command::ClaimCue { client_id, cue_id } => {
                let mut response = session.snapshot(&request.operation_id);
                let mut q = self
                    .cue_queue
                    .lock()
                    .map_err(|_| anyhow::anyhow!("cue queue lock poisoned"))?;
                match q.claim(client_id, cue_id.as_deref(), current_gen, now_epoch_ms()) {
                    Ok(claimed) => {
                        response.claimed_cue = claimed;
                        response.cues = q.entries.iter().cloned().collect();
                    }
                    Err(err) => {
                        response.error = Some(SessionError {
                            code: "invalid_cue_claim".into(),
                            message: err.to_string(),
                        });
                    }
                }
                drop(q);
                self.populate_host_fields(&mut response, &request.command, current_gen);
                return Ok((response, false));
            }
            Command::CancelCue { cue_id } => {
                let mut response = session.snapshot(&request.operation_id);
                let mut q = self
                    .cue_queue
                    .lock()
                    .map_err(|_| anyhow::anyhow!("cue queue lock poisoned"))?;
                match q.cancel(cue_id) {
                    Ok(_) => {
                        response.cues = q.entries.iter().cloned().collect();
                    }
                    Err(err) => {
                        response.error = Some(SessionError {
                            code: "invalid_cue".into(),
                            message: err.to_string(),
                        });
                    }
                }
                drop(q);
                self.populate_host_fields(&mut response, &request.command, current_gen);
                return Ok((response, false));
            }
            Command::ReturnCueDraft {
                reply_id,
                cue_id,
                client_id,
                actor,
                label,
                base_revision,
                base_hash,
                edits,
                diff_summary,
                compared_render_id,
                compared_base_render_id,
            } => {
                let mut response = session.snapshot(&request.operation_id);
                let cur_hash = format::project_revision(&session.project)?;
                let mut q = self
                    .cue_queue
                    .lock()
                    .map_err(|_| anyhow::anyhow!("cue queue lock poisoned"))?;
                match q.return_draft(
                    &session.project,
                    session.revision,
                    &cur_hash,
                    current_gen,
                    reply_id.clone(),
                    cue_id.clone(),
                    client_id.clone(),
                    actor.clone(),
                    label.clone(),
                    *base_revision,
                    base_hash.clone(),
                    edits.clone(),
                    diff_summary.clone(),
                    compared_render_id.clone(),
                    compared_base_render_id.clone(),
                    now_epoch_ms(),
                ) {
                    Ok(_) => {
                        response.cues = q.entries.iter().cloned().collect();
                    }
                    Err(err) => {
                        response.error = Some(SessionError {
                            code: "invalid_cue_draft".into(),
                            message: err.to_string(),
                        });
                    }
                }
                drop(q);
                self.populate_host_fields(&mut response, &request.command, current_gen);
                return Ok((response, false));
            }
            Command::SaveProject => {
                if let Some(mut cached) = session.replay_operation(request) {
                    self.populate_host_fields(&mut cached, &request.command, current_gen);
                    return Ok((cached, false));
                }
                let mut response = session.snapshot(&request.operation_id);
                if let Some(err) = self.check_request_envelope(session, request) {
                    response.error = Some(err);
                    self.populate_host_fields(&mut response, &request.command, current_gen);
                    return Ok((response, false));
                }
                let base = self.base.lock().unwrap().clone();
                let file_name = self.project_file.lock().unwrap().clone();
                let Some(file_name) = file_name else {
                    response.error = Some(SessionError {
                        code: "no_project_path".into(),
                        message: "No project file path is associated with this session.".into(),
                    });
                    self.populate_host_fields(&mut response, &request.command, current_gen);
                    return Ok((response, false));
                };
                let path = base.join(file_name);
                let expected = self.expected_disk_hash.lock().unwrap().clone();
                match format::save_if_unchanged(&session.project, &path, expected.as_deref()) {
                    Ok(new_hash) => {
                        *self.expected_disk_hash.lock().unwrap() = Some(new_hash);
                        session.cache_operation(request, &response);
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        let code = if msg.contains("save conflict") {
                            "save_conflict"
                        } else {
                            "save_failed"
                        };
                        response.error = Some(SessionError {
                            code: code.into(),
                            message: msg,
                        });
                    }
                }
                self.populate_host_fields(&mut response, &request.command, current_gen);
                return Ok((response, false));
            }
            Command::SaveCheckpoint { label } => {
                if let Some(mut cached) = session.replay_operation(request) {
                    self.populate_host_fields(&mut cached, &request.command, current_gen);
                    return Ok((cached, false));
                }
                let mut response = session.snapshot(&request.operation_id);
                if let Some(err) = self.check_request_envelope(session, request) {
                    response.error = Some(err);
                    self.populate_host_fields(&mut response, &request.command, current_gen);
                    return Ok((response, false));
                }
                let trimmed = label.trim();
                if trimmed.is_empty() {
                    response.error = Some(SessionError {
                        code: "invalid_checkpoint".into(),
                        message: "checkpoint label must not be empty".into(),
                    });
                    self.populate_host_fields(&mut response, &request.command, current_gen);
                    return Ok((response, false));
                }
                let base = self.base.lock().unwrap().clone();
                let file_name = self.project_file.lock().unwrap().clone();
                let id = sanitize_checkpoint_id(&base, trimmed, session.revision);
                match format::save_named_version(
                    &base,
                    &self.legacy,
                    &session.project,
                    &id,
                    trimmed,
                    "",
                    None,
                    None,
                    file_name.as_deref(),
                ) {
                    Ok(_) => session.cache_operation(request, &response),
                    Err(err) => {
                        response.error = Some(SessionError {
                            code: "checkpoint_failed".into(),
                            message: err.to_string(),
                        });
                    }
                }
                self.populate_host_fields(&mut response, &request.command, current_gen);
                return Ok((response, false));
            }
            Command::StartRecording {
                track_id,
                count_in_bars,
            } => {
                if let Some(mut cached) = session.replay_operation(request) {
                    self.populate_host_fields(&mut cached, &request.command, current_gen);
                    return Ok((cached, false));
                }
                let mut response = session.snapshot(&request.operation_id);
                if let Some(err) = self.check_request_envelope(session, request) {
                    response.error = Some(err);
                    self.populate_host_fields(&mut response, &request.command, current_gen);
                    return Ok((response, false));
                }
                if let Err(err) = self.check_audio_ready().and_then(|()| self.recording.check_input_armed()) {
                    response.error = Some(err);
                    self.populate_host_fields(&mut response, &request.command, current_gen);
                    return Ok((response, false));
                }
                if !session
                    .project
                    .tracks
                    .iter()
                    .any(|t| &t.id == track_id && t.track_type == TrackType::Audio)
                {
                    response.error = Some(SessionError {
                        code: "invalid_track".into(),
                        message: format!("track '{track_id}' is missing or not an audio track"),
                    });
                    self.populate_host_fields(&mut response, &request.command, current_gen);
                    return Ok((response, false));
                }
                let base = self.base.lock().unwrap().clone();
                let rollback =
                    self.recording
                        .begin_take_session(track_id, *count_in_bars, Some(&base));
                if let Err(e) = self.tx.send(SequencerCommand::RecordStart {
                    count_in_bars: *count_in_bars,
                }) {
                    self.recording.rollback_take_session(rollback);
                    let msg = format!("sequencer disconnected: {e}");
                    *self.error.lock().unwrap() = Some(msg.clone());
                    response.error = Some(SessionError {
                        code: "sequencer_disconnected".into(),
                        message: msg,
                    });
                    self.populate_host_fields(&mut response, &request.command, current_gen);
                    return Ok((response, false));
                }
                self.play_requested.store(true, Ordering::Relaxed);
                session.cache_operation(request, &response);
                self.populate_host_fields(&mut response, &request.command, current_gen);
                return Ok((response, false));
            }
            Command::StopRecording => {
                if let Some(mut cached) = session.replay_operation(request) {
                    self.populate_host_fields(&mut cached, &request.command, current_gen);
                    return Ok((cached, false));
                }
                let mut response = session.snapshot(&request.operation_id);
                if let Some(err) = self.check_request_envelope(session, request) {
                    response.error = Some(err);
                    self.populate_host_fields(&mut response, &request.command, current_gen);
                    return Ok((response, false));
                }
                let (awaiting_final, writer_notified) = self.recording.stop_take_checked(false);
                let wait_for_writer =
                    awaiting_final && writer_notified && self.recording.has_commit_sink();
                if !wait_for_writer {
                    session.cache_operation(request, &response);
                }
                self.populate_host_fields(&mut response, &request.command, current_gen);
                return Ok((response, wait_for_writer));
            }
            Command::ScheduledStartRecording {
                edits,
                track_id,
                target_device_frame,
                count_in_bars,
            } => {
                if let Some(mut cached) = session.replay_operation(request) {
                    self.populate_host_fields(&mut cached, &request.command, current_gen);
                    return Ok((cached, false));
                }
                if let Some(err) = self.check_request_envelope(session, request) {
                    let mut response = session.snapshot(&request.operation_id);
                    response.error = Some(err);
                    self.populate_host_fields(&mut response, &request.command, current_gen);
                    return Ok((response, false));
                }
                if let Err(err) = self.check_audio_ready().and_then(|()| self.recording.check_input_armed()) {
                    let mut response = session.snapshot(&request.operation_id);
                    response.error = Some(err);
                    self.populate_host_fields(&mut response, &request.command, current_gen);
                    return Ok((response, false));
                }
                let previous = session.revision;
                let mut loads_resources = false;
                let staged_project = if !edits.is_empty() {
                    // Validate candidate, resource-pause gate, and target track without mutating `session`.
                    let mut staged = match Session::new(session.project.clone()) {
                        Ok(s) => s,
                        Err(err) => {
                            let mut response = session.snapshot(&request.operation_id);
                            response.error = Some(SessionError {
                                code: "invalid_edit".into(),
                                message: err.to_string(),
                            });
                            self.populate_host_fields(&mut response, &request.command, current_gen);
                            return Ok((response, false));
                        }
                    };
                    if let Err(err) = staged.apply_silent(edits) {
                        let mut response = session.snapshot(&request.operation_id);
                        response.error = Some(SessionError {
                            code: "invalid_edit".into(),
                            message: err.to_string(),
                        });
                        self.populate_host_fields(&mut response, &request.command, current_gen);
                        return Ok((response, false));
                    }
                    loads_resources = changes_playback_resources(&session.project, &staged.project);
                    if external
                        && loads_resources
                        && (self.play_requested.load(Ordering::Relaxed)
                            || self.transport.load(Ordering::Acquire) != TRANSPORT_STOPPED)
                    {
                        let mut response = session.snapshot(&request.operation_id);
                        response.error = Some(SessionError {
                            code: "resources_require_pause".into(),
                            message: "Pause playback before applying changes that load instruments or audio assets.".into(),
                        });
                        self.populate_host_fields(&mut response, &request.command, current_gen);
                        return Ok((response, false));
                    }
                    if !staged
                        .project
                        .tracks
                        .iter()
                        .any(|t| &t.id == track_id && t.track_type == TrackType::Audio)
                    {
                        let mut response = session.snapshot(&request.operation_id);
                        response.error = Some(SessionError {
                            code: "invalid_track".into(),
                            message: format!("track '{track_id}' is missing or not an audio track"),
                        });
                        self.populate_host_fields(&mut response, &request.command, current_gen);
                        return Ok((response, false));
                    }
                    Some(staged.project)
                } else {
                    if !session
                        .project
                        .tracks
                        .iter()
                        .any(|t| &t.id == track_id && t.track_type == TrackType::Audio)
                    {
                        let mut response = session.snapshot(&request.operation_id);
                        response.error = Some(SessionError {
                            code: "invalid_track".into(),
                            message: format!("track '{track_id}' is missing or not an audio track"),
                        });
                        self.populate_host_fields(&mut response, &request.command, current_gen);
                        return Ok((response, false));
                    }
                    None
                };

                let base = self.base.lock().unwrap().clone();
                let target_revision = if staged_project.is_some() {
                    previous + 1
                } else {
                    previous
                };
                let runtime_source = staged_project.as_ref().unwrap_or(&session.project);
                let runtime = format::resolve_assets(runtime_source, &base, &self.legacy);
                let rollback =
                    self.recording
                        .begin_take_session(track_id, *count_in_bars, Some(&base));
                let mapped_target_device_frame =
                    self.map_target_device_frame(*target_device_frame);
                if let Err(e) = self.tx.send(SequencerCommand::ScheduledRecordStart {
                    project: Box::new(runtime),
                    revision: target_revision,
                    count_in_bars: *count_in_bars,
                    target_device_frame: mapped_target_device_frame,
                    ack: Some(self.ack.clone()),
                }) {
                    self.recording.rollback_take_session(rollback);
                    let msg = format!("sequencer disconnected: {e}");
                    *self.error.lock().unwrap() = Some(msg.clone());
                    let mut response = session.snapshot(&request.operation_id);
                    response.error = Some(SessionError {
                        code: "sequencer_disconnected".into(),
                        message: msg,
                    });
                    self.populate_host_fields(&mut response, &request.command, current_gen);
                    return Ok((response, false));
                }

                // Commit edits as one shared undo step (updating `recent_edit` and `completed`).
                let mut response = session.execute_checked(request, |_, _| Ok(()));
                if session.revision != previous {
                    if loads_resources {
                        self.resources_pending_at
                            .store(session.revision, Ordering::Relaxed);
                    }
                    if let Ok(mut q) = self.cue_queue.lock() {
                        q.stop_preview();
                    }
                    self.prune_stale_previews_locked(session, current_gen);
                }
                self.play_requested.store(true, Ordering::Relaxed);
                self.populate_host_fields(&mut response, &request.command, current_gen);
                return Ok((response, false));
            }
            _ => {}
        }
        let previous = session.revision;
        let duplicate = session.has_operation(&request.operation_id);
        let current_base = session.project_directory.clone();
        let mut loads_resources = false;
        let mut response = session.execute_checked(request, |current, candidate| {
            if let Some((next, next_base)) = candidate {
                loads_resources = base.or(next_base) != current_base.as_deref()
                    || changes_playback_resources(current, next);
                if external && loads_resources
                    && (self.play_requested.load(Ordering::Relaxed)
                        || self.transport.load(Ordering::Acquire) != TRANSPORT_STOPPED)
                {
                    return Err(SessionError {
                        code: "resources_require_pause".into(),
                        message: "Pause playback before applying changes that load instruments or audio assets.".into(),
                    });
                }
            } else {
                self.check_audio_ready()?;
            }
            Ok(())
        });
        if response.error.is_none() && !duplicate {
            if session.revision != previous || matches!(request.command, Command::Pause | Command::Stop | Command::Seek { .. }) {
                let mut q = self.cue_queue.lock().unwrap();
                if q.preview.as_ref().is_some_and(|(c, r, _)| keeping == Some((c.as_str(), r.as_str()))) {
                    // Keep the playing notes until UpdateRevision swaps in this
                    // exact project at the next bar. Avoid a brief return to A.
                    q.preview = None;
                } else {
                    q.stop_preview();
                }
            }
            if replace_document {
                current_gen = self.document_generation.fetch_add(1, Ordering::AcqRel) + 1;
                self.reconcile_previews_locked(session);
                if let Ok(mut q) = self.cue_queue.lock() {
                    q.clear_for_document_switch();
                }
                if let Ok(mut hist) = self.shared_history.lock() {
                    hist.clear();
                }
            } else if matches!(
                request.command,
                Command::Undo | Command::Redo | Command::Pause | Command::Stop
            ) {
                self.reconcile_previews_locked(session);
            } else if session.revision != previous {
                self.prune_stale_previews_locked(session, current_gen);
            }
            if let Some(base) = base {
                session.project_directory = Some(base.to_path_buf());
            }
            if let Some(base) = &session.project_directory {
                *self.base.lock().unwrap() = base.clone();
            }
            let command = if session.revision != previous {
                if loads_resources {
                    self.resources_pending_at
                        .store(session.revision, Ordering::Relaxed);
                }
                let runtime = format::resolve_assets(
                    &session.project,
                    &self.base.lock().unwrap(),
                    &self.legacy,
                );
                Some(SequencerCommand::UpdateRevision {
                    project: runtime,
                    revision: session.revision,
                    ack: self.ack.clone(),
                })
            } else {
                match request.command {
                    Command::Play => {
                        self.play_requested.store(true, Ordering::Relaxed);
                        Some(SequencerCommand::Play)
                    }
                    Command::Pause => {
                        self.play_requested.store(false, Ordering::Relaxed);
                        Some(SequencerCommand::Pause)
                    }
                    Command::Stop => {
                        self.play_requested.store(false, Ordering::Relaxed);
                        self.tx.send(SequencerCommand::Pause)?;
                        Some(SequencerCommand::Seek(0))
                    }
                    Command::Seek { tick } => Some(SequencerCommand::Seek(tick)),
                    Command::Audition {
                        ref track_id,
                        ref notes,
                    } => Some(SequencerCommand::Audition {
                        track_id: track_id.clone(),
                        notes: notes.clone(),
                    }),
                    _ => None,
                }
            };
            if let Some(command) = command {
                if let Err(e) = self.tx.send(command) {
                    *self.error.lock().unwrap() = Some(format!("sequencer disconnected: {e}"));
                }
            }
        }
        self.populate_host_fields(&mut response, &request.command, current_gen);
        Ok((response, false))
    }
}
/// The shared song as a frontend last saw it.
#[derive(Clone)]
struct Seen {
    revision: u64,
    hash: String,
    project: Arc<Project>,
}

impl Seen {
    fn new(state: &Response) -> Self {
        Self {
            revision: state.revision,
            hash: state.project_hash.clone(),
            project: Arc::new(state.project.clone()),
        }
    }

    fn first(service: &Service, hash: String) -> Arc<Mutex<Self>> {
        let project = Arc::new(service.session.lock().unwrap().project.clone());
        Arc::new(Mutex::new(Self { revision: 0, hash, project }))
    }
}

#[derive(Clone)]
pub struct LiveSession {
    service: Arc<Service>,
    seen: Arc<Mutex<Seen>>,
    synced_generation: Arc<Mutex<Option<u64>>>,
    pub socket: PathBuf,
}
impl LiveSession {
    #[cfg(unix)]
    pub fn start(
        project: Project,
        project_path: Option<&Path>,
        host: &crate::Host,
    ) -> Result<Self> {
        let (service, hash) = Self::host_service(project, project_path, host)?;
        Self::bind(
            service,
            hash,
            runtime_dir()?.join(format!(
                "{}-{}.sock",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            )),
        )
    }

    /// Keep local editing, undo and rehearsal available if IPC is unavailable.
    pub fn local(project: Project, project_path: Option<&Path>, host: &crate::Host) -> Result<Self> {
        let (service, hash) = Self::host_service(project, project_path, host)?;
        Ok(Self {
            seen: Seen::first(&service, hash),
            service,
            synced_generation: Arc::new(Mutex::new(None)),
            socket: PathBuf::new(),
        })
    }

    fn host_service(project: Project, project_path: Option<&Path>, host: &crate::Host)
        -> Result<(Arc<Service>, String)> {
        let hash = format::project_revision(&project)?;
        let mut session = Session::new(project)?;
        let base = song_folder(project_path)?;
        session.project_directory = Some(base.clone());
        let disk_hash = project_path.and_then(|p| format::revision(p).ok().flatten());
        let service = Arc::new(Service {
            session: Mutex::new(session),
            tx: host.cmd_tx.clone(),
            ack: Arc::new(AtomicU64::new(0)),
            sample_rate: host.sample_rate.clone(),
            audio_clock: Arc::clone(&host.audio_clock),
            tick: host.playback_tick.clone(),
            transport: host.transport_state.clone(),
            play_requested: AtomicBool::new(false),
            resources_pending_at: AtomicU64::new(0),
            error: host.engine_error.clone(),
            master_scope: host.vis_buf.clone(),
            base: Mutex::new(base),
            project_file: Mutex::new(
                project_path
                    .and_then(Path::file_name)
                    .map(|n| n.to_string_lossy().into_owned()),
            ),
            expected_disk_hash: Mutex::new(disk_hash),
            legacy: std::env::current_dir()?,
            document_generation: AtomicU64::new(1),
            inspect_count: AtomicU64::new(0),
            hash_count: AtomicU64::new(0),
            active_previews: Mutex::new(HashMap::new()),
            cue_queue: Mutex::new(CueQueue::default()),
            shared_history: Mutex::new(Vec::new()),
            recording: host.recording.clone(),
            live_activity: Mutex::new(std::collections::VecDeque::new()),
            live_activity_version: AtomicU64::new(0),
            last_mcp_activity_ms: AtomicU64::new(0),
            #[cfg(unix)]
            shutdown_wake: Mutex::new(None),
        });
        host.recording
            .attach_commit_sink(Arc::new(ServiceCommitSink(Arc::downgrade(&service))));
        Ok((service, hash))
    }

    /// Start a headless live session bound to `socket` with no audio device
    /// or MIDI hardware (for benchmarks and deterministic tests).
    #[cfg(unix)]
    pub fn start_headless(
        project: Project,
        project_path: Option<&Path>,
        socket: PathBuf,
    ) -> Result<(Self, crossbeam_channel::Receiver<SequencerCommand>)> {
        let (service, hash, rx) = Self::headless_service(project, project_path)?;
        let live = Self::bind(service, hash, socket)?;
        Ok((live, rx))
    }

    #[cfg(unix)]
    fn headless_service(project: Project, project_path: Option<&Path>)
        -> Result<(Arc<Service>, String, crossbeam_channel::Receiver<SequencerCommand>)> {
        let hash = format::project_revision(&project)?;
        let base_dir = song_folder(project_path)?;
        let mut session = Session::new(project)?;
        session.project_directory = Some(base_dir.clone());
        let (tx, rx) = crossbeam_channel::unbounded();
        let sample_rate = Arc::new(AtomicU32::new(44_100));
        let transport = Arc::new(AtomicU8::new(0));
        let take_gate = Arc::new(AtomicU32::new(0));
        let roll_start_tick = Arc::new(AtomicU32::new(0));
        let recording = RecordingController::new(
            tx.clone(),
            take_gate,
            roll_start_tick,
            Arc::clone(&transport),
            Arc::clone(&sample_rate),
            None,
        );
        let disk_hash = project_path.and_then(|p| format::revision(p).ok().flatten());
        let service = Arc::new(Service {
            session: Mutex::new(session),
            tx,
            ack: Arc::new(AtomicU64::new(0)),
            sample_rate,
            audio_clock: Arc::new(daw_core::audio::scheduling::AudioClock::default()),
            tick: Arc::new(AtomicU32::new(0)),
            transport,
            play_requested: AtomicBool::new(false),
            resources_pending_at: AtomicU64::new(0),
            error: Arc::new(Mutex::new(None)),
            master_scope: Default::default(),
            base: Mutex::new(base_dir),
            project_file: Mutex::new(
                project_path
                    .and_then(Path::file_name)
                    .map(|n| n.to_string_lossy().into_owned()),
            ),
            expected_disk_hash: Mutex::new(disk_hash),
            legacy: std::env::current_dir()?,
            document_generation: AtomicU64::new(1),
            inspect_count: AtomicU64::new(0),
            hash_count: AtomicU64::new(0),
            active_previews: Mutex::new(HashMap::new()),
            cue_queue: Mutex::new(CueQueue::default()),
            shared_history: Mutex::new(Vec::new()),
            recording: recording.clone(),
            live_activity: Mutex::new(std::collections::VecDeque::new()),
            live_activity_version: AtomicU64::new(0),
            last_mcp_activity_ms: AtomicU64::new(0),
            #[cfg(unix)]
            shutdown_wake: Mutex::new(None),
        });
        recording.attach_commit_sink(Arc::new(ServiceCommitSink(Arc::downgrade(&service))));
        Ok((service, hash, rx))
    }
    #[cfg(unix)]
    fn bind(service: Arc<Service>, hash: String, socket: PathBuf) -> Result<Self> {
        // Before agents can connect and change the song.
        let seen = Seen::first(&service, hash);
        let listener = UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let (wake_rx, wake_tx) = wake_pipe()?;
        *service.shutdown_wake.lock().unwrap() = Some(wake_tx);
        let weak = Arc::downgrade(&service);
        let cleanup = socket.clone();
        std::thread::spawn(move || {
            let _wake_guard = wake_rx;
            let listener_fd = listener.as_raw_fd();
            let wake_fd = _wake_guard.read_fd;
            'outer: loop {
                // Drain all queued connections in arrival order before sleeping in poll(2).
                loop {
                    let Some(service) = weak.upgrade() else {
                        break 'outer;
                    };
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                            let result = (|| -> Result<()> {
                                let mut text = String::new();
                                let read = BufReader::new(&stream)
                                    .take(MAX_MESSAGE)
                                    .read_line(&mut text)?;
                                if read == 0 {
                                    return Ok(()); // Session discovery probes the socket.
                                }
                                ensure!(
                                    text.ends_with('\n'),
                                    "session request truncated or exceeds 16 MiB limit"
                                );
                                let req: Request = serde_json::from_str(&text)?;
                                let response = service.execute_at(&req, None, true, false)?;
                                let mut payload = serde_json::to_vec(&response)?;
                                payload.push(b'\n');
                                ensure!(
                                    payload.len() <= MAX_MESSAGE as usize,
                                    "session response exceeds 16 MiB limit"
                                );
                                stream.write_all(&payload)?;
                                stream.flush()?;
                                Ok(())
                            })();
                            if let Err(e) = result {
                                eprintln!("session request: {e}");
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => break 'outer,
                    }
                }
                if weak.strong_count() == 0 {
                    break;
                }
                let mut pfds = [
                    libc::pollfd {
                        fd: listener_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wake_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                // SAFETY: `pfds` is a valid 2-element array of open descriptors.
                let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if pfds[1].revents != 0 {
                    break;
                }
            }
            let _ = std::fs::remove_file(cleanup);
        });
        Ok(Self {
            seen,
            service,
            synced_generation: Arc::new(Mutex::new(None)),
            socket,
        })
    }
    /// Small UI status read sharing the exact engine-status rules with
    /// `Service::execute_at`: never clones or hashes the project.
    pub fn status(&self) -> SessionStatus {
        let (revision, recent_edit) = {
            let session = self.service.session.lock().unwrap();
            (session.revision, session.recent_edit.clone())
        };
        let applied_revision = self.service.ack.load(Ordering::Acquire);
        let loading_audio_resources =
            applied_revision < self.service.resources_pending_at.load(Ordering::Relaxed);
        let playing =
            self.service.transport.load(Ordering::Acquire) == daw_core::audio::input::TRANSPORT_ROLLING;
        let playback_tick = self.service.tick.load(Ordering::Relaxed);
        let document_generation = self.service.document_generation.load(Ordering::Acquire);
        let engine_status = self.service.engine_status_for(revision, applied_revision);
        SessionStatus {
            playing,
            playback_tick,
            revision,
            applied_revision,
            document_generation,
            loading_audio_resources,
            engine_status,
            recent_edit,
            audio_diagnostics: daw_core::audio::engine::diagnostics(),
        }
    }
    /// Small UI status read: never clone or serialize the project during paint.
    pub fn status_line(&self) -> String {
        let st = self.status();
        let health = if st.loading_audio_resources && st.engine_status == "pending" {
            "loading audio resources".to_string()
        } else if st.engine_status == "applied"
            && daw_core::audio::engine::LATE_AUDIO_EVENTS.load(Ordering::Relaxed) > 0
        {
            format!(
                "late audio events: {}",
                daw_core::audio::engine::LATE_AUDIO_EVENTS.load(Ordering::Relaxed)
            )
        } else {
            st.engine_status
        };
        format!("Session r{} · {} · {}", st.revision, health, st.recent_edit)
    }
    pub fn inspect_count(&self) -> u64 {
        self.service.inspect_count.load(Ordering::Relaxed)
    }
    pub fn hash_count(&self) -> u64 {
        self.service.hash_count.load(Ordering::Relaxed)
    }
    /// Test helper: set/clear the simulated host transport and engine error on a headless session.
    pub fn set_headless_runtime_state(&self, playing: bool, error: Option<String>) {
        self.service.transport.store(
            if playing {
                daw_core::audio::input::TRANSPORT_ROLLING
            } else {
                TRANSPORT_STOPPED
            },
            Ordering::Release,
        );
        *self.service.error.lock().unwrap() = error;
    }

    /// Test helper: set the simulated host playback tick on a headless session.
    pub fn set_headless_playback_tick(&self, tick: u32) {
        self.service.tick.store(tick, Ordering::Release);
    }
    pub fn playing(&self) -> bool {
        self.service.transport.load(Ordering::Acquire) == daw_core::audio::input::TRANSPORT_ROLLING
    }
    pub fn transport(&self, command: Command) -> Result<()> {
        let revision = self.service.session.lock().unwrap().revision;
        let response = self.service.execute(&Request {
            version: 1,
            operation_id: operation_id(),
            expected_revision: Some(revision),
            expected_document_generation: None,
            command,
        })?;
        if let Some(error) = response.error {
            anyhow::bail!("{}: {}", error.code, error.message);
        }
        Ok(())
    }

    /// Arm a local take and queue its count-in as one transport action. The
    /// callback arms capture before the sequencer can roll.
    pub fn start_recording(&self, count_in_bars: u8, arm: impl FnOnce()) -> Result<()> {
        let _session = self
            .service
            .session
            .lock()
            .map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
        self.service.check_audio_ready()?;
        arm();
        self.service
            .tx
            .send(SequencerCommand::RecordStart { count_in_bars })?;
        self.service.play_requested.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Arm a local take via the shared `RecordingController` and queue
    /// `SequencerCommand::RecordStart` atomically under the session lock.
    pub fn start_recording_on_track(&self, track_id: &str, count_in_bars: u8) -> Result<()> {
        let _session = self
            .service
            .session
            .lock()
            .map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
        self.service.check_audio_ready()?;
        let base = self.service.base.lock().unwrap().clone();
        let rollback = self
            .service
            .recording
            .begin_take_session(track_id, count_in_bars, Some(&base));
        if let Err(e) = self
            .service
            .tx
            .send(SequencerCommand::RecordStart { count_in_bars })
        {
            self.service.recording.rollback_take_session(rollback);
            return Err(e.into());
        }
        self.service.play_requested.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Last on-disk SHA-256 hash observed or written by `Service`.
    pub fn expected_disk_hash(&self) -> Option<String> {
        self.service.expected_disk_hash.lock().unwrap().clone()
    }

    /// Update `Service::expected_disk_hash` after a direct frontend save.
    pub fn set_expected_disk_hash(&self, hash: Option<String>) {
        *self.service.expected_disk_hash.lock().unwrap() = hash;
    }

    /// Shared `RecordingController` owned by `daw-io`.
    pub fn recording(&self) -> &RecordingController {
        &self.service.recording
    }

    /// Output `AudioClock` shared with `Service` (and the engine/sequencer in live mode).
    pub fn audio_clock(&self) -> Arc<daw_core::audio::scheduling::AudioClock> {
        Arc::clone(&self.service.audio_clock)
    }

    /// Commit a finalized recorded audio clip bypassing `resources_require_pause`.
    pub fn commit_recorded_take(&self, commit: RecordedClipCommit) -> Result<usize> {
        self.service.commit_recorded_take(commit)
    }

    /// Headless integration helper mirroring `RecordingController::commit_take_for_test`.
    pub fn commit_take_for_test(&self, commit: RecordedClipCommit) -> Result<usize> {
        self.service.commit_recorded_take(commit)
    }

    /// Current undo stack depth (for asserting silent horizon edits).
    pub fn undo_len(&self) -> usize {
        self.service.session.lock().unwrap().undo_len()
    }

    /// Monotonic counter incremented whenever a live MCP/chat activity entry is added or cleared.
    pub fn live_activity_version(&self) -> u64 {
        self.service.live_activity_version.load(Ordering::Acquire)
    }

    /// Snapshot of live MCP/chat activity entries (newest first).
    pub fn live_activity(&self) -> Vec<LiveActivityEntry> {
        self.service
            .live_activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Clear live MCP/chat activity entries.
    pub fn clear_live_activity(&self) {
        self.service
            .live_activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.service
            .live_activity_version
            .fetch_add(1, Ordering::AcqRel);
    }

    /// Epoch milliseconds of the most recent external socket (MCP) request, or `0` if none yet.
    pub fn last_mcp_activity_ms(&self) -> u64 {
        self.service.last_mcp_activity_ms.load(Ordering::Acquire)
    }

    /// Poll and return the latest live guitar clock estimate from the armed audio input.
    pub fn live_clock(&self) -> Option<daw_core::session::LiveClockSnapshot> {
        let time_signature = self.service.session.lock().ok()?.project.project.time_signature;
        self.service.recording.poll_live_clock(time_signature)
    }
    pub fn inspect(&self) -> Result<Response> {
        self.service.execute(&Request {
            version: 1,
            operation_id: operation_id(),
            expected_revision: None,
            expected_document_generation: None,
            command: Command::Inspect,
        })
    }
    pub fn document_generation(&self) -> u64 {
        self.service.document_generation.load(Ordering::Acquire)
    }
    pub fn project_directory(&self) -> PathBuf {
        self.service.base.lock().unwrap().clone()
    }
    pub fn runtime_project(&self, project: &Project) -> Project {
        format::resolve_assets(project, &self.project_directory(), &self.service.legacy)
    }
    pub fn set_base(&self, path: &Path) {
        let base = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let mut session = self.service.session.lock().unwrap();
        session.project_directory = Some(base.clone());
        *self.service.base.lock().unwrap() = base;
    }
    /// Local editors stage a project, then atomically publish against the last
    /// revision they observed. If both sides edited, retain local work and fail.
    pub fn submit(&self, project: &Project) -> Result<()> {
        self.submit_at(project, None, false)
    }
    /// Replace the open document (New, Open, or Save As) and advance the
    /// transient document generation so connected agents must reinspect first.
    pub fn replace_document(&self, project: &Project, path: Option<&Path>) -> Result<()> {
        self.submit_at(project, path, true)?;
        *self.service.expected_disk_hash.lock().unwrap() =
            path.and_then(|p| format::revision(p).ok().flatten());
        Ok(())
    }

    /// Current open project file name (basename only), when known.
    pub fn project_file_name(&self) -> Option<String> {
        self.service.project_file.lock().unwrap().clone()
    }

    /// Only an explicit Save As may move history between project directories (or
    /// clone history for a renamed copy in the same directory).
    pub fn adopt_saved_copy(&self, project: &Project, path: &Path) -> Result<()> {
        let from = self.project_directory();
        let from_file = self.project_file_name();
        let abs = std::path::absolute(path)?;
        let to = abs
            .parent()
            .ok_or_else(|| anyhow::anyhow!("destination path needs a parent directory"))?
            .to_owned();
        let to_file = abs
            .file_name()
            .map(|n| n.to_string_lossy().into_owned());
        if from != to || from_file != to_file {
            format::copy_named_versions_for_project(
                &from,
                &to,
                from_file.as_deref(),
                to_file.as_deref(),
            )?;
        }
        self.replace_document(project, Some(path))
    }

    /// H6 · Persist a durable named version of the current open song under
    /// `<project_dir>/versions/<id>/`.
    pub fn save_named_version(
        &self,
        id: &str,
        name: &str,
        notes: &str,
        parent_id: Option<&str>,
        source_range: Option<[u32; 2]>,
    ) -> Result<format::NamedVersionManifest> {
        let state = self.inspect()?;
        let base = self.project_directory();
        let file = self.project_file_name();
        format::save_named_version(
            &base,
            &self.service.legacy,
            &state.project,
            id,
            name,
            notes,
            parent_id,
            source_range,
            file.as_deref(),
        )
    }

    /// H6 · List published durable named versions belonging to the current song.
    pub fn list_named_versions(&self) -> Result<(Vec<format::NamedVersionSummary>, Vec<String>)> {
        let file = self.project_file_name();
        format::list_named_versions_for_project(&self.project_directory(), file.as_deref())
    }

    /// H6 · Load a durable named version read-only for preview without mutating the open song.
    pub fn preview_named_version(&self, id: &str) -> Result<format::LoadedNamedVersion> {
        let song = self.project_file_name();
        format::load_project_version(&self.project_directory(), &self.service.legacy, id, song.as_deref())
    }

    /// H6 · Restore a durable named version as one checked undoable batch edit,
    /// preserving the current song untouched on any load/validation/revision error.
    pub fn restore_named_version(&self, id: &str) -> Result<Response> {
        // Pin the open song first: opening another one while the version loads
        // must fail the restore, not redirect it.
        let seen = self.seen.lock().unwrap().clone();
        let doc_gen = self.document_generation();
        let loaded = self.preview_named_version(id)?;
        let resp = self.service.execute(&Request {
            version: 1,
            operation_id: operation_id(),
            expected_revision: Some(seen.revision),
            expected_document_generation: Some(doc_gen),
            command: Command::Batch {
                label: format!("Restore version: {}", loaded.manifest.name),
                edits: vec![Edit::Replace {
                    project: loaded.project,
                }],
            },
        })?;
        if let Some(e) = &resp.error {
            anyhow::bail!("{}: {}", e.code, e.message);
        }
        *self.seen.lock().unwrap() = Seen::new(&resp);
        Ok(resp)
    }

    // ── SR4 / SR5 · Studio Room bounded cue queue & checked take acceptance ──

    /// Import one player reply against the exact snapshot copied by the musician.
    /// The clipboard cannot supply a command, project, lease or comparison ID.
    pub fn import_player_reply(&self, req: CueRequest, raw: &str) -> Result<String> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Reply { kind: String, text: String, parts: Vec<Part>, mix: Vec<serde::de::IgnoredAny> }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Part { track_id: String, notes: Vec<PlayedNote> }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct PlayedNote { pitch: u8, tick: u32, duration: u32, vel: u8 }

        anyhow::ensure!(raw.len() <= 65536, "reply exceeds 64 KiB");
        let reply: Reply = serde_json::from_str(raw)?;
        anyhow::ensure!(!reply.text.trim().is_empty() && reply.text.chars().count() <= 1200 && reply.mix.is_empty(),
            "expected a short player reply without mix changes");
        let song = self.service.session.lock().unwrap();
        anyhow::ensure!(req.document_generation == Some(self.document_generation())
            && req.base_revision == song.revision && req.base_hash == format::project_revision(&song.project)?,
            "song changed. Copy a fresh cue");
        if matches!(reply.kind.as_str(), "answer" | "clarify" | "decline") && reply.parts.is_empty() {
            return Ok(reply.text);
        }
        anyhow::ensure!(reply.kind == "proposal" && reply.parts.len() == 1
            && req.scope == daw_core::session::CueScope::ThisOccurrence, "expected one part for this occurrence");
        let part = reply.parts.into_iter().next().unwrap();
        anyhow::ensure!(part.track_id == req.track_id && part.track_id.chars().count() <= 128
            && (1..=512).contains(&part.notes.len()), "wrong player or note count");
        let length = req.end_bar.checked_sub(req.start_bar)
            .and_then(|bars| bars.checked_mul(song.project.ticks_per_bar())).unwrap_or(0);
        let mut notes = Vec::with_capacity(part.notes.len());
        let mut seen = std::collections::HashSet::new();
        for n in part.notes {
            anyhow::ensure!(n.pitch <= 127 && (1..=127).contains(&n.vel)
                && n.duration > 0 && n.tick.checked_add(n.duration).is_some_and(|end| end <= length)
                && seen.insert((n.tick, n.pitch)), "duplicate or out-of-range note");
            notes.push(daw_core::project::Note { pitch: n.pitch, tick: n.tick, duration: n.duration, vel: n.vel });
        }
        use daw_core::project::phrase::{isolate_and_transform_phrase, PhraseTransform};
        let draft_project = isolate_and_transform_phrase(&song.project, &req.track_id, req.start_bar, req.end_bar,
            &req.protected_track_ids, true, &PhraseTransform::ReplaceNotes { notes })?.project;
        let draft = CueDraftReply {
            cue_id: req.id.clone(), reply_id: operation_id(), client_id: "manual".into(), actor: "clipboard".into(),
            label: "Take B".into(), base_revision: req.base_revision, base_hash: req.base_hash.clone(),
            document_generation: req.document_generation, edits: vec![],
            draft_hash: format::project_revision(&draft_project)?, draft_project,
            diff_summary: vec![reply.text.clone()], compared_render_id: None, compared_base_render_id: None,
            status: CueStatus::DraftReady, kept_revision: None,
        };
        let mut q = self.service.cue_queue.lock().unwrap();
        q.enqueue(req, now_epoch_ms())?;
        let entry = q.entries.back_mut().unwrap();
        entry.status = CueStatus::DraftReady;
        entry.drafts.push(draft);
        Ok(reply.text)
    }

    pub fn enqueue_cue(&self, req: CueRequest) -> Result<CueEntry> {
        let mut q = self
            .service
            .cue_queue
            .lock()
            .map_err(|_| anyhow::anyhow!("cue queue lock poisoned"))?;
        q.enqueue(req, now_epoch_ms())
    }

    /// SR7 / SR10 · Enqueue and immediately stage a locally-computed draft (e.g.
    /// Producer Rest or local Follow Me accompaniment) into the shared A/B cue
    /// overlay without falsely marking an external AI client as verified.
    pub fn enqueue_local_cue_draft(
        &self,
        req: CueRequest,
        reply_id: String,
        actor: String,
        label: String,
        edits: Vec<Edit>,
        diff_summary: Vec<String>,
    ) -> Result<CueDraftReply> {
        let now = now_epoch_ms();
        let cue_id = req.id.clone();
        let base_rev = req.base_revision;
        let base_hash = req.base_hash.clone();
        let current_gen = self.document_generation();
        let session = self
            .service
            .session
            .lock()
            .map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
        let current_rev = session.revision;
        let current_hash = format::project_revision(&session.project)?;
        let mut q = self
            .service
            .cue_queue
            .lock()
            .map_err(|_| anyhow::anyhow!("cue queue lock poisoned"))?;
        let prev_verified = q.verified_clients.clone();
        q.enqueue(req, now)?;
        let _ = q.claim("local-room", Some(&cue_id), current_gen, now)?;
        let res = q.return_draft(
            &session.project,
            current_rev,
            &current_hash,
            current_gen,
            reply_id,
            cue_id,
            "local-room".into(),
            actor,
            label,
            base_rev,
            base_hash,
            edits,
            diff_summary,
            None,
            None,
            now,
        );
        // Never treat a local Room action as external AI client verification!
        q.verified_clients = prev_verified;
        res
    }

    pub fn cancel_cue(&self, cue_id: &str) -> Result<CueEntry> {
        let _song = self.service.session.lock().unwrap();
        let mut q = self
            .service
            .cue_queue
            .lock()
            .map_err(|_| anyhow::anyhow!("cue queue lock poisoned"))?;
        q.cancel(cue_id)
    }

    pub fn list_cues(&self) -> Vec<CueEntry> {
        let applied = self.service.ack.load(Ordering::Acquire);
        if let Ok(mut q) = self.service.cue_queue.lock() {
            q.expire_timed_out(now_epoch_ms());
            q.poll_acks(applied);
            q.entries.iter().cloned().collect()
        } else {
            Vec::new()
        }
    }

    pub fn cue_rows(&self) -> Vec<CueRow> {
        let mut q = self.service.cue_queue.lock().unwrap();
        q.expire_timed_out(now_epoch_ms());
        q.poll_acks(self.service.ack.load(Ordering::Acquire));
        q.entries.iter().filter(|e| !matches!(e.status, CueStatus::Cancelled | CueStatus::Rejected))
            .map(|e| CueRow {
                id: e.request.id.clone(), name: e.request.track_name.clone(),
                bars: [e.request.start_bar, e.request.end_bar], status: e.status,
                error: e.error.clone(),
                drafts: e.drafts.iter().filter(|d| !matches!(d.status, CueStatus::Cancelled | CueStatus::Rejected))
                    .map(|d| DraftRow {
                        reply_id: d.reply_id.clone(), label: d.label.clone(), status: d.status,
                        compared: d.compared_render_id.as_ref() == Some(&d.draft_hash)
                            && d.compared_base_render_id.as_ref() == Some(&d.base_hash),
                    }).collect(),
            }).collect()
    }

    pub fn active_cue_playback(&self) -> Option<(String, String, Option<u32>)> {
        let q = self.service.cue_queue.lock().unwrap();
        let (cue, reply, playback) = q.preview.as_ref()?;
        if playback.cancelled.load(Ordering::Acquire) { return None; }
        let tick = playback.entered.load(Ordering::Acquire).checked_sub(1).map(|n| n as u32);
        Some((cue.clone(), reply.clone(), tick))
    }

    pub fn has_verified_client(&self) -> bool {
        self.service
            .cue_queue
            .lock()
            .map(|q| q.has_verified_client(now_epoch_ms()))
            .unwrap_or(false)
    }

    pub fn shared_history(&self) -> Vec<SharedHistoryEntry> {
        self.service
            .shared_history
            .lock()
            .map(|h| h.clone())
            .unwrap_or_default()
    }

    pub fn poll_cue_acks(&self) {
        let applied = self.service.ack.load(Ordering::Acquire);
        if let Ok(mut q) = self.service.cue_queue.lock() {
            q.poll_acks(applied);
        }
    }

    /// SR4 · Reject/discard a returned draft. Never writes to the song, undo
    /// stack, or shared history.
    pub fn reject_cue_draft(&self, cue_id: &str, reply_id: &str) -> Result<()> {
        let _song = self.service.session.lock().unwrap();
        let mut q = self
            .service
            .cue_queue
            .lock()
            .map_err(|_| anyhow::anyhow!("cue queue lock poisoned"))?;
        let entry = q
            .entries
            .iter_mut()
            .find(|e| e.request.id == cue_id)
            .ok_or_else(|| anyhow::anyhow!("unknown cue '{cue_id}'"))?;
        let draft = entry
            .drafts
            .iter_mut()
            .find(|d| d.reply_id == reply_id)
            .ok_or_else(|| anyhow::anyhow!("unknown draft '{reply_id}' on cue '{cue_id}'"))?;
        anyhow::ensure!(matches!(draft.status, CueStatus::DraftReady | CueStatus::Auditioning), "draft already resolved");
        draft.status = CueStatus::Rejected;
        if entry
            .drafts
            .iter()
            .all(|d| matches!(d.status, CueStatus::Rejected | CueStatus::Cancelled))
        {
            entry.status = CueStatus::Rejected;
        }
        if q.preview.as_ref().is_some_and(|(c,r,_)| c == cue_id && r == reply_id) {
            q.stop_preview();
        }
        Ok(())
    }

    pub fn hold_cue_playback(&self, hold: bool) {
        self.service.cue_queue.lock().unwrap().held.store(hold, Ordering::Release);
    }

    pub fn original_take(&self, by_bar: bool) {
        let q = self.service.cue_queue.lock().unwrap();
        if let Some((_, _, playback)) = &q.preview {
            playback.return_to_original.store(if by_bar { 2 } else { 1 }, Ordering::Release);
        }
    }

    pub fn preview_cue(&self, cue_id: &str, reply_id: &str, by_bar: bool) -> Result<()> {
        let song = self.service.session.lock().unwrap();
        anyhow::ensure!(self.playing(), "Start playback to compare takes");
        anyhow::ensure!(self.service.ack.load(Ordering::Acquire) == song.revision,
            "Wait for the current revision to reach the engine");
        let mut q = self.service.cue_queue.lock().unwrap();
        let entry = q.entries.iter().find(|e| e.request.id == cue_id)
            .ok_or_else(|| anyhow::anyhow!("unknown cue"))?;
        let draft = entry.drafts.iter().find(|d| d.reply_id == reply_id)
            .ok_or_else(|| anyhow::anyhow!("unknown draft"))?;
        anyhow::ensure!(matches!(draft.status, CueStatus::DraftReady | CueStatus::Auditioning)
            && draft.document_generation == Some(self.document_generation())
            && draft.base_revision == song.revision && draft.base_hash == format::project_revision(&song.project)?,
            "Song changed or take expired. Request a fresh comparison");
        let playback = CuePlayback { held: q.held.clone(), ..Default::default() };
        let preview = CuePreview::prepare(&draft.draft_project, &entry.request, by_bar, playback.clone())?;
        self.service.tx.try_send(SequencerCommand::PreviewCue(preview))
            .map_err(|_| anyhow::anyhow!("sequencer unavailable"))?;
        q.stop_preview();
        q.preview = Some((cue_id.to_owned(), reply_id.to_owned(), playback));
        Ok(())
    }

    /// Commit exactly the verified project. The cue may have required a
    /// host-generated clip split which replaying the raw edits would omit.
    pub fn keep_cue_draft(&self, cue_id: &str, reply_id: &str) -> Result<Response> {
        let mut song = self.service.session.lock().unwrap();
        let (cue_req, draft) = {
            let q = self
                .service
                .cue_queue
                .lock()
                .map_err(|_| anyhow::anyhow!("cue queue lock poisoned"))?;
            let entry = q
                .entries
                .iter()
                .find(|e| e.request.id == cue_id)
                .ok_or_else(|| anyhow::anyhow!("unknown cue '{cue_id}'"))?;
            let draft = entry
                .drafts
                .iter()
                .find(|d| d.reply_id == reply_id)
                .ok_or_else(|| anyhow::anyhow!("unknown draft '{reply_id}'"))?
                .clone();
            (entry.request.clone(), draft)
        };
        if draft.kept_revision == Some(song.revision) && matches!(draft.status, CueStatus::Kept | CueStatus::Applied) {
            let mut response = song.snapshot("keep-receipt");
            self.service.populate_host_fields(&mut response, &Command::ListCues, self.document_generation());
            return Ok(response);
        }
        anyhow::ensure!(matches!(draft.status, CueStatus::DraftReady | CueStatus::Auditioning),
            "draft already resolved");
        let cur = song.snapshot("keep");
        let doc_gen = self.document_generation();
        if draft.document_generation.is_some_and(|g| g != doc_gen)
            || cur.revision != draft.base_revision
            || cur.project_hash != draft.base_hash
        {
            // Clear comparison IDs on stale draft so a fresh comparison is required after rebase!
            if let Ok(mut q) = self.service.cue_queue.lock() {
                if let Some(entry) = q.entries.iter_mut().find(|e| e.request.id == cue_id) {
                    if let Some(d) = entry.drafts.iter_mut().find(|d| d.reply_id == reply_id) {
                        d.compared_render_id = None;
                        d.compared_base_render_id = None;
                    }
                    entry.error = Some(
                        "song changed while take was pending; rebuild and compare again before keeping"
                            .into(),
                    );
                }
            }
            anyhow::bail!(
                "stale_base: song moved to revision {} while take was pinned to revision {}; rebuild and re-compare before keeping",
                cur.revision,
                draft.base_revision
            );
        }

        anyhow::ensure!(draft.compared_render_id.as_ref() == Some(&draft.draft_hash)
            && draft.compared_base_render_id.as_ref() == Some(&draft.base_hash)
            && format::project_revision(&draft.draft_project)? == draft.draft_hash,
            "comparison_required: audition the current draft before keeping it");
        let (resp, _) = self.service.execute_locked(&mut song, &Request {
            version: 1,
            operation_id: operation_id(),
            expected_revision: Some(draft.base_revision),
            expected_document_generation: draft.document_generation,
            command: Command::Batch {
                label: format!("Keep {}: {}", cue_req.track_name, draft.label),
                edits: vec![Edit::Replace { project: draft.draft_project }],
            },
        }, None, false, false, Some((cue_id, reply_id)))?;
        if let Some(err) = &resp.error {
            anyhow::bail!("{}: {}", err.code, err.message);
        }
        let applied_now = resp.applied_revision == resp.revision;
        let next_status = if applied_now {
            CueStatus::Applied
        } else {
            CueStatus::Kept
        };
        if let Ok(mut q) = self.service.cue_queue.lock() {
            if let Some(entry) = q.entries.iter_mut().find(|e| e.request.id == cue_id) {
                entry.status = next_status;
                entry.error = None;
                for d in &mut entry.drafts {
                    if d.reply_id == reply_id {
                        d.status = next_status;
                        d.kept_revision = Some(resp.revision);
                    } else if !matches!(d.status, CueStatus::Applied) {
                        d.status = CueStatus::Rejected;
                    }
                }
            }
        }
        if let Ok(mut hist) = self.service.shared_history.lock() {
            hist.push(SharedHistoryEntry {
                revision: resp.revision,
                actor: draft.actor,
                label: draft.label,
                affected_bars: Some([cue_req.start_bar, cue_req.end_bar]),
                diff_summary: draft.diff_summary,
                cue_id: Some(cue_id.to_string()),
            });
            if hist.len() > MAX_SHARED_HISTORY {
                let excess = hist.len() - MAX_SHARED_HISTORY;
                hist.drain(0..excess);
            }
        }
        drop(song);
        *self.seen.lock().unwrap() = Seen::new(&resp);
        Ok(resp)
    }

    /// SR5 · Rebase a stale cue draft onto the current open song, re-validating
    /// its typed edits against the new base and clearing its comparison IDs so a
    /// fresh comparison is required before keeping.
    pub fn rebuild_cue_draft(&self, cue_id: &str, reply_id: &str) -> Result<CueDraftReply> {
        let cur = self.inspect()?;
        let doc_gen = self.document_generation();
        let mut q = self
            .service
            .cue_queue
            .lock()
            .map_err(|_| anyhow::anyhow!("cue queue lock poisoned"))?;
        let entry = q
            .entries
            .iter_mut()
            .find(|e| e.request.id == cue_id)
            .ok_or_else(|| anyhow::anyhow!("unknown cue '{cue_id}'"))?;
        let draft_idx = entry
            .drafts
            .iter()
            .position(|d| d.reply_id == reply_id)
            .ok_or_else(|| anyhow::anyhow!("unknown draft '{reply_id}'"))?;
        anyhow::ensure!(matches!(entry.drafts[draft_idx].status, CueStatus::DraftReady | CueStatus::Auditioning),
            "draft already resolved");
        let mut req_rebased = entry.request.clone();
        req_rebased.base_revision = cur.revision;
        req_rebased.base_hash = cur.project_hash.clone();
        req_rebased.document_generation = Some(doc_gen);

        let rebuilt_project =
            validate_cue_draft_edits(&cur.project, &req_rebased, &entry.drafts[draft_idx].edits)?;
        let rebuilt_hash = format::project_revision(&rebuilt_project)?;
        entry.request = req_rebased;
        entry.error = None;
        entry.status = CueStatus::DraftReady;
        let d = &mut entry.drafts[draft_idx];
        d.base_revision = cur.revision;
        d.base_hash = cur.project_hash;
        d.document_generation = Some(doc_gen);
        d.draft_project = rebuilt_project;
        d.draft_hash = rebuilt_hash;
        d.compared_render_id = None;
        d.compared_base_render_id = None;
        d.status = CueStatus::DraftReady;
        Ok(d.clone())
    }
    pub fn import(&self, project: &Project, path: &Path) -> Result<()> {
        self.replace_document(project, Some(path))
    }
    fn submit_at(
        &self,
        project: &Project,
        path: Option<&Path>,
        replace_document: bool,
    ) -> Result<()> {
        self.service.hash_count.fetch_add(1, Ordering::Relaxed);
        let hash = format::project_revision(project)?;
        let mut seen = self.seen.lock().unwrap();
        if hash == seen.hash && path.is_none() && !replace_document {
            return Ok(());
        }
        // The file name says which saved versions belong to the song, so it changes
        // under the same lock as the song itself.
        let mut session = self
            .service
            .session
            .lock()
            .map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
        let (r, _) = self.service.execute_locked(
            &mut session,
            &Request {
                version: 1,
                operation_id: operation_id(),
                expected_revision: Some(seen.revision),
                expected_document_generation: None,
                command: Command::Batch {
                    label: if replace_document {
                        "open document".into()
                    } else {
                        "local edit".into()
                    },
                    edits: vec![Edit::Replace {
                        project: project.clone(),
                    }],
                },
            },
            path.and_then(Path::parent),
            false,
            replace_document,
            None,
        )?;
        if let Some(e) = r.error {
            anyhow::bail!("{}: {}", e.code, e.message);
        }
        if replace_document {
            *self.service.project_file.lock().unwrap() = path
                .and_then(Path::file_name)
                .map(|n| n.to_string_lossy().into_owned());
        }
        drop(session);
        *seen = Seen::new(&r);
        *self.synced_generation.lock().unwrap() = None;
        Ok(())
    }
    /// Share local edits and take in everyone else's. Edits made at the same time
    /// to different things are combined; returns whether `project` changed. When
    /// both sides changed the same thing nothing is lost: `project` keeps the local
    /// edit and the error says what clashed, until `reconcile` settles it.
    pub fn sync(&self, project: &mut Project) -> Result<bool> {
        self.sync_inner(project, None)
    }
    /// Generation-aware sync for frontends that track every local mutation:
    /// skips hashing `project` while `local_generation` matches the last
    /// synchronized generation, while still pulling remote edits immediately.
    pub fn sync_with_generation(
        &self,
        project: &mut Project,
        local_generation: u64,
    ) -> Result<bool> {
        self.sync_inner(project, Some(local_generation))
    }
    fn sync_inner(&self, project: &mut Project, local_generation: Option<u64>) -> Result<bool> {
        let mut seen = self.seen.lock().unwrap();
        let mut synced_gen = self.synced_generation.lock().unwrap();
        let skip_local_hash =
            local_generation.is_some() && *synced_gen == local_generation;
        if !skip_local_hash {
            self.service.hash_count.fetch_add(1, Ordering::Relaxed);
            let hash = format::project_revision(project)?;
            if hash != seen.hash {
                let mut base = seen.clone();
                let mut next = project.clone();
                let mut combined = false;
                // Someone else's edit can arrive again before ours is shared.
                for _ in 0..4 {
                    if format::project_revision(&next)? != base.hash {
                        let r = self.service.execute(&Request {
                            version: 1,
                            operation_id: operation_id(),
                            expected_revision: Some(base.revision),
                            expected_document_generation: None,
                            command: Command::Batch {
                                label: "local edit".into(),
                                edits: vec![Edit::Replace { project: next.clone() }],
                            },
                        })?;
                        match &r.error {
                            None => base = Seen::new(&r),
                            Some(e) if e.code == "revision_conflict" => {
                                next = daw_core::project::merge::merge(&base.project, &next, &r.project).map_err(|what| {
                                    anyhow::anyhow!("You and an agent both changed {what}. Your version is kept here")
                                })?;
                                base = Seen::new(&r);
                                combined = true;
                                continue;
                            }
                            Some(e) => anyhow::bail!("{}: {} (local changes retained)", e.code, e.message),
                        }
                    }
                    *project = next;
                    *seen = base;
                    *synced_gen = local_generation;
                    return Ok(combined);
                }
                anyhow::bail!("The song keeps changing. Your version is kept here");
            }
            *synced_gen = local_generation;
        }
        if self.service.session.lock().unwrap().revision == seen.revision {
            return Ok(false);
        }
        let r = self.inspect()?;
        let changed = r.revision != seen.revision;
        *seen = Seen::new(&r);
        *project = r.project;
        *synced_gen = local_generation;
        Ok(changed)
    }
    /// Explicit reconciliation: preserve a conflicting local version before
    /// accepting the authoritative session. Never overwrite a recovery file.
    pub fn reconcile(&self, project: &mut Project) -> Result<Option<PathBuf>> {
        let mut seen = self.seen.lock().unwrap();
        let state = self.inspect()?;
        let mut backup = None;
        if format::project_revision(project)? != state.project_hash {
            let path = self
                .project_directory()
                .join(format!("local-recovery-{}.daw.json", operation_id()));
            format::save_if_unchanged(&self.runtime_project(project), &path, None)?;
            backup = Some(path);
        }
        *seen = Seen::new(&state);
        *project = state.project;
        *self.synced_generation.lock().unwrap() = None;
        Ok(backup)
    }
    pub fn history(&self, redo: bool, project: &mut Project) -> Result<()> {
        self.sync(project)?;
        let mut seen = self.seen.lock().unwrap();
        let r = self.service.execute(&Request {
            version: 1,
            operation_id: operation_id(),
            expected_revision: Some(seen.revision),
            expected_document_generation: None,
            command: if redo { Command::Redo } else { Command::Undo },
        })?;
        if let Some(e) = r.error {
            anyhow::bail!("{}", e.message);
        }
        *seen = Seen::new(&r);
        *project = r.project;
        *self.synced_generation.lock().unwrap() = None;
        Ok(())
    }

    /// Send a smoothed, nonpersistent mix preview directly to the sequencer/audio
    /// path keyed by `(document_generation, track_id, param, gesture_generation)`.
    /// Coalesces intermediate values without mutating session history or advancing `ack`.
    pub fn preview_track_mix(
        &self,
        document_generation: u64,
        track_id: &str,
        param: MixPreviewParam,
        value: f32,
        gesture_generation: u64,
    ) -> Result<bool> {
        anyhow::ensure!(value.is_finite(), "mix preview value must be finite");
        let clamped = match param {
            MixPreviewParam::Volume => value.clamp(0.0, 2.0),
            MixPreviewParam::Pan => value.clamp(-1.0, 1.0),
        };
        let session = self
            .service
            .session
            .lock()
            .map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
        let current_gen = self.service.document_generation.load(Ordering::Acquire);
        if document_generation != current_gen {
            return Ok(false);
        }
        if !session.project.tracks.iter().any(|t| t.id == track_id) {
            self.service.prune_stale_previews_locked(&session, current_gen);
            return Ok(false);
        }
        {
            let mut previews = self.service.active_previews.lock().unwrap();
            let key = (track_id.to_string(), param);
            if let Some(existing) = previews.get(&key) {
                if existing.document_generation == current_gen
                    && gesture_generation < existing.gesture_generation
                {
                    return Ok(false);
                }
            }
            previews.insert(
                key,
                ActiveMixPreview {
                    document_generation,
                    gesture_generation,
                    value: clamped,
                },
            );
        }
        self.service.emit_mix_param(track_id, param, clamped);
        Ok(true)
    }

    /// Commit the final value of a fader/pan gesture as a single checked `Edit::Track`
    /// batch (one shared undo step). On conflict, deletion, or document change,
    /// reconciles the preview back to the authoritative mix.
    pub fn commit_track_mix(
        &self,
        document_generation: u64,
        track_id: &str,
        param: MixPreviewParam,
        value: f32,
        gesture_generation: u64,
        local_project: &mut Project,
    ) -> Result<()> {
        anyhow::ensure!(value.is_finite(), "mix commit value must be finite");
        let clamped = match param {
            MixPreviewParam::Volume => value.clamp(0.0, 2.0),
            MixPreviewParam::Pan => value.clamp(-1.0, 1.0),
        };
        let mut seen = self.seen.lock().unwrap();
        let (volume, pan, label) = match param {
            MixPreviewParam::Volume => (Some(clamped), None, format!("volume {track_id}")),
            MixPreviewParam::Pan => (None, Some(clamped), format!("pan {track_id}")),
        };
        let r = self.service.execute(&Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: operation_id(),
            expected_revision: Some(seen.revision),
            expected_document_generation: Some(document_generation),
            command: Command::Batch {
                label,
                edits: vec![Edit::Track {
                    id: track_id.to_string(),
                    volume,
                    pan,
                    muted: None,
                }],
            },
        })?;
        {
            let mut previews = self.service.active_previews.lock().unwrap();
            let key = (track_id.to_string(), param);
            if previews
                .get(&key)
                .is_some_and(|p| p.gesture_generation <= gesture_generation)
            {
                previews.remove(&key);
            }
        }
        if let Some(e) = r.error {
            let session = self.service.session.lock().unwrap();
            self.service.reconcile_previews_locked(&session);
            // Reconcile local track mix to authoritative session state on conflict/error.
            if let Some(auth) = session.project.tracks.iter().find(|t| t.id == track_id) {
                match param {
                    MixPreviewParam::Volume => {
                        local_project.set_track_volume(track_id, auth.volume);
                    }
                    MixPreviewParam::Pan => {
                        local_project.set_track_pan(track_id, auth.pan);
                    }
                }
            }
            anyhow::bail!("{}: {}", e.code, e.message);
        }
        // Keep the live audio strip smoothly on the committed value immediately
        // without waiting for a bar-boundary UpdateRevision swap.
        self.service.emit_mix_param(track_id, param, clamped);
        *seen = Seen::new(&r);
        *local_project = r.project;
        *self.synced_generation.lock().unwrap() = None;
        Ok(())
    }

    /// Cancel any active mix previews (e.g., Escape, focus loss, cancel) and
    /// reconcile both the audio engine and local project back to authoritative mix.
    pub fn cancel_mix_previews(&self, local_project: &mut Project) -> Result<()> {
        let session = self
            .service
            .session
            .lock()
            .map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
        self.service.reconcile_previews_locked(&session);
        for auth in &session.project.tracks {
            if local_project.tracks.iter().any(|t| t.id == auth.id) {
                local_project.set_track_volume(&auth.id, auth.volume);
                local_project.set_track_pan(&auth.id, auth.pan);
            }
        }
        Ok(())
    }

    pub fn active_preview_value(&self, track_id: &str, param: MixPreviewParam) -> Option<f32> {
        self.service
            .active_previews
            .lock()
            .unwrap()
            .get(&(track_id.to_string(), param))
            .map(|p| p.value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[cfg(unix)]
    fn memory_session(base: Project, path: &Path) -> (LiveSession, crossbeam_channel::Receiver<SequencerCommand>) {
        let (service, hash, rx) = LiveSession::headless_service(base, Some(path)).unwrap();
        (LiveSession { seen: Seen::first(&service, hash), service,
            synced_generation: Arc::new(Mutex::new(None)), socket: PathBuf::new() }, rx)
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[test]
    fn an_edit_made_during_an_agents_edit_is_combined_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut song = Project::default_project();
        let (live, _rx) = LiveSession::start_headless(song.clone(), Some(&dir.path().join("s.daw.json")), dir.path().join("s.sock")).unwrap();
        let agent = |id: &str, edit: Edit| {
            let revision = live.inspect().unwrap().revision;
            let r = live.service.execute(&Request {
                version: 1, operation_id: id.into(), expected_revision: Some(revision), expected_document_generation: None,
                command: Command::Batch { label: "agent".into(), edits: vec![edit] },
            }).unwrap();
            assert!(r.error.is_none());
        };
        let shared = || live.inspect().unwrap().project;

        // The window has an edit it has not shared yet when the agent's arrives.
        song.tracks[0].volume = 0.33;
        agent("a1", Edit::Tempo { bpm: 141.0 });
        assert!(live.sync(&mut song).unwrap(), "the window redraws");
        assert_eq!((song.project.bpm, song.tracks[0].volume), (141.0, 0.33));
        assert_eq!(format::project_revision(&song).unwrap(), format::project_revision(&shared()).unwrap());
        assert!(!live.sync(&mut song).unwrap(), "and is level with the session again");
        // Undo takes back the user's own edit first.
        live.history(false, &mut song).unwrap();
        assert_eq!((song.project.bpm, song.tracks[0].volume), (141.0, 0.8));

        // Both changed the tempo: nothing is lost, and Sync settles it.
        song.project.bpm = 90.0;
        agent("a2", Edit::Tempo { bpm: 150.0 });
        let error = live.sync(&mut song).unwrap_err().to_string();
        assert!(error.contains("the song's bpm"), "{error}");
        assert_eq!((song.project.bpm, shared().project.bpm), (90.0, 150.0));
        assert!(live.reconcile(&mut song).unwrap().is_some());
        assert_eq!(song.project.bpm, 150.0);
        assert!(!live.sync(&mut song).unwrap());

        // A fader move the agent overtook gives way without leaving the window behind.
        agent("a3", Edit::Track { id: "t2".into(), volume: Some(0.5), pan: None, muted: None });
        let generation = live.document_generation();
        assert!(live.commit_track_mix(generation, "t2", MixPreviewParam::Volume, 0.9, 1, &mut song).is_err());
        live.sync(&mut song).unwrap();
        assert_eq!(song.tracks[1].volume, 0.5);
        agent("a4", Edit::Tempo { bpm: 101.0 });
        assert!(live.sync(&mut song).unwrap());
        assert_eq!(song.project.bpm, 101.0);
    }

    #[test]
    fn an_unsaved_song_records_where_it_can_write() {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("Music");
        let system = dir.path().join("not-writable");
        let folder = unsaved_song_folder(&system, Some(music.clone()));
        assert_eq!(folder, music.join("daw-ai"));
        std::fs::write(folder.join("take.wav"), b"").unwrap();
        // Run from the source tree, a song keeps using that folder.
        assert_eq!(unsaved_song_folder(dir.path(), Some(music.clone())), dir.path());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "checking leaves nothing behind");
        // Nowhere to go: keep the folder, so the failure names it.
        assert_eq!(unsaved_song_folder(&system, None), system);
    }

    #[test]
    fn opening_another_song_never_imports_previous_versions() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("first");
        let other = dir.path().join("other");
        let copy = dir.path().join("copy");
        for base in [&from, &other, &copy] { std::fs::create_dir_all(base).unwrap(); }
        let song = Project::default_project();
        let (live, _rx) = memory_session(song.clone(), &from.join("a.json"));
        live.save_named_version("hello","v1","notes",None,None).unwrap();
        live.import(&song, &other.join("b.json")).unwrap();
        assert!(!other.join("versions").exists());
        live.import(&song, &from.join("a.json")).unwrap();
        live.adopt_saved_copy(&song, &copy.join("a.json")).unwrap();
        assert_eq!(live.list_named_versions().unwrap().0.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn compact_cue_uses_claimed_player_range_and_guide_without_committing() {
        use daw_core::project::phrase::capture_track_scheduled_events;
        let song: Project = serde_json::from_str(include_str!("../../../examples/quickstart.daw.json")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (live, _rx) = memory_session(song.clone(), &dir.path().join("test.daw.json"));
        let snap = live.inspect().unwrap();
        let req = CueRequest {
            id: "bass".into(), document_generation: snap.document_generation,
            base_revision: snap.revision, base_hash: snap.project_hash.clone(),
            track_id: "bass".into(), track_name: "Bass".into(), start_bar: 4, end_bar: 8,
            scope: daw_core::session::CueScope::ThisOccurrence, repeat_count: 2,
            guide_track_ids: vec!["drums".into()], protected_track_ids: vec!["keys".into(), "drums".into()],
            comments_context: vec![], prompt: "Follow kick".into(),
            created_epoch_ms: now_epoch_ms(), timeout_ms: 60_000,
        };
        live.enqueue_cue(req).unwrap();
        let call = |command| live.service.execute(&Request {
            version: 1, operation_id: operation_id(), expected_revision: Some(snap.revision),
            expected_document_generation: snap.document_generation, command,
        }).unwrap();
        assert!(call(Command::ClaimCue { client_id: "player".into(), cue_id: None }).claimed_cue.is_some());
        let part = |id: &str, guide: &str| Edit::CuePart {
            part: serde_json::from_value(serde_json::json!({"track":id, "follow":guide})).unwrap(),
        };
        let reply = |edit| call(Command::ReturnCueDraft {
            reply_id: "b".into(), cue_id: "bass".into(), client_id: "player".into(),
            actor: "bass".into(), label: "Pulse".into(), base_revision: snap.revision,
            base_hash: snap.project_hash.clone(), edits: vec![edit], diff_summary: vec![],
            compared_render_id: None, compared_base_render_id: None,
        });
        assert!(call(Command::Batch { label: "direct".into(), edits: vec![part("bass","kick")] }).error.is_some());
        assert!(reply(part("keys", "kick")).error.is_some());
        assert!(reply(part("bass", "keys")).error.is_some());
        assert!(reply(part("bass", "kick")).error.is_none());
        assert!(reply(part("bass", "kick")).error.is_none());
        let cues = live.list_cues();
        assert_eq!(cues[0].drafts.len(), 1);
        let draft = &cues[0].drafts[0];
        assert_ne!(draft.draft_hash, snap.project_hash);
        for (id, end) in [("drums", 3840), ("keys", 3840), ("bass", 1920)] {
            assert_eq!(capture_track_scheduled_events(&song, id, end),
                       capture_track_scheduled_events(&draft.draft_project, id, end));
        }
        assert!(live.keep_cue_draft("bass", "b").is_err());
        assert_eq!(live.inspect().unwrap().project_hash, snap.project_hash);
    }

    #[cfg(unix)]
    #[test]
    fn studio_rehearsal_requires_owner_and_matching_playback_before_keep() {
        use daw_core::project::phrase::{capture_track_scheduled_events, ScheduledEventTuple};
        let base: Project = serde_json::from_str(include_str!("../../../examples/quickstart.daw.json")).unwrap();
        let fixture: serde_json::Value = serde_json::from_str(include_str!("../../daw-core/tests/fixtures/rehearsal.json")).unwrap();
        let notes = serde_json::from_value(fixture["return"]["body"]["parts"][0]["notes"].clone()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("demo.json");
        let (live, _rx) = memory_session(base.clone(), &file);
        let snap = live.inspect().unwrap();
        let req = CueRequest {
            id: "bass".into(), document_generation: snap.document_generation,
            base_revision: snap.revision, base_hash: snap.project_hash.clone(),
            track_id: "bass".into(), track_name: "Bass".into(), start_bar: 4, end_bar: 8,
            scope: daw_core::session::CueScope::ThisOccurrence, repeat_count: 2, guide_track_ids: vec!["drums".into()],
            protected_track_ids: vec!["drums".into(), "keys".into()], comments_context: vec![],
            prompt: "Remove pickup".into(), created_epoch_ms: now_epoch_ms(), timeout_ms: 60000,
        };
        let mut paste = req.clone();
        paste.id = "paste".into();
        let mut body = fixture["return"]["body"].clone();
        body["parts"][0]["track_id"] = "drums".into();
        assert!(live.import_player_reply(paste.clone(), &body.to_string()).is_err());
        let raw = fixture["return"]["body"].to_string();
        live.import_player_reply(paste.clone(), &raw).unwrap();
        assert!(live.import_player_reply(paste, &raw).is_err());
        assert!(!live.cue_rows()[0].drafts[0].compared);
        assert_eq!(live.inspect().unwrap().revision, snap.revision);
        live.cancel_cue("paste").unwrap();
        let edits = vec![Edit::SetNotes { pattern_id: "bass_phrase".into(), notes }];
        let call = |command| live.service.execute(&Request { version: 1, operation_id: operation_id(),
            expected_revision: None, expected_document_generation: snap.document_generation, command }).unwrap();
        let claim = || call(Command::ClaimCue { client_id: "first".into(), cue_id: None });
        assert!(claim().claimed_cue.is_none());
        assert!(!live.has_verified_client());
        live.enqueue_cue(req).unwrap();
        assert!(claim().claimed_cue.is_some());
        let reply = |client: &str| call(Command::ReturnCueDraft {
            reply_id: "b".into(), cue_id: "bass".into(), client_id: client.into(),
            actor: "player".into(), label: "Shorter".into(), base_revision: snap.revision,
            base_hash: snap.project_hash.clone(), edits: edits.clone(), diff_summary: vec![],
            compared_render_id: Some("fake".into()), compared_base_render_id: Some("fiction".into()),
        });
        assert!(reply("other").error.is_some());
        assert!(reply("first").error.is_none());
        assert!(reply("first").error.is_none());
        assert!(!live.cue_rows()[0].drafts[0].compared);
        assert!(live.keep_cue_draft("bass","b").is_err());
        live.service.transport.store(daw_core::audio::input::TRANSPORT_ROLLING, Ordering::Release);
        live.preview_cue("bass","b", true).unwrap();
        assert!(live.keep_cue_draft("bass","b").is_err());
        let playback = live.service.cue_queue.lock().unwrap().preview.as_ref().unwrap().2.clone();
        playback.entered.store(1921, Ordering::Release);
        assert!(live.cue_rows()[0].drafts[0].compared);
        let kept = live.keep_cue_draft("bass","b").unwrap();
        assert_eq!(kept.revision, snap.revision + 1);
        assert!(!playback.cancelled.load(Ordering::Acquire));
        assert!(live.active_cue_playback().is_none());
        assert_eq!(live.keep_cue_draft("bass","b").unwrap().revision, kept.revision);
        assert!(live.cancel_cue("bass").is_err());
        assert!(live.reject_cue_draft("bass","b").is_err());
        assert_eq!(live.shared_history().len(), 1);
        format::save(&kept.project, &file).unwrap();
        let reopened = format::load(&file).unwrap();
        let mut expected = capture_track_scheduled_events(&base,"bass",3840);
        expected.retain(|e| !matches!(e, ScheduledEventTuple::NoteOn { tick: 3730, .. }));
        assert_eq!(capture_track_scheduled_events(&reopened,"bass",3840), expected);
        let undo = live.service.execute(&Request { version: 1, operation_id: operation_id(),
            expected_revision: Some(kept.revision), expected_document_generation: snap.document_generation,
            command: Command::Undo }).unwrap();
        assert!(undo.error.is_none(), "{:?}", undo.error);
        assert_eq!(undo.project_hash, snap.project_hash);
        live.service.ack.store(undo.revision,Ordering::Release);
        assert_ne!(live.cue_rows()[0].status, CueStatus::Applied);
    }

    #[test]
    fn remote_instrument_load_waits_for_pause_while_drum_loop_keeps_scheduling() {
        use daw_core::audio::AudioEvent;

        let mut project = Project::default_project();
        project.project.bpm = 300.;
        project.loop_region.enabled = true;
        project.loop_region.end_bar = 1;
        let mut changed = project.clone();
        changed.tracks[1].instrument = Instrument::Soundfont {
            preset: 32,
            bank: 0,
            soundfont: Some("/slow-to-load.sf2".into()),
        };
        let (tx, commands) = crossbeam_channel::unbounded();
        let (audio_tx, audio) = crossbeam_channel::unbounded();
        let sequencer = daw_core::sequencer::Sequencer::new(commands, audio_tx);
        let service = Service {
            session: Mutex::new(Session::new(project.clone()).unwrap()),
            recording: RecordingController::new(
                tx.clone(),
                Arc::new(AtomicU32::new(0)),
                Arc::new(AtomicU32::new(0)),
                sequencer.transport_state.clone(),
                Arc::new(AtomicU32::new(44100)),
                None,
            ),
            tx,
            ack: Arc::new(AtomicU64::new(0)),
            sample_rate: Arc::new(AtomicU32::new(44100)),
            audio_clock: Arc::new(daw_core::audio::scheduling::AudioClock::default()),
            tick: sequencer.playback_tick.clone(),
            transport: sequencer.transport_state.clone(),
            play_requested: AtomicBool::new(false),
            resources_pending_at: AtomicU64::new(0),
            error: Arc::new(Mutex::new(None)),
            master_scope: Default::default(),
            base: Mutex::new(std::env::temp_dir()),
            project_file: Mutex::new(None),
            expected_disk_hash: Mutex::new(None),
            legacy: std::env::temp_dir(),
            document_generation: AtomicU64::new(1),
            inspect_count: AtomicU64::new(0),
            hash_count: AtomicU64::new(0),
            active_previews: Mutex::new(HashMap::new()),
            cue_queue: Mutex::new(CueQueue::default()),
            shared_history: Mutex::new(Vec::new()),
            live_activity: Mutex::new(std::collections::VecDeque::new()),
            live_activity_version: AtomicU64::new(0),
            last_mcp_activity_ms: AtomicU64::new(0),
            #[cfg(unix)]
            shutdown_wake: Mutex::new(None),
        };
        let send = |command, revision| {
            service
                .execute_at(
                    &Request {
                        version: 1,
                        operation_id: operation_id(),
                        expected_revision: Some(revision),
                        expected_document_generation: None,
                        command,
                    },
                    None,
                    true,
                    false,
                )
                .unwrap()
        };
        let worker = std::thread::spawn(|| sequencer.run());
        service
            .tx
            .send(SequencerCommand::LoadProject(project))
            .unwrap();
        assert!(send(Command::Play, 0).error.is_none());
        let edit = Command::Batch {
            label: "Agent: new bass instrument".into(),
            edits: vec![Edit::Replace { project: changed }],
        };
        let blocked = send(edit.clone(), 0);
        assert_eq!(blocked.error.unwrap().code, "resources_require_pause");
        assert_eq!(blocked.revision, 0);

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut kicks = 0;
        while kicks < 3 {
            let event = audio.recv_deadline(deadline).expect("drum loop kept going");
            match event {
                AudioEvent::NoteOn {
                    strip: 0,
                    pitch: 36,
                    ..
                } => kicks += 1,
                AudioEvent::LoadStrips { .. } if kicks > 0 => {
                    panic!("instrument load reached the rolling audio relay")
                }
                AudioEvent::Applied { revision: 1, .. } => panic!("blocked edit reached playback"),
            _ => {}
            }
        }
        assert!(send(Command::Pause, 0).error.is_none());
        while service.transport.load(Ordering::Acquire) != TRANSPORT_STOPPED {
            assert!(
                std::time::Instant::now() < deadline,
                "transport did not pause"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(send(edit, 0).error.is_none());
        // Withhold the audio callback's acknowledgement to model a slow load.
        assert_eq!(
            send(Command::Play, 1).error.unwrap().code,
            "resources_loading"
        );
        loop {
            if let AudioEvent::Applied { revision: 1, ack } = audio.recv_deadline(deadline).unwrap()
            {
                ack.store(1, Ordering::Release);
                break;
            }
        }
        assert!(send(Command::Play, 1).error.is_none());
        service.tx.send(SequencerCommand::Quit).unwrap();
        worker.join().unwrap();
    }
    #[test]
    fn failed_import_retains_directory_and_undo_restores_it() {
        let mut session = Session::new(Project::default_project()).unwrap();
        session.project_directory = Some(PathBuf::from("/old/project"));
        let (tx, _rx) = crossbeam_channel::unbounded();
        let service = Service {
            session: Mutex::new(session),
            recording: RecordingController::new(
                tx.clone(),
                Arc::new(AtomicU32::new(0)),
                Arc::new(AtomicU32::new(0)),
                Arc::new(AtomicU8::new(0)),
                Arc::new(AtomicU32::new(0)),
                None,
            ),
            tx,
            ack: Arc::new(AtomicU64::new(0)),
            sample_rate: Arc::new(AtomicU32::new(0)),
            audio_clock: Arc::new(daw_core::audio::scheduling::AudioClock::default()),
            tick: Arc::new(AtomicU32::new(0)),
            transport: Arc::new(AtomicU8::new(0)),
            play_requested: AtomicBool::new(false),
            resources_pending_at: AtomicU64::new(0),
            error: Arc::new(Mutex::new(None)),
            master_scope: Default::default(),
            base: Mutex::new(PathBuf::from("/old/project")),
            project_file: Mutex::new(None),
            expected_disk_hash: Mutex::new(None),
            legacy: PathBuf::from("/"),
            document_generation: AtomicU64::new(1),
            inspect_count: AtomicU64::new(0),
            hash_count: AtomicU64::new(0),
            active_previews: Mutex::new(HashMap::new()),
            cue_queue: Mutex::new(CueQueue::default()),
            shared_history: Mutex::new(Vec::new()),
            live_activity: Mutex::new(std::collections::VecDeque::new()),
            live_activity_version: AtomicU64::new(0),
            last_mcp_activity_ms: AtomicU64::new(0),
            #[cfg(unix)]
            shutdown_wake: Mutex::new(None),
        };
        let mut request = Request {
            version: 1,
            operation_id: "import".into(),
            expected_revision: Some(9),
            expected_document_generation: None,
            command: Command::Batch {
                label: "import".into(),
                edits: vec![Edit::Tempo { bpm: 90. }],
            },
        };
        assert!(service
            .execute_at(&request, Some(Path::new("/new/project")), false, true)
            .unwrap()
            .error
            .is_some());
        assert_eq!(*service.base.lock().unwrap(), PathBuf::from("/old/project"));
        assert_eq!(service.document_generation.load(Ordering::Acquire), 1);
        request.expected_revision = Some(0);
        let ok = service
            .execute_at(&request, Some(Path::new("/new/project")), false, true)
            .unwrap();
        assert!(ok.error.is_none());
        assert_eq!(ok.document_generation, Some(2));
        assert_eq!(*service.base.lock().unwrap(), PathBuf::from("/new/project"));
        request = Request {
            operation_id: "undo".into(),
            expected_revision: Some(1),
            expected_document_generation: None,
            command: Command::Undo,
            ..request
        };
        assert!(service.execute(&request).unwrap().error.is_none());
        assert_eq!(*service.base.lock().unwrap(), PathBuf::from("/old/project"));
    }
    #[cfg(unix)]
    #[test]
    fn socket_clients_conflict_retry_undo_and_disconnect() {
        let project = Project::default_project();
        let (tx, rx) = crossbeam_channel::unbounded();
        let service = Arc::new(Service {
            session: Mutex::new(Session::new(project.clone()).unwrap()),
            recording: RecordingController::new(
                tx.clone(),
                Arc::new(AtomicU32::new(0)),
                Arc::new(AtomicU32::new(0)),
                Arc::new(AtomicU8::new(0)),
                Arc::new(AtomicU32::new(44100)),
                None,
            ),
            tx,
            ack: Arc::new(AtomicU64::new(0)),
            sample_rate: Arc::new(AtomicU32::new(44100)),
            audio_clock: Arc::new(daw_core::audio::scheduling::AudioClock::default()),
            tick: Arc::new(AtomicU32::new(123)),
            transport: Arc::new(AtomicU8::new(0)),
            play_requested: AtomicBool::new(false),
            resources_pending_at: AtomicU64::new(0),
            error: Arc::new(Mutex::new(None)),
            master_scope: Default::default(),
            base: Mutex::new(std::env::temp_dir()),
            project_file: Mutex::new(None),
            expected_disk_hash: Mutex::new(None),
            legacy: std::env::temp_dir(),
            document_generation: AtomicU64::new(1),
            inspect_count: AtomicU64::new(0),
            hash_count: AtomicU64::new(0),
            active_previews: Mutex::new(HashMap::new()),
            cue_queue: Mutex::new(CueQueue::default()),
            shared_history: Mutex::new(Vec::new()),
            live_activity: Mutex::new(std::collections::VecDeque::new()),
            live_activity_version: AtomicU64::new(0),
            last_mcp_activity_ms: AtomicU64::new(0),
            #[cfg(unix)]
            shutdown_wake: Mutex::new(None),
        });
        let socket = std::env::temp_dir().join(format!(
            "daw-test-{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let live = LiveSession::bind(
            service,
            format::project_revision(&project).unwrap(),
            socket.clone(),
        )
        .unwrap();
        let request = Request {
            version: 1,
            operation_id: "edit".into(),
            expected_revision: Some(0),
            expected_document_generation: Some(1),
            command: Command::Batch {
                label: "agent batch".into(),
                edits: vec![Edit::Tempo { bpm: 99. }],
            },
        };
        let result = call(&socket, &request).unwrap();
        assert_eq!(result.revision, 1);
        assert_eq!(result.document_generation, Some(1));
        assert_eq!(result.engine_status, "pending");
        assert_eq!(call(&socket, &request).unwrap().revision, 1);
        assert_eq!(rx.try_iter().count(), 1, "retry must not dispatch twice");
        let stale = Request {
            operation_id: "other-client".into(),
            ..request.clone()
        };
        assert_eq!(
            call(&socket, &stale).unwrap().error.unwrap().code,
            "revision_conflict"
        );
        let mut local = project.clone();
        assert!(live.sync(&mut local).unwrap());
        assert_eq!(local.project.bpm, 99.);
        live.history(false, &mut local).unwrap();
        assert_eq!(local.project.bpm, 120.);
        assert_eq!(
            call(
                &socket,
                &Request {
                    operation_id: "reconnect".into(),
                    expected_revision: None,
                    expected_document_generation: None,
                    command: Command::Inspect,
                    ..request
                }
            )
            .unwrap()
            .revision,
            2
        );
        drop(live);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while socket.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!socket.exists());
        assert!(call(&socket, &stale).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn document_generation_advances_on_same_folder_open_and_new_and_blocks_stale_writes() {
        let dir = std::env::temp_dir().join(format!(
            "daw-docgen-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut song_a = Project::default_project();
        song_a.project.name = "Song A".into();
        let mut song_b = Project::default_project();
        song_b.project.name = "Song B".into();
        song_b.project.bpm = 132.0;

        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut session = Session::new(song_a.clone()).unwrap();
        session.project_directory = Some(dir.clone());
        let service = Arc::new(Service {
            session: Mutex::new(session),
            recording: RecordingController::new(
                tx.clone(),
                Arc::new(AtomicU32::new(0)),
                Arc::new(AtomicU32::new(0)),
                Arc::new(AtomicU8::new(0)),
                Arc::new(AtomicU32::new(44100)),
                None,
            ),
            tx,
            ack: Arc::new(AtomicU64::new(0)),
            sample_rate: Arc::new(AtomicU32::new(44100)),
            audio_clock: Arc::new(daw_core::audio::scheduling::AudioClock::default()),
            tick: Arc::new(AtomicU32::new(0)),
            transport: Arc::new(AtomicU8::new(0)),
            play_requested: AtomicBool::new(false),
            resources_pending_at: AtomicU64::new(0),
            error: Arc::new(Mutex::new(None)),
            master_scope: Default::default(),
            base: Mutex::new(dir.clone()),
            project_file: Mutex::new(None),
            expected_disk_hash: Mutex::new(None),
            legacy: dir.clone(),
            document_generation: AtomicU64::new(1),
            inspect_count: AtomicU64::new(0),
            hash_count: AtomicU64::new(0),
            active_previews: Mutex::new(HashMap::new()),
            cue_queue: Mutex::new(CueQueue::default()),
            shared_history: Mutex::new(Vec::new()),
            live_activity: Mutex::new(std::collections::VecDeque::new()),
            live_activity_version: AtomicU64::new(0),
            last_mcp_activity_ms: AtomicU64::new(0),
            #[cfg(unix)]
            shutdown_wake: Mutex::new(None),
        });
        let socket = dir.join("docgen.sock");
        let live = LiveSession::bind(
            service,
            format::project_revision(&song_a).unwrap(),
            socket.clone(),
        )
        .unwrap();

        // Ordinary edit keeps document_generation at 1.
        let mut edited_a = song_a.clone();
        edited_a.project.bpm = 118.0;
        live.submit(&edited_a).unwrap();
        let state = live.inspect().unwrap();
        assert_eq!(state.document_generation, Some(1));
        assert_eq!(state.revision, 1);

        // Agent reads gen 1 / rev 1, then musician opens Song B in the SAME directory
        // before the agent's write arrives.
        let song_b_path = dir.join("song-b.daw.json");
        live.import(&song_b, &song_b_path).unwrap();
        let after_open = live.inspect().unwrap();
        assert_eq!(after_open.document_generation, Some(2));
        assert_eq!(after_open.project_directory.as_deref(), Some(dir.as_path()));
        assert_eq!(after_open.project.project.name, "Song B");

        // Stale write carrying gen 1 (even if revision happened to match!) is rejected under lock.
        let stale = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "stale-doc-write".into(),
                expected_revision: Some(after_open.revision),
                expected_document_generation: Some(1),
                command: Command::Batch {
                    label: "stale".into(),
                    edits: vec![Edit::Tempo { bpm: 90.0 }],
                },
            },
        )
        .unwrap();
        assert_eq!(stale.error.unwrap().code, "document_changed");
        assert_eq!(stale.document_generation, Some(2));
        assert_eq!(live.inspect().unwrap().project.project.bpm, 132.0);

        // Matching gen 2 succeeds and keeps gen 2 stable.
        let fresh = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "fresh-doc-write".into(),
                expected_revision: Some(after_open.revision),
                expected_document_generation: Some(2),
                command: Command::Batch {
                    label: "tempo".into(),
                    edits: vec![Edit::Tempo { bpm: 128.0 }],
                },
            },
        )
        .unwrap();
        assert!(fresh.error.is_none());
        assert_eq!(fresh.document_generation, Some(2));
        assert_eq!(fresh.project.project.bpm, 128.0);

        // New document advances generation even when content matches default_project.
        let mut local = song_b.clone();
        assert!(live.sync(&mut local).unwrap());
        let blank = Project::default_project();
        live.replace_document(&blank, None).unwrap();
        assert_eq!(live.document_generation(), 3);
        live.replace_document(&blank, None).unwrap();
        assert_eq!(live.document_generation(), 4);

        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn wakeable_transport_preserves_ordering_recovers_from_slow_client_and_shuts_down_promptly() {
        let dir = std::env::temp_dir().join(format!(
            "daw-c6-transport-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("c6.sock");
        let (live, _rx) =
            LiveSession::start_headless(Project::default_project(), None, socket.clone()).unwrap();

        // 1. Sequential ordering across 10 rapid writes.
        for i in 0..10u64 {
            let resp = call(
                &socket,
                &Request {
                    version: 1,
                    operation_id: format!("ord-{i}"),
                    expected_revision: Some(i),
                    expected_document_generation: Some(1),
                    command: Command::Batch {
                        label: format!("step {i}"),
                        edits: vec![Edit::Tempo { bpm: 100.0 + i as f64 }],
                    },
                },
            )
            .unwrap();
            assert!(resp.error.is_none());
            assert_eq!(resp.revision, i + 1);
            assert_eq!(resp.project.project.bpm, 100.0 + i as f64);
        }

        // 2. A slow/stalled reader that sends partial bytes without a newline times out cleanly
        //    and does not wedge subsequent requests.
        {
            let mut stalled = UnixStream::connect(&socket).unwrap();
            stalled.write_all(b"{\"version\":1").unwrap();
            // Drop after a short pause (EOF without newline); server must reject and stay healthy.
            std::thread::sleep(Duration::from_millis(30));
        }
        let after = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "after-stalled".into(),
                expected_revision: None,
                expected_document_generation: None,
                command: Command::Inspect,
            },
        )
        .unwrap();
        assert_eq!(after.revision, 10);

        // 3. Shutdown via wake pipe removes the socket promptly (well under 500 ms, no 20 ms poll lag).
        let t0 = std::time::Instant::now();
        drop(live);
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        while socket.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!socket.exists(), "socket did not unlink promptly after drop ({:?})", t0.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn fader_preview_bypasses_bar_delay_holds_notes_never_acks_arrangement_and_commits_one_undo() {
        use daw_core::audio::AudioEvent;

        let dir = std::env::temp_dir().join(format!(
            "daw-d5-fader-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("d5.sock");

        // Slow 60 BPM project (4 s per bar) so a rolling UpdateRevision is visibly delayed
        // until the bar boundary, while preview reaches audio immediately.
        let mut project = Project::default_project();
        project.project.bpm = 60.0;
        let (tx, commands) = crossbeam_channel::unbounded();
        let (audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let sequencer = daw_core::sequencer::Sequencer::new(commands, audio_tx);
        let tick = sequencer.playback_tick.clone();
        let transport = sequencer.transport_state.clone();
        let ack = Arc::new(AtomicU64::new(0));
        let service = Arc::new(Service {
            session: Mutex::new(Session::new(project.clone()).unwrap()),
            recording: RecordingController::new(
                tx.clone(),
                Arc::new(AtomicU32::new(0)),
                Arc::new(AtomicU32::new(0)),
                transport.clone(),
                Arc::new(AtomicU32::new(44_100)),
                None,
            ),
            tx,
            ack: Arc::clone(&ack),
            sample_rate: Arc::new(AtomicU32::new(44_100)),
            audio_clock: Arc::new(daw_core::audio::scheduling::AudioClock::default()),
            tick,
            transport,
            play_requested: AtomicBool::new(false),
            resources_pending_at: AtomicU64::new(0),
            error: Arc::new(Mutex::new(None)),
            master_scope: Default::default(),
            base: Mutex::new(dir.clone()),
            project_file: Mutex::new(None),
            expected_disk_hash: Mutex::new(None),
            legacy: dir.clone(),
            document_generation: AtomicU64::new(1),
            inspect_count: AtomicU64::new(0),
            hash_count: AtomicU64::new(0),
            active_previews: Mutex::new(HashMap::new()),
            cue_queue: Mutex::new(CueQueue::default()),
            shared_history: Mutex::new(Vec::new()),
            live_activity: Mutex::new(std::collections::VecDeque::new()),
            live_activity_version: AtomicU64::new(0),
            last_mcp_activity_ms: AtomicU64::new(0),
            #[cfg(unix)]
            shutdown_wake: Mutex::new(None),
        });
        let live = LiveSession::bind(
            Arc::clone(&service),
            format::project_revision(&project).unwrap(),
            socket.clone(),
        )
        .unwrap();

        let worker = std::thread::spawn(|| sequencer.run());
        service
            .tx
            .send(SequencerCommand::LoadProject(project.clone()))
            .unwrap();
        // Start rolling playback and wait for the first note on t2 (strip 1).
        live.transport(Command::Play).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut saw_note = false;
        while !saw_note {
            let ev = audio_rx.recv_deadline(deadline).expect("sequencer rolled");
            if matches!(ev, AudioEvent::NoteOn { strip: 1, .. }) {
                saw_note = true;
            }
        }

        // 1. Prove the delayed UpdateRevision path: submitting an arrangement edit while rolling
        //    leaves ack at 0 until the next bar boundary (pending arrangement).
        let mut pending_proj = project.clone();
        pending_proj.project.bpm = 62.0;
        live.submit(&pending_proj).unwrap();
        assert_eq!(live.status().revision, 1);
        assert_eq!(live.status().applied_revision, 0, "rolling UpdateRevision waits for bar boundary");

        // 2. Pilot Volume preview: 100 rapid fader moves coalesce nonpersistently, sound immediately
        //    (1 buffer control-to-audio latency), keep held notes sounding, and NEVER ack rev 1!
        let doc_gen = live.document_generation();
        for step in 1..=100u32 {
            let v = (step as f32) / 100.0;
            assert!(live
                .preview_track_mix(doc_gen, "t2", MixPreviewParam::Volume, v, 1)
                .unwrap());
        }
        assert_eq!(live.status().revision, 1, "previews must not create revisions");
        assert_eq!(live.active_preview_value("t2", MixPreviewParam::Volume), Some(1.0));
        assert_eq!(
            live.status().applied_revision,
            0,
            "preview must never acknowledge an unapplied arrangement"
        );

        let mut saw_gain_1 = false;
        let mut saw_premature_ack = false;
        let preview_deadline = std::time::Instant::now() + Duration::from_millis(500);
        while !saw_gain_1 {
            let ev = audio_rx
                .recv_deadline(preview_deadline)
                .expect("SetStripGain reached audio promptly before bar boundary");
            match ev {
                AudioEvent::SetStripGain { strip: 1, gain } if (gain - 1.0).abs() < 1e-4 => {
                    saw_gain_1 = true;
                }
                AudioEvent::Applied { .. } => saw_premature_ack = true,
            _ => {}
            }
        }
        assert!(!saw_premature_ack, "preview arrived before bar-boundary Applied");

        // Verify control-to-audio latency = 1 audio buffer (e.g. 256 frames) and smooth glide
        // in a real Mixer::render_block without clicking or dropping held notes.
        let mut mixer = daw_core::audio::Mixer::new(
            44_100,
            None,
            Arc::new(daw_core::audio::StripMeter::new()),
            [
                Arc::new(daw_core::audio::StripMeter::new()),
                Arc::new(daw_core::audio::StripMeter::new()),
            ],
        );
        let mut s = daw_core::audio::Strip::new(44_100);
        s.gain = 0.5;
        mixer.strips.push(s);
        mixer.handle_event(AudioEvent::SetStripGain { strip: 0, gain: 1.0 });
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        mixer.render_block(&mut l, &mut r);
        assert_eq!(mixer.strips[0].gain, 1.0, "target gain applied in 1 buffer");

        // 3. Commit once on release: 100 preview changes become ONE shared undo step, latest wins,
        //    unrelated edits (bpm=62) survive!
        let mut local = pending_proj.clone();
        live.commit_track_mix(doc_gen, "t2", MixPreviewParam::Volume, 1.0, 1, &mut local)
            .unwrap();
        assert_eq!(live.status().revision, 2, "100 previews + 1 commit = 1 revision");
        assert_eq!(local.tracks[1].volume, 1.0);
        assert_eq!(local.project.bpm, 62.0, "unrelated edit survived");
        assert_eq!(live.active_preview_value("t2", MixPreviewParam::Volume), None);

        // One Undo reverts the whole 100-step volume gesture back to original volume while keeping bpm=62.
        live.history(false, &mut local).unwrap();
        assert_eq!(local.tracks[1].volume, project.tracks[1].volume);
        assert_eq!(local.project.bpm, 62.0);

        // 4. Extend to Pan separately: 100 pan previews + 1 commit -> 1 undo, latest pan wins.
        for step in 1..=100i32 {
            let p = -0.5 + (step as f32) * 0.01; // ends at +0.5
            assert!(live
                .preview_track_mix(doc_gen, "t2", MixPreviewParam::Pan, p, 2)
                .unwrap());
        }
        let rev_before_pan = live.status().revision;
        live.commit_track_mix(doc_gen, "t2", MixPreviewParam::Pan, 0.5, 2, &mut local)
            .unwrap();
        assert_eq!(live.status().revision, rev_before_pan + 1);
        assert!((local.tracks[1].pan - 0.5).abs() < 1e-6);
        live.history(false, &mut local).unwrap();
        assert!((local.tracks[1].pan - project.tracks[1].pan).abs() < 1e-6);

        // 5. Reconciliation on cancel, stop, conflict, and track deletion:
        assert!(live
            .preview_track_mix(doc_gen, "t2", MixPreviewParam::Volume, 0.15, 3)
            .unwrap());
        local.set_track_volume("t2", 0.15);
        live.cancel_mix_previews(&mut local).unwrap();
        assert_eq!(live.active_preview_value("t2", MixPreviewParam::Volume), None);
        assert_eq!(local.tracks[1].volume, project.tracks[1].volume);

        // Conflict: remote agent bumps revision -> commit fails and reconciles preview to authoritative mix.
        let cur_rev = live.status().revision;
        assert!(live
            .preview_track_mix(doc_gen, "t2", MixPreviewParam::Volume, 0.25, 4)
            .unwrap());
        local.set_track_volume("t2", 0.25);
        let agent_edit = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "agent-conflict".into(),
                expected_revision: Some(cur_rev),
                expected_document_generation: Some(doc_gen),
                command: Command::Batch {
                    label: "agent mix".into(),
                    edits: vec![Edit::Track {
                        id: "t2".into(),
                        volume: Some(0.88),
                        pan: None,
                        muted: None,
                    }],
                },
            },
        )
        .unwrap();
        assert!(agent_edit.error.is_none());
        assert!(live
            .commit_track_mix(doc_gen, "t2", MixPreviewParam::Volume, 0.25, 4, &mut local)
            .is_err());
        assert_eq!(live.active_preview_value("t2", MixPreviewParam::Volume), None);
        assert!((local.tracks[1].volume - 0.88).abs() < 1e-6, "reconciled to authoritative mix");

        // Stop playback reconciles any active preview.
        assert!(live
            .preview_track_mix(doc_gen, "t2", MixPreviewParam::Volume, 0.1, 5)
            .unwrap());
        live.transport(Command::Stop).unwrap();
        assert_eq!(live.active_preview_value("t2", MixPreviewParam::Volume), None);
        let stop_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while service.transport.load(Ordering::Acquire) != TRANSPORT_STOPPED {
            assert!(std::time::Instant::now() < stop_deadline, "transport did not stop");
            std::thread::sleep(Duration::from_millis(2));
        }

        // Track deletion rejects/clears previews for the deleted track.
        let rev_now = live.status().revision;
        let del = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "rm-t2".into(),
                expected_revision: Some(rev_now),
                expected_document_generation: Some(doc_gen),
                command: Command::Batch {
                    label: "rm t2".into(),
                    edits: vec![Edit::RemoveTrack { id: "t2".into() }],
                },
            },
        )
        .unwrap();
        assert!(del.error.is_none());
        assert!(!live
            .preview_track_mix(doc_gen, "t2", MixPreviewParam::Volume, 0.5, 6)
            .unwrap());

        service.tx.send(SequencerCommand::Quit).unwrap();
        worker.join().unwrap();
        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn sr4_sr5_cue_queue_validation_competing_drafts_conflict_keep_engine_ack_undo_and_disconnect() {
        use daw_core::project::{ArrangementSlot, Note, Pattern, PianoRollPattern, TrackType};
        use daw_core::session::{CueRequest, CueStatus};

        let dir = std::env::temp_dir().join(format!("daw-sr4-sr5-{}", operation_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let song_path = dir.join("song.daw.json");
        let socket = dir.join("sr.sock");

        let mut base = Project::default_project();
        base.patterns = vec![
            Pattern::PianoRoll(PianoRollPattern {
                id: "p_drums".into(),
                name: "Drums".into(),
                bars: 4,
                ticks_per_bar: 480,
                notes: vec![Note { pitch: 36, tick: 0, duration: 120, vel: 100 }],
                swing: None,
                legato: false,
                legato_max_gap_ticks: None,
                legato_overlap_ticks: 0,
                cc_events: vec![],
                pitch_bends: vec![],
            }),
            Pattern::PianoRoll(PianoRollPattern {
                id: "p_bass".into(),
                name: "Bass".into(),
                bars: 4,
                ticks_per_bar: 480,
                notes: vec![Note { pitch: 40, tick: 0, duration: 240, vel: 95 }],
                swing: None,
                legato: false,
                legato_max_gap_ticks: None,
                legato_overlap_ticks: 0,
                cc_events: vec![],
                pitch_bends: vec![],
            }),
        ];
        base.tracks[0].patterns = vec!["p_drums".into()];
        base.tracks[1].patterns = vec!["p_bass".into()];
        base.arrangement = vec![
            ArrangementSlot { track: "t1".into(), pattern: "p_drums".into(), bar: 0, offset_ticks: 0, len_bars: Some(4), gain: 1.0 },
            ArrangementSlot { track: "t1".into(), pattern: "p_drums".into(), bar: 4, offset_ticks: 0, len_bars: Some(4), gain: 1.0 },
            ArrangementSlot { track: "t2".into(), pattern: "p_bass".into(), bar: 0, offset_ticks: 0, len_bars: Some(8), gain: 1.0 },
        ];
        format::save(&base, &song_path).unwrap();

        let (live, rx) = LiveSession::start_headless(base.clone(), Some(&song_path), socket.clone()).unwrap();
        // Before any real client claims a cue, AI connectivity MUST NOT be advertised.
        assert!(!live.has_verified_client());

        let snap = live.inspect().unwrap();
        let make_cue = |id: &str, timeout_ms: u64, created_ms: u64| CueRequest {
            id: id.into(),
            document_generation: snap.document_generation,
            base_revision: snap.revision,
            base_hash: snap.project_hash.clone(),
            track_id: "t1".into(),
            track_name: "Drums".into(),
            start_bar: 0,
            end_bar: 4,
            scope: daw_core::session::CueScope::ThisOccurrence,
            repeat_count: 2,
            guide_track_ids: vec!["t2".into()],
            protected_track_ids: vec!["t2".into()],
            comments_context: vec![],
            prompt: "tighter kick on bars 1-4".into(),
            created_epoch_ms: created_ms,
            timeout_ms,
        };

        // 1. Timeout expiration test.
        live.enqueue_cue(make_cue("cue-timeout", 1, 1)).unwrap();
        let listed_t = live.list_cues();
        assert_eq!(listed_t[0].status, CueStatus::Expired);

        // 2. Cancellation test (late reply rejected).
        live.enqueue_cue(make_cue("cue-cancel", 60_000, now_epoch_ms())).unwrap();
        live.cancel_cue("cue-cancel").unwrap();
        let late_reply = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "late-1".into(),
                expected_revision: None,
                expected_document_generation: snap.document_generation,
                command: Command::ReturnCueDraft {
                    reply_id: "r-late".into(),
                    cue_id: "cue-cancel".into(),
                    client_id: "det-client".into(),
                    actor: "player:Drums (ai)".into(),
                    label: "Late".into(),
                    base_revision: snap.revision,
                    base_hash: snap.project_hash.clone(),
                    edits: vec![Edit::Track { id: "t1".into(), volume: Some(0.9), pan: None, muted: None }],
                    diff_summary: vec![],
                    compared_render_id: None,
                    compared_base_render_id: None,
                },
            },
        )
        .unwrap();
        assert!(late_reply.error.is_some());

        // 3. Active cue claimed by real deterministic client over Unix socket!
        live.enqueue_cue(make_cue("cue-drums", 60_000, now_epoch_ms())).unwrap();
        let claim = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "claim-1".into(),
                expected_revision: None,
                expected_document_generation: snap.document_generation,
                command: Command::ClaimCue {
                    client_id: "det-client".into(),
                    cue_id: Some("cue-drums".into()),
                },
            },
        )
        .unwrap();
        assert!(claim.error.is_none());
        assert_eq!(claim.claimed_cue.as_ref().unwrap().id, "cue-drums");
        assert!(live.has_verified_client(), "verified only after real client claim");

        // 4. Reject invalid edits: Replace, protected track edit, and pattern-reuse bleed on p_drums!
        let bad_reuse = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "ret-bad-reuse".into(),
                expected_revision: None,
                expected_document_generation: snap.document_generation,
                command: Command::ReturnCueDraft {
                    reply_id: "r-bad".into(),
                    cue_id: "cue-drums".into(),
                    client_id: "det-client".into(),
                    actor: "player:Drums (ai)".into(),
                    label: "Bad reuse".into(),
                    base_revision: snap.revision,
                    base_hash: snap.project_hash.clone(),
                    edits: vec![Edit::SetNotes {
                        pattern_id: "p_drums".into(),
                        notes: vec![Note { pitch: 38, tick: 120, duration: 60, vel: 100 }],
                    }],
                    diff_summary: vec![],
                    compared_render_id: None,
                    compared_base_render_id: None,
                },
            },
        )
        .unwrap();
        assert!(bad_reuse.error.as_ref().unwrap().message.contains("reused"));

        // 5. Return TWO valid competing drafts (isolating a new pattern on bars 0..4) + duplicate reply dedup!
        let valid_edits = |pid: &str, pitch: u8| {
            vec![
                Edit::AddPianoRoll {
                    track_id: "t1".into(),
                    pattern_id: pid.into(),
                    name: format!("Kick {pid}"),
                    bars: 4,
                    notes: vec![
                        Note { pitch: 36, tick: 0, duration: 120, vel: 110 },
                        Note { pitch, tick: 240, duration: 120, vel: 100 },
                    ],
                },
                Edit::RemoveClip { track_id: "t1".into(), bar: 0, offset_ticks: 0 },
                Edit::PlaceClip {
                    track_id: "t1".into(),
                    pattern_id: pid.into(),
                    bar: 0,
                    offset_ticks: 0,
                    len_bars: Some(4),
                    gain: 1.0,
                },
            ]
        };
        for (rid, pid, pitch, label) in [
            ("reply-1", "p_drums_take1", 36, "Tighter kick"),
            ("reply-1", "p_drums_take1", 36, "Tighter kick"), // duplicate reply -> dedup!
            ("reply-2", "p_drums_take2", 38, "Syncopated snare"),
        ] {
            let ret = call(
                &socket,
                &Request {
                    version: 1,
                    operation_id: format!("op-{rid}-{pitch}"),
                    expected_revision: None,
                    expected_document_generation: snap.document_generation,
                    command: Command::ReturnCueDraft {
                        reply_id: rid.into(),
                        cue_id: "cue-drums".into(),
                        client_id: "det-client".into(),
                        actor: "player:Drums (ai)".into(),
                        label: label.into(),
                        base_revision: snap.revision,
                        base_hash: snap.project_hash.clone(),
                        edits: valid_edits(pid, pitch),
                        diff_summary: vec![format!("added hit pitch {pitch} on bar 1")],
                        compared_render_id: Some(format!("cmp-{rid}")),
                        compared_base_render_id: Some("cmp-base".into()),
                    },
                },
            )
            .unwrap();
            assert!(ret.error.is_none(), "{ret:?}");
        }
        let cue_state = live.list_cues().into_iter().find(|c| c.request.id == "cue-drums").unwrap();
        assert_eq!(cue_state.drafts.len(), 2, "duplicate reply-1 must deduplicate while keeping 2 competing drafts");

        // Rejecting reply-2 leaves ZERO undo or shared history entries!
        live.reject_cue_draft("cue-drums", "reply-2").unwrap();
        assert!(live.shared_history().is_empty());

        // 6. SR5: Musician changes bass from Arrange while drums draft is pending -> stale keep rejected!
        let mut bass_edited = live.inspect().unwrap().project;
        bass_edited.tracks[1].volume = 0.62;
        live.submit(&bass_edited).unwrap();
        let stale_keep = live.keep_cue_draft("cue-drums", "reply-1").unwrap_err();
        assert!(stale_keep.to_string().contains("stale_base"), "{stale_keep}");

        // Rebuild draft against new base (clears comparison), verify fresh comparison required, then keep!
        let rebuilt = live.rebuild_cue_draft("cue-drums", "reply-1").unwrap();
        assert!(rebuilt.compared_render_id.is_none());
        assert!(live.keep_cue_draft("cue-drums", "reply-1").unwrap_err().to_string().contains("comparison_required"));

        // Simulate a receipt from the private audio path, never the remote client.
        live.service.transport.store(daw_core::audio::input::TRANSPORT_ROLLING, Ordering::Release);
        live.service.ack.store(rebuilt.base_revision, Ordering::Release);
        live.preview_cue("cue-drums", "reply-1", true).unwrap();
        {
            let mut q = live.service.cue_queue.lock().unwrap();
            q.preview.as_ref().unwrap().2.entered.store(1, Ordering::Release);
            q.poll_preview();
        }
        let kept_resp = live.keep_cue_draft("cue-drums", "reply-1").unwrap();
        assert_eq!(kept_resp.revision, 2);
        // Engine has not acked revision 2 yet -> status MUST be Kept (not Applied)!
        let before_ack = live.list_cues().into_iter().find(|c| c.request.id == "cue-drums").unwrap();
        assert_eq!(before_ack.status, CueStatus::Kept);

        // Simulate engine ack arriving on the SequencerCommand channel -> transitions to Applied!
        while let Ok(cmd) = rx.try_recv() {
            if let SequencerCommand::UpdateRevision { revision, ack, .. } = cmd {
                ack.store(revision, Ordering::Release);
            }
        }
        live.poll_cue_acks();
        let after_ack = live.list_cues().into_iter().find(|c| c.request.id == "cue-drums").unwrap();
        assert_eq!(after_ack.status, CueStatus::Applied);
        assert_eq!(live.shared_history().len(), 1);
        assert_eq!(live.shared_history()[0].affected_bars, Some([0, 4]));
        assert_eq!(live.shared_history()[0].revision, 2);

        // Undo from Room reverts kept drums while preserving musician's Arrange bass edit; save & reopen!
        let undone = live.service.execute(&Request {
            version: 1,
            operation_id: "room-undo".into(),
            expected_revision: Some(2),
            expected_document_generation: snap.document_generation,
            command: Command::Undo,
        }).unwrap();
        assert!(undone.error.is_none());
        assert!((undone.project.tracks[1].volume - 0.62).abs() < 1e-6, "musician bass edit survives Room undo");
        assert!(undone.project.patterns.iter().all(|p| p.id() != "p_drums_take1"));
        format::save(&undone.project, &song_path).unwrap();
        let reopened = format::load(&song_path).unwrap();
        assert!((reopened.tracks[1].volume - 0.62).abs() < 1e-6);

        // Disconnect client (no further socket callers): local editing & saving continue seamlessly!
        let mut after_disc = kept_resp.project.clone();
        assert!(live.sync(&mut after_disc).unwrap());
        assert_eq!(format::project_revision(&after_disc).unwrap(), format::project_revision(&reopened).unwrap());
        after_disc.add_track(TrackType::Audio);
        live.submit(&after_disc).unwrap();
        format::save(&after_disc, &song_path).unwrap();
        assert_eq!(format::load(&song_path).unwrap().tracks.len(), 3);

        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn sr4_sr5_live_socket_enforces_claim_owner_fake_ids_superseded_ack_and_idempotent_keep() {
        let dir = std::env::temp_dir().join(format!(
            "daw-sr4-sr5-sock-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let song_path = dir.join("song.daw.json");
        let base = Project::default_project();
        format::save(&base, &song_path).unwrap();
        let socket = dir.join("live.sock");
        let (live, _rx) = LiveSession::start_headless(base.clone(), Some(&song_path), socket.clone()).unwrap();

        // 1) Empty ClaimCue over real Unix socket must NEVER mark client verified!
        let empty_claim = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "empty-poll".into(),
                expected_revision: None,
                expected_document_generation: None,
                command: Command::ClaimCue {
                    client_id: "poller-1".into(),
                    cue_id: None,
                },
            },
        )
        .unwrap();
        assert!(empty_claim.claimed_cue.is_none());
        assert!(!live.has_verified_client(), "empty poll must never verify client");

        // 2) Enqueue cue on t1 (Drums), claim by client-A.
        let snap = live.inspect().unwrap();
        let cue = CueRequest {
            id: "cue-owner-test".into(),
            document_generation: snap.document_generation,
            base_revision: snap.revision,
            base_hash: snap.project_hash.clone(),
            track_id: "t1".into(),
            track_name: "Drums".into(),
            start_bar: 0,
            end_bar: 4,
            scope: daw_core::session::CueScope::ThisOccurrence,
            repeat_count: 1,
            guide_track_ids: vec!["t2".into()],
            protected_track_ids: vec!["t2".into()],
            comments_context: vec![],
            prompt: "tighter drums".into(),
            created_epoch_ms: now_epoch_ms(),
            timeout_ms: 60_000,
        };
        live.enqueue_cue(cue).unwrap();

        let claimed = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "claim-a".into(),
                expected_revision: None,
                expected_document_generation: snap.document_generation,
                command: Command::ClaimCue {
                    client_id: "client-A".into(),
                    cue_id: Some("cue-owner-test".into()),
                },
            },
        )
        .unwrap();
        assert!(claimed.claimed_cue.is_some());
        assert!(live.has_verified_client());

        let valid_edits = vec![
            Edit::AddPianoRoll {
                track_id: "t1".into(),
                pattern_id: "p_drums_b".into(),
                name: "Drums B".into(),
                bars: 1,
                notes: vec![daw_core::project::Note { pitch: 36, tick: 0, duration: 60, vel: 100 }],
            },
            Edit::PlaceClip {
                track_id: "t1".into(),
                pattern_id: "p_drums_b".into(),
                bar: 0,
                offset_ticks: 0,
                len_bars: None,
                gain: 1.0,
            },
        ];

        // 3) Second client (client-B) trying to return a draft against client-A's cue is rejected!
        let rogue = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "return-rogue".into(),
                expected_revision: None,
                expected_document_generation: snap.document_generation,
                command: Command::ReturnCueDraft {
                    client_id: "client-B".into(),
                    cue_id: "cue-owner-test".into(),
                    reply_id: "reply-rogue".into(),
                    actor: "player:Drums".into(),
                    label: "Rogue".into(),
                    base_revision: snap.revision,
                    base_hash: snap.project_hash.clone(),
                    edits: valid_edits.clone(),
                    diff_summary: vec!["rogue".into()],
                    compared_render_id: Some("never-rendered".into()),
                    compared_base_render_id: Some("nonexistent".into()),
                },
            },
        )
        .unwrap();
        assert!(rogue.error.is_some(), "wrong claimant must be rejected");

        // 4) Legitimate client-A submits draft with fake comparison IDs -> accepted as DraftReady,
        //    but fake comparison IDs MUST be discarded so Keep is rejected before local audition!
        let ret = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "return-a".into(),
                expected_revision: None,
                expected_document_generation: snap.document_generation,
                command: Command::ReturnCueDraft {
                    client_id: "client-A".into(),
                    cue_id: "cue-owner-test".into(),
                    reply_id: "reply-1".into(),
                    actor: "player:Drums".into(),
                    label: "Tight Drums".into(),
                    base_revision: snap.revision,
                    base_hash: snap.project_hash.clone(),
                    edits: valid_edits,
                    diff_summary: vec!["tighter kick".into()],
                    compared_render_id: Some("never-rendered".into()),
                    compared_base_render_id: Some("nonexistent".into()),
                },
            },
        )
        .unwrap();
        assert!(ret.error.is_none(), "{:?}", ret.error);
        let row = live.cue_rows().into_iter().find(|r| r.id == "cue-owner-test").unwrap();
        assert!(!row.drafts[0].compared, "client-supplied fake comparison IDs must never satisfy Keep");
        assert!(live.keep_cue_draft("cue-owner-test", "reply-1").is_err());

        // 5) Audition locally (engine enters preview) -> now Keep succeeds!
        assert!(live.preview_cue("cue-owner-test", "reply-1", true).is_err(), "preview requires active playback");
        live.service.play_requested.store(true, Ordering::Release);
        live.service.transport.store(daw_core::audio::input::TRANSPORT_ROLLING, Ordering::Release);
        live.preview_cue("cue-owner-test", "reply-1", true).unwrap();
        {
            let mut q = live.service.cue_queue.lock().unwrap();
            q.preview.as_ref().unwrap().2.entered.store(1, Ordering::Release);
            q.poll_preview();
        }
        let kept = live.keep_cue_draft("cue-owner-test", "reply-1").unwrap();
        assert_eq!(kept.revision, 1);

        // 6) Cancel after Keep must fail ("already kept. Use Undo").
        assert!(live.cancel_cue("cue-owner-test").is_err());

        // 7) If engine ack jumps to revision 2 (skipping kept revision 1), cue becomes Superseded, NEVER Applied!
        live.service.ack.store(2, Ordering::Release);
        live.poll_cue_acks();
        let after = live.cue_rows().into_iter().find(|r| r.id == "cue-owner-test").unwrap();
        assert_eq!(after.status, CueStatus::Superseded);
        assert!(after.error.as_deref().unwrap_or("").contains("superseded"));

        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn h6_live_open_vs_save_as_isolates_two_songs_in_same_directory_and_reports_copy_error() {
        let root = std::env::temp_dir().join(format!(
            "daw-h6-live-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let dir_shared = root.join("shared");
        let dir_b = root.join("other_b");
        let dir_c = root.join("save_as_c");
        let dir_blocked = root.join("blocked_d");
        std::fs::create_dir_all(&dir_shared).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        std::fs::create_dir_all(&dir_c).unwrap();
        std::fs::create_dir_all(&dir_blocked).unwrap();

        let song_a_path = dir_shared.join("song_a.daw.json");
        let song_b_same_path = dir_shared.join("song_b.daw.json");
        let song_other_path = dir_b.join("other.daw.json");
        let mut song_a = Project::default_project();
        song_a.project.name = "Song A".into();
        let mut song_b = Project::default_project();
        song_b.project.name = "Song B".into();
        format::save(&song_a, &song_a_path).unwrap();
        format::save(&song_b, &song_b_same_path).unwrap();
        format::save(&song_b, &song_other_path).unwrap();

        let socket = root.join("h6.sock");
        let (live, _rx) = LiveSession::start_headless(song_a.clone(), Some(&song_a_path), socket).unwrap();
        live.save_named_version("v-a1", "A v1", "", None, None).unwrap();

        // Switch to song_b in the SAME directory -> saves its own version without colliding with A.
        live.replace_document(&song_b, Some(&song_b_same_path)).unwrap();
        live.save_named_version("v-b1", "B v1", "", None, None).unwrap();
        let (b_list, _) = live.list_named_versions().unwrap();
        assert_eq!(b_list.len(), 1);
        assert_eq!(b_list[0].manifest.id, "v-b1");
        // Asking for A's version by name leaves B untouched.
        let before = live.inspect().unwrap();
        assert!(live.preview_named_version("v-a1").is_err());
        let refused = live.restore_named_version("v-a1").unwrap_err().to_string();
        assert!(refused.contains("song_a.daw.json"), "{refused}");
        let after = live.inspect().unwrap();
        assert_eq!((after.revision, after.project_hash), (before.revision, before.project_hash));

        // Open song in dir_b -> dir_b gains ZERO version files!
        live.replace_document(&song_b, Some(&song_other_path)).unwrap();
        assert!(!format::versions_dir(&dir_b).exists(), "Open must never copy versions into opened dir");

        // Re-open song_a in dir_shared and Save As into dir_c -> copies ONLY v-a1 (NOT v-b1!).
        live.replace_document(&song_a, Some(&song_a_path)).unwrap();
        let dest_c = dir_c.join("song_a_export.daw.json");
        format::save(&song_a, &dest_c).unwrap();
        live.adopt_saved_copy(&song_a, &dest_c).unwrap();
        let (c_list, _) = live.list_named_versions().unwrap();
        assert_eq!(c_list.len(), 1);
        assert_eq!(c_list[0].manifest.id, "v-a1");
        assert!(!format::versions_dir(&dir_c).join("v-b1").exists());

        // Failed Save As into blocked_d (where `versions` is a regular file) must return Err and keep dir_c open!
        std::fs::write(dir_blocked.join("versions"), b"blocker").unwrap();
        let blocked_dest = dir_blocked.join("fail.daw.json");
        assert!(live.adopt_saved_copy(&song_a, &blocked_dest).is_err());
        assert_eq!(live.project_directory(), std::path::absolute(&dir_c).unwrap());

        drop(live);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn socket_save_project_tracks_disk_hash_and_writes_atomic_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let song_path = dir.path().join("jam.daw.json");
        let bak_path = dir.path().join("jam.daw.json.bak");
        let socket = dir.path().join("jam.sock");
        let base = Project::default_project();
        format::save(&base, &song_path).unwrap();
        let original_bytes = std::fs::read(&song_path).unwrap();

        let (live, _rx) =
            LiveSession::start_headless(base, Some(&song_path), socket.clone()).unwrap();

        let edit1 = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "jam-bpm-132".into(),
                expected_revision: Some(0),
                expected_document_generation: Some(1),
                command: Command::Batch {
                    label: "tempo 132".into(),
                    edits: vec![Edit::Tempo { bpm: 132.0 }],
                },
            },
        )
        .unwrap();
        assert!(edit1.error.is_none(), "{:?}", edit1.error);

        let save1 = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "save-1".into(),
                expected_revision: Some(1),
                expected_document_generation: Some(1),
                command: Command::SaveProject,
            },
        )
        .unwrap();
        assert!(save1.error.is_none(), "{:?}", save1.error);
        assert_eq!(format::load(&song_path).unwrap().project.bpm, 132.0);
        assert_eq!(std::fs::read(&bak_path).unwrap(), original_bytes);
        let after_save1_bytes = std::fs::read(&song_path).unwrap();

        let edit2 = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "jam-bpm-140".into(),
                expected_revision: Some(1),
                expected_document_generation: Some(1),
                command: Command::Batch {
                    label: "tempo 140".into(),
                    edits: vec![Edit::Tempo { bpm: 140.0 }],
                },
            },
        )
        .unwrap();
        assert!(edit2.error.is_none(), "{:?}", edit2.error);

        let save2 = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "save-2".into(),
                expected_revision: Some(2),
                expected_document_generation: Some(1),
                command: Command::SaveProject,
            },
        )
        .unwrap();
        assert!(save2.error.is_none(), "{:?}", save2.error);
        assert_eq!(format::load(&song_path).unwrap().project.bpm, 140.0);
        assert_eq!(std::fs::read(&bak_path).unwrap(), after_save1_bytes);

        let ckpt = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "ckpt-1".into(),
                expected_revision: Some(2),
                expected_document_generation: Some(1),
                command: Command::SaveCheckpoint {
                    label: "jam-start".into(),
                },
            },
        )
        .unwrap();
        assert!(ckpt.error.is_none(), "{:?}", ckpt.error);
        let (versions, warnings) =
            format::list_named_versions_for_project(dir.path(), Some("jam.daw.json")).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].manifest.name, "jam-start");
        assert_eq!(versions[0].manifest.id, "jam-start");

        // External conflicting write must fail SaveProject instead of overwriting disk.
        let mut external = format::load(&song_path).unwrap();
        external.project.bpm = 99.0;
        format::save(&external, &song_path).unwrap();
        let conflict = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "save-conflict".into(),
                expected_revision: Some(2),
                expected_document_generation: Some(1),
                command: Command::SaveProject,
            },
        )
        .unwrap();
        let err = conflict.error.expect("external disk conflict must fail save");
        assert_eq!(err.code, "save_conflict", "{err:?}");
        assert_eq!(format::load(&song_path).unwrap().project.bpm, 99.0);

        drop(live);
    }

    #[cfg(unix)]
    #[test]
    fn loop_jam_recorded_take_commit_succeeds_while_rolling() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("loop-jam.sock");
        let mut project = Project::default_project();
        project.loop_region.enabled = true;
        let guitar_id = project.add_track(daw_core::project::TrackType::Audio);
        let (live, rx) = LiveSession::start_headless(project.clone(), None, socket.clone()).unwrap();
        live.set_headless_runtime_state(true, None);

        // External edit adding an AudioClip is still blocked while rolling.
        let mut with_clip = project.clone();
        with_clip.audio_clips.push(daw_core::project::AudioClip {
            track: guitar_id.clone(),
            path: dir.path().join("ext.wav").to_string_lossy().into_owned(),
            start_sec: 0.0,
            offset_sec: 0.0,
            len_sec: 2.0,
            gain: 1.0,
            ..Default::default()
        });
        let blocked = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "ext-audio-clip".into(),
                expected_revision: Some(0),
                expected_document_generation: Some(1),
                command: Command::Batch {
                    label: "external clip".into(),
                    edits: vec![Edit::Replace { project: with_clip }],
                },
            },
        )
        .unwrap();
        assert_eq!(blocked.error.unwrap().code, "resources_require_pause");

        // Dedicated recording commit path bypasses resources_require_pause and appends clips.
        let pass1 = dir.path().join("guitar-p1.wav").to_string_lossy().into_owned();
        let pass2 = dir.path().join("guitar-p2.wav").to_string_lossy().into_owned();
        let idx1 = live
            .service
            .commit_recorded_take(RecordedClipCommit {
                track_id: guitar_id.clone(),
                path: pass1.clone(),
                start_sec: 0.0,
                offset_sec: 0.012,
                len_sec: 1.988,
                silence_clip_index: None,
            })
            .unwrap();
        assert_eq!(idx1, 0);
        let idx2 = live
            .service
            .commit_recorded_take(RecordedClipCommit {
                track_id: guitar_id.clone(),
                path: pass2.clone(),
                start_sec: 0.0,
                offset_sec: 0.012,
                len_sec: 1.988,
                silence_clip_index: Some(idx1),
            })
            .unwrap();
        assert_eq!(idx2, 1);

        let snap = live.inspect().unwrap();
        assert_eq!(snap.revision, 2);
        assert_eq!(snap.project.audio_clips.len(), 2);
        assert_eq!(snap.project.audio_clips[0].path, pass1);
        assert_eq!(snap.project.audio_clips[0].gain, 0.0);
        assert_eq!(snap.project.audio_clips[1].path, pass2);
        assert_eq!(snap.project.audio_clips[1].gain, 1.0);
        assert_eq!(snap.project.audio_clips[1].track, guitar_id);

        let mut updates = 0;
        while let Ok(cmd) = rx.try_recv() {
            if matches!(cmd, SequencerCommand::UpdateRevision { .. }) {
                updates += 1;
            }
        }
        assert_eq!(updates, 2);

        drop(live);
    }

    #[cfg(unix)]
    #[test]
    fn extend_horizon_and_scheduled_start_commands_work_over_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("horizon.sock");
        let mut project = Project::default_project();
        let guitar_id = project.add_track(daw_core::project::TrackType::Audio);
        let (live, rx) = LiveSession::start_headless(project, None, socket.clone()).unwrap();
        let (capture, _take_tx) = daw_core::audio::input::CaptureStream::synthetic(
            48_000,
            daw_core::audio::input::InputChannels::Mono(0),
        );
        live.recording().attach_synthetic_remote_for_test(capture.remote());

        let sched = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "sched-1".into(),
                expected_revision: Some(0),
                expected_document_generation: Some(1),
                command: Command::ScheduledStartRecording {
                    edits: vec![Edit::Tempo { bpm: 126.0 }],
                    track_id: guitar_id.clone(),
                    target_device_frame: Some(48_000),
                    count_in_bars: 0,
                },
            },
        )
        .unwrap();
        assert!(sched.error.is_none(), "{:?}", sched.error);
        assert_eq!(sched.revision, 1);
        assert_eq!(sched.project.project.bpm, 126.0);
        assert_eq!(sched.recent_edit, "scheduled jam start");
        assert_eq!(
            live.undo_len(),
            1,
            "ScheduledStartRecording must push 1 shared undo entry"
        );
        // Retrying ScheduledStartRecording with same operation_id replays cached response.
        let retry_sched = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "sched-1".into(),
                expected_revision: Some(0),
                expected_document_generation: Some(1),
                command: Command::ScheduledStartRecording {
                    edits: vec![Edit::Tempo { bpm: 126.0 }],
                    track_id: guitar_id.clone(),
                    target_device_frame: Some(48_000),
                    count_in_bars: 0,
                },
            },
        )
        .unwrap();
        assert!(retry_sched.error.is_none());
        assert_eq!(retry_sched.revision, 1);
        let mut sched_count = 0;
        while let Ok(cmd) = rx.try_recv() {
            if let SequencerCommand::ScheduledRecordStart {
                project: p,
                revision,
                count_in_bars,
                target_device_frame,
                ack,
            } = cmd
            {
                assert_eq!(p.project.bpm, 126.0);
                assert_eq!(revision, 1);
                assert_eq!(count_in_bars, 0);
                assert_eq!(target_device_frame, Some(48_000));
                assert!(ack.is_some());
                sched_count += 1;
            }
        }
        assert_eq!(
            sched_count, 1,
            "ScheduledRecordStart must be forwarded exactly once on retry"
        );

        let ext = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "ext-1".into(),
                expected_revision: Some(1),
                expected_document_generation: Some(1),
                command: Command::ExtendHorizon {
                    label: "extend bars 5-8".into(),
                    edits: vec![
                        Edit::AddTempoChange {
                            tick: 480,
                            bpm: 128.0,
                            ramp: false,
                        },
                        Edit::TrackEffects {
                            id: "t1".into(),
                            patch: daw_core::session::EffectPatch {
                                reverb: Some(0.35),
                                ..Default::default()
                            },
                        },
                        Edit::Returns {
                            patch: daw_core::session::ReturnsPatch {
                                reverb: Some(daw_core::session::ReverbReturnPatch {
                                    gain: Some(0.6),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                        },
                        Edit::LoopRegion(daw_core::project::LoopRegion {
                            enabled: true,
                            start_bar: 0,
                            end_bar: 4,
                            ..Default::default()
                        }),
                    ],
                },
            },
        )
        .unwrap();
        assert!(ext.error.is_none(), "{:?}", ext.error);
        assert_eq!(ext.revision, 2);
        assert_eq!(ext.project.tempo_changes.len(), 1);
        assert_eq!(ext.project.tempo_changes[0].bpm, 128.0);
        assert!((ext.project.tracks[0].effects.reverb - 0.35).abs() < 1e-6);
        assert!((ext.project.returns.reverb.gain - 0.6).abs() < 1e-6);
        assert!(ext.project.loop_region.enabled);
        assert_eq!(
            live.undo_len(),
            1,
            "ExtendHorizon must not push undo history"
        );

        let undo = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "undo-check".into(),
                expected_revision: Some(2),
                expected_document_generation: Some(1),
                command: Command::Undo,
            },
        )
        .unwrap();
        assert!(undo.error.is_none(), "{:?}", undo.error);
        assert_eq!(undo.project.project.bpm, 120.0);
        assert_eq!(live.undo_len(), 0);

        let empty_undo = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "undo-empty".into(),
                expected_revision: Some(undo.revision),
                expected_document_generation: Some(1),
                command: Command::Undo,
            },
        )
        .unwrap();
        assert!(empty_undo.error.is_some(), "undo stack should now be empty");

        drop(live);
    }

    #[cfg(unix)]
    #[test]
    fn recording_controller_collector_auto_commits_saved_takes_while_rolling() {
        use daw_core::audio::input::{CaptureStream, InputChannels, TakeEvent, TakeResult};
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("collector.sock");
        let mut project = Project::default_project();
        project.loop_region.enabled = true;
        let guitar_id = project.add_track(daw_core::project::TrackType::Audio);
        let (live, _rx) = LiveSession::start_headless(project, None, socket.clone()).unwrap();
        live.set_headless_runtime_state(true, None);

        let (capture, take_tx) = CaptureStream::synthetic(48_000, InputChannels::Mono(0));
        live.recording()
            .attach_synthetic_remote_for_test(capture.remote());
        live.recording().set_session_active_for_test(true);
        live.recording().set_latency_trim_ms(0.0);
        live.recording().begin_take_session(&guitar_id, 0, Some(dir.path()));

        let p1 = dir.path().join("auto-p1.wav");
        let p2 = dir.path().join("auto-p2.wav");
        take_tx
            .send(TakeEvent::Saved(TakeResult {
                path: p1.clone(),
                duration_sec: 1.5,
                dropped_frames: 0,
                start_tick: 0,
            }))
            .unwrap();
        take_tx
            .send(TakeEvent::Saved(TakeResult {
                path: p2.clone(),
                duration_sec: 1.5,
                dropped_frames: 0,
                start_tick: 0,
            }))
            .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while live.inspect().unwrap().project.audio_clips.len() < 2
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let snap = live.inspect().unwrap();
        assert_eq!(snap.project.audio_clips.len(), 2);
        assert_eq!(snap.project.audio_clips[0].gain, 0.0);
        assert_eq!(snap.project.audio_clips[1].gain, 1.0);
        assert_eq!(snap.project.audio_clips[1].path, p2.to_string_lossy());
        let (notices, _needs_release) = live.recording().drain_notices();
        let saved: Vec<_> = notices.iter().filter(|n| n.saved_clip.is_some()).collect();
        assert_eq!(saved.len(), 2, "notices: {notices:?}");
        assert_eq!(
            saved[1].saved_clip.as_ref().map(|(_, p)| p.as_str()),
            Some(p2.to_string_lossy().as_ref())
        );

        live.recording().stop_take(false);
        live.recording().set_session_active_for_test(false);
        live.recording().disarm();
        drop(capture);
        drop(live);
    }

    #[cfg(unix)]
    #[test]
    fn frontend_save_and_socket_save_stay_in_sync_without_false_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let song_path = dir.path().join("sync-save.daw.json");
        let socket = dir.path().join("sync-save.sock");
        let base = Project::default_project();
        format::save(&base, &song_path).unwrap();
        let (live, _rx) =
            LiveSession::start_headless(base.clone(), Some(&song_path), socket.clone()).unwrap();

        // Direct frontend save updates expected_disk_hash via LiveSession helper.
        let mut fe = base.clone();
        fe.project.bpm = 111.0;
        let fe_rev = format::save_if_unchanged(
            &fe,
            &song_path,
            live.expected_disk_hash().as_deref(),
        )
        .unwrap();
        live.set_expected_disk_hash(Some(fe_rev.clone()));
        live.submit(&fe).unwrap();

        // Subsequent socket SaveProject must succeed with zero false conflict.
        let snap = live.inspect().unwrap();
        let save_resp = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "sock-save-after-fe".into(),
                expected_revision: Some(snap.revision),
                expected_document_generation: snap.document_generation,
                command: Command::SaveProject,
            },
        )
        .unwrap();
        assert!(save_resp.error.is_none(), "{:?}", save_resp.error);

        // Retrying SaveProject with same operation_id replays cached response.
        let retry = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "sock-save-after-fe".into(),
                expected_revision: Some(snap.revision),
                expected_document_generation: snap.document_generation,
                command: Command::SaveProject,
            },
        )
        .unwrap();
        assert!(retry.error.is_none());

        // Subsequent SaveCheckpoint retry does not duplicate named version.
        let ck1 = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "ckpt-dedup".into(),
                expected_revision: Some(snap.revision),
                expected_document_generation: snap.document_generation,
                command: Command::SaveCheckpoint {
                    label: "dedup-mark".into(),
                },
            },
        )
        .unwrap();
        assert!(ck1.error.is_none(), "{:?}", ck1.error);
        let ck2 = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "ckpt-dedup".into(),
                expected_revision: Some(snap.revision),
                expected_document_generation: snap.document_generation,
                command: Command::SaveCheckpoint {
                    label: "dedup-mark".into(),
                },
            },
        )
        .unwrap();
        assert!(ck2.error.is_none(), "{:?}", ck2.error);
        let (versions, _) =
            format::list_named_versions_for_project(dir.path(), Some("sync-save.daw.json")).unwrap();
        assert_eq!(versions.len(), 1, "checkpoint retry must deduplicate");

        // Frontend saving again using live.expected_disk_hash() stays in sync.
        let mut fe2 = live.inspect().unwrap().project;
        fe2.project.bpm = 115.0;
        let fe2_rev = format::save_if_unchanged(
            &fe2,
            &song_path,
            live.expected_disk_hash().as_deref(),
        )
        .unwrap();
        assert_ne!(fe2_rev, fe_rev);

        drop(live);
    }

    #[cfg(unix)]
    #[test]
    fn remote_recording_without_an_armed_input_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("unarmed.sock");
        let mut project = Project::default_project();
        let track_id = project.add_track(daw_core::project::TrackType::Audio);
        let (live, rx) = LiveSession::start_headless(project, None, socket.clone()).unwrap();
        while rx.try_recv().is_ok() {}
        let commands = [
            Command::StartRecording { track_id: track_id.clone(), count_in_bars: 1 },
            Command::ScheduledStartRecording {
                edits: vec![Edit::Tempo { bpm: 144.0 }],
                track_id,
                target_device_frame: None,
                count_in_bars: 0,
            },
        ];
        for (i, command) in commands.into_iter().enumerate() {
            let reply = call(&socket, &Request {
                version: 1,
                operation_id: format!("unarmed-{i}"),
                expected_revision: Some(0),
                expected_document_generation: Some(1),
                command,
            }).unwrap();
            assert_eq!(reply.error.map(|e| e.code).as_deref(), Some("input_not_armed"));
        }
        assert!(rx.try_recv().is_err(), "the transport must not roll");
        assert_eq!(live.inspect().unwrap().revision, 0, "backing edits must not be applied");
        assert!(!live.recording().status().take_active);
    }

    #[cfg(unix)]
    #[test]
    fn start_recording_and_scheduled_start_rollback_on_sequencer_disconnect() {
        use daw_core::audio::input::{CaptureStream, InputChannels, RecordPhase};
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("rollback.sock");
        let mut project = Project::default_project();
        let guitar_id = project.add_track(daw_core::project::TrackType::Audio);
        let (live, rx) = LiveSession::start_headless(project, None, socket.clone()).unwrap();
        let (capture, _take_tx) = CaptureStream::synthetic(48_000, InputChannels::Mono(0));
        live.recording()
            .attach_synthetic_remote_for_test(capture.remote());
        live.recording().set_phase_for_test(RecordPhase::Armed);

        // Disconnect the sequencer channel to force send failure.
        drop(rx);

        let start_err = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "start-fail".into(),
                expected_revision: Some(0),
                expected_document_generation: Some(1),
                command: Command::StartRecording {
                    track_id: guitar_id.clone(),
                    count_in_bars: 1,
                },
            },
        )
        .unwrap();
        assert_eq!(
            start_err.error.as_ref().map(|e| e.code.as_str()),
            Some("sequencer_disconnected")
        );
        let st = live.recording().status();
        assert!(!st.take_active, "take_active must roll back on send error");
        assert_eq!(st.phase, RecordPhase::Armed, "phase must restore to Armed");
        assert!(!live.service.play_requested.load(Ordering::Acquire));

        let sched_err = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "sched-fail".into(),
                expected_revision: Some(0),
                expected_document_generation: Some(1),
                command: Command::ScheduledStartRecording {
                    edits: vec![Edit::Tempo { bpm: 144.0 }],
                    track_id: guitar_id,
                    target_device_frame: None,
                    count_in_bars: 0,
                },
            },
        )
        .unwrap();
        assert_eq!(
            sched_err.error.as_ref().map(|e| e.code.as_str()),
            Some("sequencer_disconnected")
        );
        let st2 = live.recording().status();
        assert!(!st2.take_active);
        assert_eq!(st2.phase, RecordPhase::Armed);
        assert!(!live.service.play_requested.load(Ordering::Acquire));
        assert_eq!(live.inspect().unwrap().revision, 0, "edits must not commit on send failure");
        assert_eq!(live.inspect().unwrap().project.project.bpm, 120.0);
        assert_eq!(live.undo_len(), 0);

        drop(capture);
        drop(live);
    }

    #[cfg(unix)]
    #[test]
    fn scheduled_start_maps_capture_epoch_to_output_audio_clock() {
        use daw_core::audio::input::{
            CaptureStream, InputChannels, RecordPhase, TRANSPORT_ROLLING, TRANSPORT_STOPPED,
        };
        use daw_core::audio::AudioEvent;
        use daw_core::sequencer::Sequencer;

        // Case A: output AudioClock::frame is far ahead of capture frames_consumed
        // (output=480_000, capture=144_000, delta=+12_000 -> rolls at 492_000, NOT immediately).
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("epoch-ahead.sock");
        let mut project = Project::default_project();
        let guitar_id = project.add_track(daw_core::project::TrackType::Audio);
        let (live, cmd_rx) = LiveSession::start_headless(project, None, socket.clone()).unwrap();
        let clock = live.audio_clock();
        clock.sample_rate.store(48_000, Ordering::Release);
        clock.quantum.store(128, Ordering::Relaxed); // horizon = frame + 736
        clock.frame.store(480_000, Ordering::Release);

        let (capture, _take_tx) = CaptureStream::synthetic(48_000, InputChannels::Mono(0));
        capture.shared.frames_consumed.store(144_000, Ordering::Release);
        live.recording()
            .attach_synthetic_remote_for_test(capture.remote());
        live.recording().set_phase_for_test(RecordPhase::Armed);

        let (audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let mut seq = Sequencer::new(cmd_rx, audio_tx);
        seq.audio_clock = Some(Arc::clone(&clock));
        let transport = Arc::clone(&seq.transport_state);
        let seq_handle = std::thread::spawn(move || seq.run());

        let resp = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "epoch-a".into(),
                expected_revision: Some(0),
                expected_document_generation: Some(1),
                command: Command::ScheduledStartRecording {
                    edits: vec![Edit::Tempo { bpm: 132.0 }],
                    track_id: guitar_id.clone(),
                    target_device_frame: Some(156_000),
                    count_in_bars: 0,
                },
            },
        )
        .unwrap();
        assert!(resp.error.is_none(), "{:?}", resp.error);

        // Must NOT fire immediately at output=480_000 (horizon=480_736 < 492_000).
        std::thread::sleep(Duration::from_millis(15));
        assert_eq!(transport.load(Ordering::Acquire), TRANSPORT_STOPPED);
        assert!(audio_rx.try_iter().next().is_none());

        // Still before target 492_000 (horizon = 491_999).
        clock.frame.store(491_263, Ordering::Release);
        std::thread::sleep(Duration::from_millis(15));
        assert_eq!(transport.load(Ordering::Acquire), TRANSPORT_STOPPED);
        assert!(audio_rx.try_iter().next().is_none());

        // Reaches target 492_000 (horizon = 492_000).
        clock.frame.store(491_264, Ordering::Release);
        let mut events = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_millis(300);
        let mut applied_ack = None;
        while std::time::Instant::now() < deadline {
            events.extend(audio_rx.try_iter());
            for ev in &events {
                if let AudioEvent::Applied { revision: 1, ack } = ev {
                    ack.store(1, Ordering::Release);
                    applied_ack = Some(Arc::clone(ack));
                }
            }
            if events.iter().any(|e| {
                matches!(
                    e,
                    AudioEvent::Scheduled(se)
                        if matches!(se.event, AudioEvent::PublishU8 { ref target, value }
                            if Arc::ptr_eq(target, &transport) && value == TRANSPORT_ROLLING)
                )
            }) && applied_ack.is_some()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        let roll_frames: Vec<u64> = events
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
        assert_eq!(roll_frames, vec![492_000]);
        assert!(applied_ack.is_some(), "ScheduledRecordStart must emit Applied ack");
        assert_eq!(live.service.ack.load(Ordering::Acquire), 1);

        let _ = live.service.tx.send(SequencerCommand::Quit);
        seq_handle.join().unwrap();
        drop(capture);
        drop(live);

        // Case B: capture frames_consumed is far ahead of output AudioClock::frame
        // (capture=480_000, output=144_000, delta=+12_000 -> rolls at 156_000, does NOT hang).
        let socket_b = dir.path().join("epoch-behind.sock");
        let mut project_b = Project::default_project();
        let guitar_b = project_b.add_track(daw_core::project::TrackType::Audio);
        let (live_b, cmd_rx_b) =
            LiveSession::start_headless(project_b, None, socket_b.clone()).unwrap();
        let clock_b = live_b.audio_clock();
        clock_b.sample_rate.store(48_000, Ordering::Release);
        clock_b.quantum.store(128, Ordering::Relaxed);
        clock_b.frame.store(144_000, Ordering::Release);

        let (capture_b, _take_tx_b) = CaptureStream::synthetic(48_000, InputChannels::Mono(0));
        capture_b.shared.frames_consumed.store(480_000, Ordering::Release);
        live_b
            .recording()
            .attach_synthetic_remote_for_test(capture_b.remote());
        live_b.recording().set_phase_for_test(RecordPhase::Armed);

        let resp_b = call(
            &socket_b,
            &Request {
                version: 1,
                operation_id: "epoch-b".into(),
                expected_revision: Some(0),
                expected_document_generation: Some(1),
                command: Command::ScheduledStartRecording {
                    edits: vec![Edit::Tempo { bpm: 128.0 }],
                    track_id: guitar_b,
                    target_device_frame: Some(492_000),
                    count_in_bars: 0,
                },
            },
        )
        .unwrap();
        assert!(resp_b.error.is_none(), "{:?}", resp_b.error);
        match cmd_rx_b.recv_timeout(Duration::from_millis(200)).unwrap() {
            SequencerCommand::ScheduledRecordStart {
                target_device_frame,
                ack,
                ..
            } => {
                assert_eq!(target_device_frame, Some(156_000));
                assert!(ack.is_some());
            }
            _ => panic!("expected ScheduledRecordStart"),
        }

        drop(capture_b);
        drop(live_b);
    }

    #[cfg(unix)]
    #[test]
    fn live_activity_and_clock_fields_populate_from_external_requests() {
        use daw_core::audio::input::{CaptureStream, InputChannels};

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("live-mcp.sock");
        let project = Project::default_project();
        let (live, _rx) = LiveSession::start_headless(project, None, socket.clone()).unwrap();
        assert_eq!(live.last_mcp_activity_ms(), 0);
        assert!(live.live_activity().is_empty());

        let (capture, _take_tx) = CaptureStream::synthetic(48_000, InputChannels::Mono(0));
        live.recording()
            .attach_synthetic_remote_for_test(capture.remote());

        let insp = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "live-insp-1".into(),
                expected_revision: None,
                expected_document_generation: None,
                command: Command::Inspect,
            },
        )
        .unwrap();
        assert!(insp.error.is_none());
        assert_eq!(insp.recording_phase.as_deref(), Some("armed"));
        assert!(insp.live_clock.is_some());
        assert!(live.last_mcp_activity_ms() > 0);

        let log_resp = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "live-log-1".into(),
                expected_revision: None,
                expected_document_generation: None,
                command: Command::LogLiveActivity {
                    kind: "CHAT".into(),
                    text: "make the drums half-time".into(),
                    detail: Some("jam_horizon_edit".into()),
                },
            },
        )
        .unwrap();
        assert!(log_resp.error.is_none());

        let edit_resp = call(
            &socket,
            &Request {
                version: 1,
                operation_id: "live-edit-1".into(),
                expected_revision: Some(insp.revision),
                expected_document_generation: insp.document_generation,
                command: Command::Batch {
                    label: "Half-time drums".into(),
                    edits: vec![Edit::Tempo { bpm: 110.0 }],
                },
            },
        )
        .unwrap();
        assert!(edit_resp.error.is_none());

        let entries = live.live_activity();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, "EDIT");
        assert_eq!(entries[0].text, "Half-time drums");
        assert_eq!(entries[1].kind, "CHAT");
        assert_eq!(entries[1].text, "make the drums half-time");

        live.clear_live_activity();
        assert!(live.live_activity().is_empty());
        drop(capture);
        drop(live);
    }
}
