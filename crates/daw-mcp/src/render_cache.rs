//! Bounded in-memory render & analysis caches keyed by project revision, range,
//! render settings, and referenced asset metadata.

use crate::analysis::AnalysisReport;
use daw_core::project::{format, Instrument, Project};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::SystemTime;

const RENDER_SAMPLE_RATE: u32 = 44_100;

const MAX_CACHE_ENTRIES: usize = 4;
/// Total interleaved samples kept across PCM cache entries (~192 MB of f32).
const MAX_CACHED_SAMPLES: usize = 48 * 1024 * 1024;
const MAX_ANALYSIS_ENTRIES: usize = 64;

#[derive(Clone, PartialEq, Eq, Debug)]
struct RenderCacheKey {
    project_hash: String,
    sf2_path: PathBuf,
    range: Option<(u32, u32)>,
    dry: bool,
    sample_rate: u32,
    asset_stamps: Vec<(PathBuf, Option<u64>, Option<SystemTime>)>,
}

impl RenderCacheKey {
    fn from_project(
        project: &Project,
        sf2_path: &Path,
        range: Option<(u32, u32)>,
        dry: bool,
        sample_rate: u32,
    ) -> anyhow::Result<Self> {
        let project_hash = format::project_revision(project)?;
        let asset_stamps = format::referenced_asset_paths(project, sf2_path)
            .into_iter()
            .map(|path| {
                let meta = std::fs::metadata(&path).ok();
                let len = meta.as_ref().map(|m| m.len());
                let mtime = meta.and_then(|m| m.modified().ok());
                (path, len, mtime)
            })
            .collect();
        Ok(Self {
            project_hash,
            sf2_path: sf2_path.to_path_buf(),
            range,
            dry,
            sample_rate,
            asset_stamps,
        })
    }
}

/// Active SFZ libraries reference external sample files outside the `.sfz`
/// metadata stamp, and CLAP plugins may be nondeterministic or hold external
/// presets/state. Bypass caching whenever an audible track uses either.
fn has_uncacheable_instruments(project: &Project) -> bool {
    project.tracks.iter().any(|t| {
        !t.muted
            && (matches!(t.instrument, Instrument::Sfz { .. } | Instrument::Clap(_))
                || !t.clap_fx.is_empty())
    })
}

type CacheStore = Mutex<VecDeque<(RenderCacheKey, Arc<(Vec<f32>, u32)>)>>;

fn cache() -> &'static CacheStore {
    static CACHE: OnceLock<CacheStore> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::new()))
}

/// Render `[start, end)` (or whole project if `range` is `None`), reusing a
/// cached unnormalized buffer when project revision, range, and assets match.
pub fn render_cached(
    project: &Project,
    sf2_path: &Path,
    range: Option<(u32, u32)>,
) -> anyhow::Result<Arc<(Vec<f32>, u32)>> {
    if has_uncacheable_instruments(project) {
        let _clap_guard = crate::render_budget::project_uses_clap(project)
            .then(|| crate::render_budget::global().lock_clap());
        return Ok(Arc::new(daw_core::audio::export::render_range_samples(
            project,
            sf2_path,
            false,
            range,
            &Default::default(),
        )?));
    }
    let key = RenderCacheKey::from_project(project, sf2_path, range, false, RENDER_SAMPLE_RATE)?;
    {
        let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard.iter().position(|(k, _)| k == &key) {
            let entry = guard.remove(pos).expect("position valid");
            let val = Arc::clone(&entry.1);
            guard.push_back(entry);
            return Ok(val);
        }
    }

    let rendered = daw_core::audio::export::render_range_samples(
        project,
        sf2_path,
        false,
        range,
        &Default::default(),
    )?;
    let arc = Arc::new(rendered);
    let size = arc.0.len();
    if size > MAX_CACHED_SAMPLES {
        return Ok(arc);
    }
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = guard.iter().position(|(k, _)| k == &key) {
        guard.remove(pos);
    }
    let mut total: usize = guard.iter().map(|(_, entry)| entry.0.len()).sum();
    while !guard.is_empty()
        && (guard.len() >= MAX_CACHE_ENTRIES || total + size > MAX_CACHED_SAMPLES)
    {
        if let Some((_, evicted)) = guard.pop_front() {
            total -= evicted.0.len();
        }
    }
    guard.push_back((key, Arc::clone(&arc)));
    Ok(arc)
}

// ── Meter-only AnalysisReport cache (single-flight, no WAV writes) ───────────

type AnalysisWaiter = Arc<(Mutex<Option<Result<Arc<AnalysisReport>, String>>>, Condvar)>;

enum AnalysisSlot {
    Ready(Arc<AnalysisReport>),
    Loading(AnalysisWaiter),
}

struct AnalysisCache {
    entries: Mutex<VecDeque<(RenderCacheKey, AnalysisSlot)>>,
}

impl AnalysisCache {
    fn new() -> Self {
        Self {
            entries: Mutex::new(VecDeque::new()),
        }
    }

    fn get_or_compute(
        &self,
        key: RenderCacheKey,
        compute: impl FnOnce() -> anyhow::Result<AnalysisReport>,
    ) -> anyhow::Result<Arc<AnalysisReport>> {
        let waiter = {
            let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = guard.iter().position(|(k, _)| k == &key) {
                match &guard[pos].1 {
                    AnalysisSlot::Ready(rep) => {
                        let rep = Arc::clone(rep);
                        let entry = guard.remove(pos).expect("position valid");
                        guard.push_back(entry);
                        return Ok(rep);
                    }
                    AnalysisSlot::Loading(waiter) => Some(Arc::clone(waiter)),
                }
            } else {
                let waiter: AnalysisWaiter = Arc::new((Mutex::new(None), Condvar::new()));
                guard.push_back((key.clone(), AnalysisSlot::Loading(Arc::clone(&waiter))));
                drop(guard);
                return self.run_inflight(key, waiter, compute);
            }
        };

        if let Some(waiter) = waiter {
            let (lock, cvar) = &*waiter;
            let mut result_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while result_guard.is_none() {
                result_guard = cvar.wait(result_guard).unwrap_or_else(|e| e.into_inner());
            }
            return match result_guard.as_ref().expect("waiter populated") {
                Ok(rep) => Ok(Arc::clone(rep)),
                Err(msg) => Err(anyhow::anyhow!("{msg}")),
            };
        }
        unreachable!()
    }

    fn run_inflight(
        &self,
        key: RenderCacheKey,
        waiter: AnalysisWaiter,
        compute: impl FnOnce() -> anyhow::Result<AnalysisReport>,
    ) -> anyhow::Result<Arc<AnalysisReport>> {
        struct InflightCleanup<'a> {
            cache: &'a AnalysisCache,
            key: RenderCacheKey,
            waiter: AnalysisWaiter,
            finished: bool,
        }
        impl Drop for InflightCleanup<'_> {
            fn drop(&mut self) {
                if !self.finished {
                    let mut guard = self.cache.entries.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(pos) = guard.iter().position(|(k, slot)| {
                        k == &self.key
                            && matches!(slot, AnalysisSlot::Loading(w) if Arc::ptr_eq(w, &self.waiter))
                    }) {
                        guard.remove(pos);
                    }
                    drop(guard);
                    let (lock, cvar) = &*self.waiter;
                    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if state.is_none() {
                        *state = Some(Err("analysis worker panicked".into()));
                    }
                    cvar.notify_all();
                }
            }
        }

        let mut cleanup = InflightCleanup {
            cache: self,
            key: key.clone(),
            waiter: Arc::clone(&waiter),
            finished: false,
        };

        let result = compute().map(Arc::new);
        {
            let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = guard.iter().position(|(k, slot)| {
                k == &key && matches!(slot, AnalysisSlot::Loading(w) if Arc::ptr_eq(w, &waiter))
            }) {
                guard.remove(pos);
            }
            if let Ok(ref rep) = result {
                while guard.len() >= MAX_ANALYSIS_ENTRIES {
                    if let Some(evict_pos) = guard
                        .iter()
                        .position(|(_, slot)| matches!(slot, AnalysisSlot::Ready(_)))
                    {
                        guard.remove(evict_pos);
                    } else {
                        break;
                    }
                }
                guard.push_back((key, AnalysisSlot::Ready(Arc::clone(rep))));
            }
        }
        {
            let (lock, cvar) = &*waiter;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            *state = Some(match &result {
                Ok(rep) => Ok(Arc::clone(rep)),
                Err(err) => Err(err.to_string()),
            });
            cvar.notify_all();
        }
        cleanup.finished = true;
        result
    }
}

fn analysis_cache() -> &'static AnalysisCache {
    static CACHE: OnceLock<AnalysisCache> = OnceLock::new();
    CACHE.get_or_init(AnalysisCache::new)
}

pub(crate) fn analyze_project_range(
    project: &Project,
    sf2_path: &Path,
    range: Option<(u32, u32)>,
) -> anyhow::Result<AnalysisReport> {
    let first_bar = range.map(|(start, _)| start).unwrap_or(0);
    let _clap_guard = crate::render_budget::project_uses_clap(project)
        .then(|| crate::render_budget::global().lock_clap());
    let mut analyzer = crate::analysis::ChunkedAnalyzer::new(
        RENDER_SAMPLE_RATE,
        project.project.bpm,
        project.project.time_signature,
        &project.tempo_changes,
        first_bar,
    );
    let sr = daw_core::audio::export::render_range_to_sink(
        project,
        sf2_path,
        range,
        &Default::default(),
        |chunk| {
            analyzer.push_interleaved(chunk);
            Ok(())
        },
    )?;
    anyhow::ensure!(sr == RENDER_SAMPLE_RATE, "unexpected render sample rate {sr}");
    Ok(analyzer.finish())
}

/// Compute (or reuse a cached) `AnalysisReport` for `[start, end)` without
/// creating any directories or writing any WAV files. Coalesces concurrent
/// identical misses and bypasses SFZ / CLAP plugins.
pub fn analyze_cached(
    project: &Project,
    sf2_path: &Path,
    range: Option<(u32, u32)>,
    dry: bool,
) -> anyhow::Result<Arc<AnalysisReport>> {
    if has_uncacheable_instruments(project) {
        return Ok(Arc::new(analyze_project_range(project, sf2_path, range)?));
    }
    let key = RenderCacheKey::from_project(project, sf2_path, range, dry, RENDER_SAMPLE_RATE)?;
    analysis_cache().get_or_compute(key, || analyze_project_range(project, sf2_path, range))
}

#[cfg(test)]
mod tests {
    use super::*;
    use daw_core::project::{ClapSlot, TrackType};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;

    fn silent_project() -> Project {
        let mut p = Project::default_project();
        p.tracks.clear();
        p.patterns.clear();
        p.arrangement.clear();
        p.add_track(TrackType::Audio);
        p
    }

    #[test]
    fn render_cache_hits_and_invalidates_on_project_change() {
        let mut p = silent_project();
        let sf2 = Path::new("/missing.sf2");

        let first = render_cached(&p, sf2, None).unwrap();
        let second = render_cached(&p, sf2, None).unwrap();
        assert!(Arc::ptr_eq(&first, &second), "expected cache hit for unchanged project");

        p.project.bpm = 135.0;
        let third = render_cached(&p, sf2, None).unwrap();
        assert!(!Arc::ptr_eq(&first, &third), "expected cache invalidation on BPM edit");
    }

    #[test]
    fn analysis_cache_invalidates_on_project_range_mute_settings_and_asset_changes() {
        let dir = std::env::temp_dir().join(format!(
            "daw_analysis_cache_{}",
            daw_io::session::operation_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let wav_path = dir.join("clip.wav");
        let write_tone = |amp: f32, frames: usize| {
            let mut w = hound::WavWriter::create(
                &wav_path,
                hound::WavSpec {
                    channels: 2,
                    sample_rate: RENDER_SAMPLE_RATE,
                    bits_per_sample: 32,
                    sample_format: hound::SampleFormat::Float,
                },
            )
            .unwrap();
            for i in 0..frames {
                let s = (i as f32 * 0.05).sin() * amp;
                w.write_sample(s).unwrap();
                w.write_sample(s).unwrap();
            }
            w.finalize().unwrap();
        };
        write_tone(0.25, RENDER_SAMPLE_RATE as usize * 4);

        let mut p = silent_project();
        p.tracks[0].instrument = Instrument::AudioFile {
            path: wav_path.to_string_lossy().into_owned(),
        };
        let sf2 = dir.join("unused.sf2");
        let cache = AnalysisCache::new();
        let runs = AtomicUsize::new(0);
        let run_for = |proj: &Project, range: Option<(u32, u32)>, dry: bool, sr: u32| {
            let key = RenderCacheKey::from_project(proj, &sf2, range, dry, sr).unwrap();
            cache
                .get_or_compute(key, || {
                    runs.fetch_add(1, Ordering::SeqCst);
                    analyze_project_range(proj, &sf2, range)
                })
                .unwrap()
        };

        let a = run_for(&p, Some((0, 1)), false, RENDER_SAMPLE_RATE);
        let a2 = run_for(&p, Some((0, 1)), false, RENDER_SAMPLE_RATE);
        assert!(Arc::ptr_eq(&a, &a2));
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // Range change invalidates.
        let b = run_for(&p, Some((0, 2)), false, RENDER_SAMPLE_RATE);
        assert!(!Arc::ptr_eq(&a, &b));
        assert_eq!(runs.load(Ordering::SeqCst), 2);

        // Settings change (dry / sample_rate) invalidates.
        let c = run_for(&p, Some((0, 1)), true, RENDER_SAMPLE_RATE);
        assert!(!Arc::ptr_eq(&a, &c));
        assert_eq!(runs.load(Ordering::SeqCst), 3);

        let d = run_for(&p, Some((0, 1)), false, 48_000);
        assert!(!Arc::ptr_eq(&a, &d));
        assert_eq!(runs.load(Ordering::SeqCst), 4);

        // Mute / solo change invalidates.
        let mut muted = p.clone();
        muted.tracks[0].muted = true;
        let e = run_for(&muted, Some((0, 1)), false, RENDER_SAMPLE_RATE);
        assert!(!Arc::ptr_eq(&a, &e));
        assert_eq!(runs.load(Ordering::SeqCst), 5);

        // Project edit invalidates.
        let mut faster = p.clone();
        faster.project.bpm = 140.0;
        let f = run_for(&faster, Some((0, 1)), false, RENDER_SAMPLE_RATE);
        assert!(!Arc::ptr_eq(&a, &f));
        assert_eq!(runs.load(Ordering::SeqCst), 6);

        // Asset file change (different size) invalidates.
        write_tone(0.5, RENDER_SAMPLE_RATE as usize * 5);
        let g = run_for(&p, Some((0, 1)), false, RENDER_SAMPLE_RATE);
        assert!(!Arc::ptr_eq(&a, &g));
        assert_eq!(runs.load(Ordering::SeqCst), 7);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn analysis_cache_coalesces_concurrent_misses() {
        let p = silent_project();
        let sf2 = Path::new("/missing.sf2");
        let key = RenderCacheKey::from_project(&p, sf2, Some((0, 1)), false, RENDER_SAMPLE_RATE).unwrap();
        let cache = Arc::new(AnalysisCache::new());
        let runs = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(3));

        let mut handles = Vec::new();
        for _ in 0..3 {
            let cache = Arc::clone(&cache);
            let key = key.clone();
            let runs = Arc::clone(&runs);
            let barrier = Arc::clone(&barrier);
            let p = p.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                cache
                    .get_or_compute(key, || {
                        runs.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(40));
                        analyze_project_range(&p, Path::new("/missing.sf2"), Some((0, 1)))
                    })
                    .unwrap()
            }));
        }
        let reports: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(runs.load(Ordering::SeqCst), 1, "concurrent misses must coalesce into one render");
        assert!(Arc::ptr_eq(&reports[0], &reports[1]));
        assert!(Arc::ptr_eq(&reports[1], &reports[2]));
    }

    #[test]
    fn uncacheable_instruments_bypass_sfz_and_clap_when_active() {
        let mut p = silent_project();
        assert!(!has_uncacheable_instruments(&p));
        p.tracks[0].instrument = Instrument::Sfz {
            path: "kit.sfz".into(),
        };
        assert!(has_uncacheable_instruments(&p));
        p.tracks[0].muted = true;
        assert!(!has_uncacheable_instruments(&p));

        p.tracks[0].muted = false;
        p.tracks[0].instrument = Instrument::Clap(ClapSlot {
            uid: "c1".into(),
            path: "/plugins/surge.clap".into(),
            id: "org.surge-synth-team.surge-xt".into(),
            params: Default::default(),
            state: None,
        });
        assert!(has_uncacheable_instruments(&p));
    }
}
