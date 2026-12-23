//! Shared admission and worker/memory budget coordinator across all MCP render
//! and analysis paths (`jobs`, `blocking_result`, `mix_analysis`, `track_review`,
//! and `render_cache`).
//!
//! Deadlock prevention invariant:
//! - Callers acquire their top-level slot (`try_acquire_bg_job` or
//!   `try_acquire_sync`) once on entry.
//! - Nested fan-out pools (`mix_analysis`, `track_review`) only ever request
//!   *additional* permits via the non-blocking `try_acquire_extra_workers`,
//!   falling back gracefully to `1` worker (the caller's own thread) when no
//!   extra permits are free. No caller ever blocks waiting for child permits
//!   while holding a parent permit.
//! - Every `BudgetPermit` releases its workers, slots, and bytes on `Drop`
//!   (including panics and cancellations).

use daw_core::project::{Instrument, Project};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

/// Default working-memory budget across concurrent render/analysis workers.
pub const DEFAULT_MAX_BYTES: usize = 256 * 1024 * 1024;
/// Baseline mixer/synth working-set estimate per active worker (8 MiB).
pub const BASELINE_WORKER_BYTES: usize = 8 * 1024 * 1024;
/// Maximum concurrent background listening jobs (preserves existing 2-job cap).
pub const DEFAULT_MAX_BG_JOBS: usize = 2;
/// Maximum concurrent synchronous analysis/render MCP calls.
pub const DEFAULT_MAX_SYNC_OPS: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotKind {
    BackgroundJob,
    SyncOp,
    ExtraWorkers,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BudgetSnapshot {
    pub active_workers: usize,
    pub active_bytes: usize,
    pub active_bg_jobs: usize,
    pub active_sync_ops: usize,
    pub max_workers: usize,
    pub max_bytes: usize,
    pub max_bg_jobs: usize,
    pub max_sync_ops: usize,
}

struct BudgetState {
    active_workers: usize,
    active_bytes: usize,
    active_bg_jobs: usize,
    active_sync_ops: usize,
}

pub struct RenderBudget {
    max_workers: usize,
    max_bytes: usize,
    max_bg_jobs: usize,
    max_sync_ops: usize,
    state: Mutex<BudgetState>,
    clap_lock: Mutex<()>,
}

pub struct BudgetPermit {
    budget: Arc<RenderBudget>,
    kind: SlotKind,
    workers: usize,
    bytes: usize,
}

impl BudgetPermit {
    /// Number of worker permits held by this guard.
    pub fn workers(&self) -> usize {
        self.workers
    }

    /// Estimated working bytes reserved by this guard.
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

impl Drop for BudgetPermit {
    fn drop(&mut self) {
        let mut st = self.budget.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_workers = st.active_workers.saturating_sub(self.workers);
        st.active_bytes = st.active_bytes.saturating_sub(self.bytes);
        match self.kind {
            SlotKind::BackgroundJob => {
                st.active_bg_jobs = st.active_bg_jobs.saturating_sub(1);
            }
            SlotKind::SyncOp => {
                st.active_sync_ops = st.active_sync_ops.saturating_sub(1);
            }
            SlotKind::ExtraWorkers => {}
        }
    }
}

impl RenderBudget {
    pub fn new(
        max_workers: usize,
        max_bytes: usize,
        max_bg_jobs: usize,
        max_sync_ops: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            max_workers: max_workers.max(1),
            max_bytes: max_bytes.max(BASELINE_WORKER_BYTES),
            max_bg_jobs: max_bg_jobs.max(1),
            max_sync_ops: max_sync_ops.max(1),
            state: Mutex::new(BudgetState {
                active_workers: 0,
                active_bytes: 0,
                active_bg_jobs: 0,
                active_sync_ops: 0,
            }),
            clap_lock: Mutex::new(()),
        })
    }

    pub fn snapshot(&self) -> BudgetSnapshot {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        BudgetSnapshot {
            active_workers: st.active_workers,
            active_bytes: st.active_bytes,
            active_bg_jobs: st.active_bg_jobs,
            active_sync_ops: st.active_sync_ops,
            max_workers: self.max_workers,
            max_bytes: self.max_bytes,
            max_bg_jobs: self.max_bg_jobs,
            max_sync_ops: self.max_sync_ops,
        }
    }

    /// Acquire one background listening job slot (max 2) plus 1 worker and its
    /// estimated working bytes. Fails immediately when the queue or budget is full.
    pub fn try_acquire_bg_job(
        self: &Arc<Self>,
        estimated_bytes: usize,
    ) -> Result<BudgetPermit, String> {
        let bytes = estimated_bytes.max(BASELINE_WORKER_BYTES);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.active_bg_jobs >= self.max_bg_jobs {
            return Err("render queue busy: at most two jobs may run".into());
        }
        if st.active_workers >= self.max_workers {
            return Err("render queue busy: worker budget exhausted; retry when a render finishes".into());
        }
        if st.active_workers > 0 && st.active_bytes.saturating_add(bytes) > self.max_bytes {
            return Err("render queue busy: memory budget exhausted; retry when a render finishes".into());
        }
        st.active_bg_jobs += 1;
        st.active_workers += 1;
        st.active_bytes = st.active_bytes.saturating_add(bytes);
        Ok(BudgetPermit {
            budget: Arc::clone(self),
            kind: SlotKind::BackgroundJob,
            workers: 1,
            bytes,
        })
    }

    /// Acquire one synchronous MCP render/analysis slot plus 1 worker and its
    /// estimated working bytes. Fails immediately when busy.
    pub fn try_acquire_sync(
        self: &Arc<Self>,
        estimated_bytes: usize,
    ) -> Result<BudgetPermit, String> {
        let bytes = estimated_bytes.max(BASELINE_WORKER_BYTES);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.active_sync_ops >= self.max_sync_ops {
            return Err("analysis busy: retry when a current job completes".into());
        }
        if st.active_workers >= self.max_workers {
            return Err("analysis busy: worker budget exhausted; retry when a current job completes".into());
        }
        if st.active_workers > 0 && st.active_bytes.saturating_add(bytes) > self.max_bytes {
            return Err("analysis busy: memory budget exhausted; retry when a current job completes".into());
        }
        st.active_sync_ops += 1;
        st.active_workers += 1;
        st.active_bytes = st.active_bytes.saturating_add(bytes);
        Ok(BudgetPermit {
            budget: Arc::clone(self),
            kind: SlotKind::SyncOp,
            workers: 1,
            bytes,
        })
    }

    /// Non-blocking acquisition of up to `desired_extra` additional worker
    /// permits for a child fan-out pool (e.g. per-track solo rendering).
    /// Returns a permit holding `0..=desired_extra` workers; never blocks and
    /// never fails, so callers always make forward progress on their own thread.
    pub fn try_acquire_extra_workers(
        self: &Arc<Self>,
        desired_extra: usize,
        bytes_per_worker: usize,
    ) -> BudgetPermit {
        if desired_extra == 0 {
            return BudgetPermit {
                budget: Arc::clone(self),
                kind: SlotKind::ExtraWorkers,
                workers: 0,
                bytes: 0,
            };
        }
        let unit = bytes_per_worker.max(BASELINE_WORKER_BYTES);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let free_workers = self.max_workers.saturating_sub(st.active_workers);
        let free_bytes = self.max_bytes.saturating_sub(st.active_bytes);
        let by_bytes = free_bytes / unit;
        let granted = desired_extra.min(free_workers).min(by_bytes);
        let reserved_bytes = granted.saturating_mul(unit);
        st.active_workers += granted;
        st.active_bytes = st.active_bytes.saturating_add(reserved_bytes);
        BudgetPermit {
            budget: Arc::clone(self),
            kind: SlotKind::ExtraWorkers,
            workers: granted,
            bytes: reserved_bytes,
        }
    }

    /// Serialize CLAP plugin rendering across all workers so external native
    /// plugin instances are never driven concurrently from multiple threads.
    pub fn lock_clap(&self) -> MutexGuard<'_, ()> {
        self.clap_lock.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Process-wide shared admission coordinator.
pub fn global() -> &'static Arc<RenderBudget> {
    static BUDGET: OnceLock<Arc<RenderBudget>> = OnceLock::new();
    BUDGET.get_or_init(|| {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        // Allow at least 4 workers so 2 background jobs + 2 sync ops can coexist
        // while keeping total nested fan-out bounded to at most 8 workers.
        let max_workers = cpus.clamp(4, 8);
        RenderBudget::new(
            max_workers,
            DEFAULT_MAX_BYTES,
            DEFAULT_MAX_BG_JOBS,
            DEFAULT_MAX_SYNC_OPS,
        )
    })
}

/// True when any unmuted track in `project` hosts a CLAP instrument or FX.
pub fn project_uses_clap(project: &Project) -> bool {
    project.tracks.iter().any(|t| {
        !t.muted && (matches!(t.instrument, Instrument::Clap(_)) || !t.clap_fx.is_empty())
    })
}

/// Estimate peak working bytes for rendering `project` over `range`.
/// `streaming` reflects whether PCM is streamed to disk/analysis (true) or
/// collected into an in-memory stereo f32 vector (false).
pub fn estimate_render_bytes(
    project: &Project,
    range: Option<(u32, u32)>,
    streaming: bool,
) -> usize {
    if streaming {
        return BASELINE_WORKER_BYTES;
    }
    let bpm = project.project.bpm.max(1.0);
    let ts = project.project.time_signature;
    let bars = match range {
        Some((s, e)) => e.saturating_sub(s).max(1),
        None => project.song_bars().max(1),
    };
    let bar_sec = daw_core::musical_time::seconds_per_bar_for(bpm, ts);
    let frames = (bar_sec * f64::from(bars) * 44_100.0).ceil() as usize;
    let pcm_bytes = frames.saturating_mul(2 * std::mem::size_of::<f32>());
    BASELINE_WORKER_BYTES.saturating_add(pcm_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_bounds_bg_jobs_sync_ops_and_extra_workers_without_deadlock_or_leaks() {
        let budget = RenderBudget::new(4, 64 * 1024 * 1024, 2, 2);

        // 2 concurrent background jobs succeed; a 3rd is refused without taking a slot.
        let j1 = budget.try_acquire_bg_job(BASELINE_WORKER_BYTES).unwrap();
        let j2 = budget.try_acquire_bg_job(BASELINE_WORKER_BYTES).unwrap();
        let err = budget.try_acquire_bg_job(BASELINE_WORKER_BYTES).err().unwrap();
        assert!(err.contains("render queue busy"), "{err}");

        // Concurrent sync check_tracks still gets a top-level slot + remaining spare worker.
        let s1 = budget.try_acquire_sync(BASELINE_WORKER_BYTES).unwrap();
        let extra = budget.try_acquire_extra_workers(8, BASELINE_WORKER_BYTES);
        // 4 total - 2 bg - 1 sync = 1 spare worker granted, never > max_workers!
        assert_eq!(extra.workers(), 1);
        let snap = budget.snapshot();
        assert_eq!(snap.active_workers, 4);
        assert_eq!(snap.active_bg_jobs, 2);
        assert_eq!(snap.active_sync_ops, 1);

        // While all 4 workers are held, a second sync op gets a clean busy error.
        let busy = budget.try_acquire_sync(BASELINE_WORKER_BYTES).err().unwrap();
        assert!(busy.contains("analysis busy"), "{busy}");

        // Panic unwind releases permits cleanly with zero leaks.
        let budget_panic = Arc::clone(&budget);
        drop(extra);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _held = budget_panic.try_acquire_extra_workers(1, BASELINE_WORKER_BYTES);
            panic!("simulated worker panic");
        }));

        drop(s1);
        drop(j2);
        drop(j1);
        let final_snap = budget.snapshot();
        assert_eq!(final_snap.active_workers, 0);
        assert_eq!(final_snap.active_bytes, 0);
        assert_eq!(final_snap.active_bg_jobs, 0);
        assert_eq!(final_snap.active_sync_ops, 0);
    }

    #[test]
    fn memory_budget_rejects_second_oversized_worker_while_allowing_first() {
        let budget = RenderBudget::new(4, 32 * 1024 * 1024, 2, 2);
        // First request exceeding max_bytes is still allowed when idle (forward progress).
        let big = budget.try_acquire_sync(40 * 1024 * 1024).unwrap();
        // Second concurrent request is rejected by memory budget.
        let err = budget.try_acquire_bg_job(BASELINE_WORKER_BYTES).err().unwrap();
        assert!(err.contains("memory budget"), "{err}");
        // Extra workers gracefully return 0 instead of blocking.
        let extra = budget.try_acquire_extra_workers(3, BASELINE_WORKER_BYTES);
        assert_eq!(extra.workers(), 0);
        drop(extra);
        drop(big);
        assert_eq!(budget.snapshot().active_bytes, 0);
    }
}
