//! Bounded in-memory render cache keyed by project revision, range, and asset metadata.

use daw_core::project::{format, Project};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

const MAX_CACHE_ENTRIES: usize = 4;
/// Total interleaved samples kept across entries (~192 MB of f32).
const MAX_CACHED_SAMPLES: usize = 48 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
struct RenderCacheKey {
    project_hash: String,
    sf2_path: PathBuf,
    range: Option<(u32, u32)>,
    asset_stamps: Vec<(PathBuf, Option<u64>, Option<SystemTime>)>,
}

impl RenderCacheKey {
    fn from_project(project: &Project, sf2_path: &Path, range: Option<(u32, u32)>) -> anyhow::Result<Self> {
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
            asset_stamps,
        })
    }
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
    // The key stamps only the `.sfz` file, not the samples it loads, so an
    // edited SFZ library could be served stale: render those fresh.
    let uses_sfz = project.tracks.iter().any(|t| matches!(t.instrument, daw_core::project::Instrument::Sfz { .. }));
    if uses_sfz {
        return Ok(Arc::new(daw_core::audio::export::render_range_samples(
            project, sf2_path, false, range, &Default::default(),
        )?));
    }
    let key = RenderCacheKey::from_project(project, sf2_path, range)?;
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
    while !guard.is_empty() && (guard.len() >= MAX_CACHE_ENTRIES || total + size > MAX_CACHED_SAMPLES) {
        if let Some((_, evicted)) = guard.pop_front() {
            total -= evicted.0.len();
        }
    }
    guard.push_back((key, Arc::clone(&arc)));
    Ok(arc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use daw_core::project::TrackType;

    #[test]
    fn render_cache_hits_and_invalidates_on_project_change() {
        let mut p = Project::default_project();
        p.tracks.clear();
        p.patterns.clear();
        p.arrangement.clear();
        p.add_track(TrackType::Audio);
        let sf2 = Path::new("/missing.sf2");

        let first = render_cached(&p, sf2, None).unwrap();
        let second = render_cached(&p, sf2, None).unwrap();
        assert!(Arc::ptr_eq(&first, &second), "expected cache hit for unchanged project");

        p.project.bpm = 135.0;
        let third = render_cached(&p, sf2, None).unwrap();
        assert!(!Arc::ptr_eq(&first, &third), "expected cache invalidation on BPM edit");
    }
}
