use crate::project::{Instrument, Project};
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub type Revision = String;
static TEMP_ID: AtomicU64 = AtomicU64::new(0);
/// Fixed-size read buffer reused across files when streaming asset hashes.
pub const ASSET_HASH_BUF_BYTES: usize = 64 * 1024;

pub fn digest(bytes: &[u8]) -> Revision {
    format!("{:x}", Sha256::digest(bytes))
}

fn hash_file_streaming(path: &Path, buf: &mut [u8]) -> Result<Revision> {
    use std::io::Read;
    let mut file = File::open(path).with_context(|| format!("asset {}", path.display()))?;
    let mut hasher = Sha256::new();
    loop {
        let n = file
            .read(buf)
            .with_context(|| format!("asset {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}
pub fn project_revision(project: &Project) -> Result<Revision> {
    Ok(digest(&serde_json::to_vec(project)?))
}
pub fn revision(path: &Path) -> Result<Option<Revision>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(digest(&bytes))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
pub fn absolute(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    if path.exists() {
        return Ok(path.canonicalize()?);
    }
    let parent = path
        .parent()
        .context("project needs a parent directory")?
        .canonicalize()?;
    Ok(parent.join(path.file_name().context("project needs a file name")?))
}
pub fn load_versioned(path: &Path) -> Result<(Project, Revision)> {
    let bytes = std::fs::read(path)?;
    let project: Project = serde_json::from_slice(&bytes)?;
    project.validate()?;
    Ok((project, digest(&bytes)))
}
pub fn load(path: impl AsRef<Path>) -> Result<Project> {
    Ok(load_versioned(path.as_ref())?.0)
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = sibling(
        path,
        &format!(
            ".{}.{}.tmp",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ),
    );
    let result = (|| {
        let mut f = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        File::open(path.parent().unwrap_or(Path::new(".")))?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}
/// Compare-and-swap under a cross-process advisory lock. The sidecar stays in
/// place so every writer locks the same inode, even after crashes and renames.
pub fn save_if_unchanged(
    project: &Project,
    path: &Path,
    expected: Option<&str>,
) -> Result<Revision> {
    project.validate()?;
    let path = absolute(path)?;
    let bytes = serde_json::to_vec_pretty(project)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(sibling(&path, ".lock"))?;
    lock.lock()?;
    let current = revision(&path)?;
    ensure!(
        current.as_deref() == expected,
        "save conflict: {} changed externally; local changes retained",
        path.display()
    );
    if current.is_some() {
        atomic_write(&sibling(&path, ".bak"), &std::fs::read(&path)?)?;
    }
    atomic_write(&path, &bytes)?;
    Ok(digest(&bytes))
}
/// Explicit overwrite helper for noninteractive callers. Interactive editors
/// must retain their loaded revision and use save_if_unchanged.
pub fn save(project: &Project, path: impl AsRef<Path>) -> Result<()> {
    let path = path.as_ref();
    let expected = revision(path)?;
    save_if_unchanged(project, path, expected.as_deref())?;
    Ok(())
}

pub fn resolve_asset_path(value: &str, base: &Path, legacy_root: &Path) -> PathBuf {
    if value.is_empty() || Path::new(value).is_absolute() {
        return value.into();
    }
    // Beside the song, then in the folders above it, so songs can share one
    // `assets` folder; then where the app keeps its own.
    base.ancestors()
        .chain([legacy_root])
        .map(|folder| folder.join(value))
        .find(|path| path.exists())
        .unwrap_or_else(|| base.join(value))
}

/// Paths referenced by a runtime project, after asset resolution.
pub fn referenced_asset_paths(project: &Project, default_sf2: &Path) -> std::collections::BTreeSet<PathBuf> {
    let mut paths = std::collections::BTreeSet::new();
    for track in &project.tracks {
        match &track.instrument {
            Instrument::Soundfont { soundfont, .. } => {
                paths.insert(
                    soundfont
                        .as_ref()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| default_sf2.into()),
                );
            }
            Instrument::AudioFile { path } if !path.is_empty() => {
                paths.insert(PathBuf::from(path));
            }
            Instrument::Sampler { pads } => {
                paths.extend(pads.iter().map(|p| PathBuf::from(&p.path)));
                paths.extend(pads.iter().flat_map(|p| p.variants.iter().map(|v| PathBuf::from(&v.path))));
            }
            Instrument::Clap(plugin) => {
                paths.insert(PathBuf::from(&plugin.path));
            }
            Instrument::Sfz { path } if !path.is_empty() => {
                paths.insert(PathBuf::from(path));
            }
            _ => {}
        }
        paths.extend(track.clap_fx.iter().map(|p| PathBuf::from(&p.path)));
    }
    paths.extend(project.audio_clips.iter().map(|c| PathBuf::from(&c.path)));
    paths
}

/// Hash the actual runtime assets used by a render (paths should be resolved),
/// streaming each file through a reusable fixed-size buffer so large SoundFonts
/// never spike peak RSS.
pub fn asset_fingerprints(
    project: &Project,
    default_sf2: &Path,
) -> Result<std::collections::BTreeMap<String, String>> {
    let mut buf = vec![0u8; ASSET_HASH_BUF_BYTES];
    let mut out = std::collections::BTreeMap::new();
    for path in referenced_asset_paths(project, default_sf2) {
        let hash = hash_file_streaming(&path, &mut buf)?;
        out.insert(path.display().to_string(), hash);
    }
    Ok(out)
}

/// A track whose sounds are not on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingSounds {
    pub track_id: String,
    pub track: String,
    /// File names, for the musician to look for.
    pub files: Vec<String>,
}

/// Tracks of a runtime project (paths resolved) that name files which do not exist.
/// A frozen track plays its render, so it needs nothing else.
pub fn missing_sounds(project: &Project) -> Vec<MissingSounds> {
    let clips = |track: &str| -> Vec<&String> {
        project.audio_clips.iter().filter(|clip| clip.track == track).map(|clip| &clip.path).collect()
    };
    project
        .tracks
        .iter()
        .filter(|track| track.freeze.as_ref().is_none_or(|freeze| !Path::new(&freeze.audio_path).exists()))
        .filter_map(|track| {
            let mut paths = match &track.instrument {
                Instrument::Soundfont { soundfont: Some(path), .. } | Instrument::AudioFile { path } | Instrument::Sfz { path } => vec![path],
                Instrument::Sampler { pads } => {
                    pads.iter().flat_map(|pad| std::iter::once(&pad.path).chain(pad.variants.iter().map(|v| &v.path))).collect()
                }
                Instrument::Clap(slot) => vec![&slot.path],
                Instrument::Soundfont { soundfont: None, .. } => vec![],
            };
            paths.extend(track.clap_fx.iter().map(|slot| &slot.path));
            paths.extend(clips(&track.id));
            let mut files: Vec<String> = Vec::new();
            for path in paths.into_iter().map(Path::new).filter(|path| !path.as_os_str().is_empty() && !path.exists()) {
                let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned();
                if !files.contains(&name) {
                    files.push(name);
                }
            }
            (!files.is_empty()).then(|| MissingSounds { track_id: track.id.clone(), track: track.name.clone(), files })
        })
        .collect()
}

/// One line that says which tracks cannot find their sounds.
pub fn missing_sounds_summary(missing: &[MissingSounds]) -> Option<String> {
    const NAMED: usize = 4;
    match missing {
        [] => None,
        [one] => Some(format!("{} can't find its sound: {}", one.track, one.files.join(", "))),
        many => {
            let named: Vec<&str> = many.iter().take(NAMED).map(|m| m.track.as_str()).collect();
            let rest = many.len().saturating_sub(NAMED);
            let more = if rest > 0 { format!(" and {rest} more") } else { String::new() };
            Some(format!("{} tracks can't find their sounds: {}{more}", many.len(), named.join(", ")))
        }
    }
}

/// Resolve resource paths on a runtime clone, never rewriting the saved file.
/// Repository-relative legacy assets are a fallback only when project-local
/// resolution fails. This keeps older example projects working.
pub fn resolve_assets(project: &Project, base: &Path, legacy_root: &Path) -> Project {
    let mut p = project.clone();
    let resolve = |value: &mut String| {
        *value = resolve_asset_path(value, base, legacy_root)
            .to_string_lossy()
            .into_owned();
    };
    let resolve_plugin = |value: &mut String| {
        resolve(value);
        if !Path::new(value.as_str()).exists() {
            if let Some(path) = crate::audio::clap::installed_copy(Path::new(value.as_str())) {
                *value = path.to_string_lossy().into_owned();
            }
        }
    };
    for t in &mut p.tracks {
        match &mut t.instrument {
            Instrument::Soundfont {
                soundfont: Some(path),
                ..
            } => resolve(path),
            Instrument::AudioFile { path } => resolve(path),
            Instrument::Sampler { pads } => {
                for pad in pads {
                    resolve(&mut pad.path);
                    for variant in &mut pad.variants { resolve(&mut variant.path); }
                }
            }
            Instrument::Clap(c) => resolve_plugin(&mut c.path),
            Instrument::Sfz { path } => resolve(path),
            _ => {}
        }
        for c in &mut t.clap_fx {
            resolve_plugin(&mut c.path);
        }
        if let Some(freeze) = &mut t.freeze {
            resolve(&mut freeze.audio_path);
        }
    }
    for c in &mut p.audio_clips {
        resolve(&mut c.path);
    }
    if let Some(path) = &mut p.nam_capture {
        resolve(path);
    }
    p
}

// ── H6 · Durable Named Versions ──────────────────────────────────────────────

pub const NAMED_VERSION_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NamedVersionAssetRef {
    /// Path string exactly as stored inside `project.json`.
    pub stored_path: String,
    /// Path relative to the project base directory when inside it (for Save As / relocation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relative_path: Option<String>,
    /// SHA-256 content digest at version-save time (streamed, 64 KiB buffer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub exists_at_save: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NamedVersionManifest {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_range: Option<[u32; 2]>,
    pub project_hash: String,
    pub created_epoch_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_project_file: Option<String>,
    #[serde(default)]
    pub assets: Vec<NamedVersionAssetRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NamedVersionSummary {
    pub manifest: NamedVersionManifest,
    pub parent_missing: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct LoadedNamedVersion {
    pub manifest: NamedVersionManifest,
    pub project: Project,
    pub parent_missing: bool,
    pub missing_assets: Vec<String>,
    pub changed_assets: Vec<String>,
    pub warnings: Vec<String>,
}

fn validate_version_id(id: &str) -> Result<()> {
    ensure!(!id.is_empty() && id.len() <= 64, "version id must be 1..=64 chars");
    ensure!(
        !id.starts_with('.'),
        "version id '{id}' must not start with '.'"
    );
    ensure!(
        id.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "version id '{id}' may only contain ASCII letters, digits, '-' or '_'"
    );
    Ok(())
}

fn collect_stored_asset_strings(project: &Project) -> Vec<String> {
    let mut paths = std::collections::BTreeSet::new();
    let mut push = |p: &str| {
        if !p.trim().is_empty() {
            paths.insert(p.to_string());
        }
    };
    for t in &project.tracks {
        match &t.instrument {
            Instrument::Soundfont {
                soundfont: Some(path),
                ..
            } => push(path),
            Instrument::AudioFile { path } | Instrument::Sfz { path } => push(path),
            Instrument::Sampler { pads } => {
                for pad in pads {
                    push(&pad.path);
                    for v in &pad.variants {
                        push(&v.path);
                    }
                }
            }
            Instrument::Clap(c) => push(&c.path),
            Instrument::Soundfont {
                soundfont: None, ..
            } => {}
        }
        for c in &t.clap_fx {
            push(&c.path);
        }
    }
    for c in &project.audio_clips {
        push(&c.path);
    }
    if let Some(path) = &project.nam_capture {
        push(path);
    }
    paths.into_iter().collect()
}

fn compute_relative_hint(stored: &str, resolved: &Path, base_dir: &Path) -> Option<String> {
    let stored_p = Path::new(stored);
    if stored_p.is_relative() {
        return Some(stored.to_string());
    }
    if let (Ok(abs_base), Ok(abs_res)) = (
        std::fs::canonicalize(base_dir).or_else(|_| std::path::absolute(base_dir)),
        std::fs::canonicalize(resolved).or_else(|_| std::path::absolute(resolved)),
    ) {
        if let Ok(rel) = abs_res.strip_prefix(&abs_base) {
            return Some(rel.to_string_lossy().into_owned());
        }
    }
    None
}

fn write_and_sync(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new().create_new(true).write(true).open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

/// Directory storing durable named versions alongside a project: `<base_dir>/versions`.
pub fn versions_dir(base_dir: &Path) -> PathBuf {
    base_dir.join("versions")
}

/// H6 · Persist a durable named version under `<base_dir>/versions/<id>/`.
/// Publishes the version directory atomically only after `project.json` and
/// `manifest.json` have been written and `sync_all()`ed in a `.tmp-*` staging
/// directory. Any error cleans up the staging directory so interrupted writes
/// never expose a half-published version.
#[allow(clippy::too_many_arguments)]
pub fn save_named_version(
    base_dir: &Path,
    legacy_root: &Path,
    project: &Project,
    id: &str,
    name: &str,
    notes: &str,
    parent_id: Option<&str>,
    source_range: Option<[u32; 2]>,
    source_project_file: Option<&str>,
) -> Result<NamedVersionManifest> {
    validate_version_id(id)?;
    ensure!(!name.trim().is_empty(), "version name must not be empty");
    if let Some(pid) = parent_id {
        validate_version_id(pid)?;
    }
    if let Some([s, e]) = source_range {
        ensure!(s < e, "source_range requires start_bar < end_bar (got {s}..{e})");
    }
    project.validate()?;

    let root = versions_dir(base_dir);
    if let Some(pid) = parent_id {
        if let Ok(bytes) = std::fs::read(root.join(pid).join("manifest.json")) {
            let parent: NamedVersionManifest = serde_json::from_slice(&bytes)
                .with_context(|| format!("corrupt manifest for version '{pid}'"))?;
            ensure_version_belongs(&parent, source_project_file)?;
        }
    }
    std::fs::create_dir_all(&root)?;
    let final_dir = root.join(id);
    ensure!(
        !final_dir.exists(),
        "named version '{id}' already exists in {}",
        root.display()
    );

    let project_hash = project_revision(project)?;
    let mut buf = vec![0u8; ASSET_HASH_BUF_BYTES];
    let mut assets = Vec::new();
    for stored in collect_stored_asset_strings(project) {
        let resolved = resolve_asset_path(&stored, base_dir, legacy_root);
        let relative_path = compute_relative_hint(&stored, &resolved, base_dir);
        let (exists_at_save, sha256) = if resolved.is_file() {
            match hash_file_streaming(&resolved, &mut buf) {
                Ok(h) => (true, Some(h)),
                Err(_) => (true, None),
            }
        } else {
            (false, None)
        };
        assets.push(NamedVersionAssetRef {
            stored_path: stored,
            relative_path,
            sha256,
            exists_at_save,
        });
    }

    let created_epoch_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let manifest = NamedVersionManifest {
        schema_version: NAMED_VERSION_SCHEMA_VERSION,
        id: id.to_string(),
        name: name.trim().to_string(),
        notes: notes.to_string(),
        parent_id: parent_id.map(str::to_string),
        source_range,
        project_hash,
        created_epoch_ms,
        source_project_file: source_project_file.map(str::to_string),
        assets,
    };

    let proj_bytes = serde_json::to_vec_pretty(project)?;
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;

    let stage_dir = root.join(format!(
        ".tmp-{id}-{}-{}",
        std::process::id(),
        TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let publish = (|| -> Result<()> {
        std::fs::create_dir(&stage_dir)?;
        write_and_sync(&stage_dir.join("project.json"), &proj_bytes)?;
        write_and_sync(&stage_dir.join("manifest.json"), &manifest_bytes)?;
        File::open(&stage_dir)?.sync_all()?;
        std::fs::rename(&stage_dir, &final_dir)?;
        File::open(&root)?.sync_all()?;
        Ok(())
    })();
    if publish.is_err() {
        let _ = std::fs::remove_dir_all(&stage_dir);
    }
    publish?;
    Ok(manifest)
}

/// H6 · List published durable named versions in `<base_dir>/versions`, ignoring
/// any `.tmp-*` interrupted staging directories and collecting malformed-entry
/// warnings without hiding valid versions.
pub fn list_named_versions(base_dir: &Path) -> Result<(Vec<NamedVersionSummary>, Vec<String>)> {
    let root = versions_dir(base_dir);
    let entries = match std::fs::read_dir(&root) {
        Ok(it) => it,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => return Err(e.into()),
    };

    let mut manifests = Vec::new();
    let mut errors = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let fname = entry.file_name();
        let name_str = fname.to_string_lossy();
        // Ignore hidden / interrupted staging directories like `.tmp-...`.
        if name_str.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let mpath = path.join("manifest.json");
        match std::fs::read(&mpath)
            .with_context(|| format!("reading {}", mpath.display()))
            .and_then(|b| {
                serde_json::from_slice::<NamedVersionManifest>(&b)
                    .with_context(|| format!("parsing {}", mpath.display()))
            }) {
            Ok(m) => {
                if m.id != name_str.as_ref() {
                    errors.push(format!(
                        "version directory '{name_str}' has mismatched manifest id '{}'",
                        m.id
                    ));
                } else {
                    manifests.push(m);
                }
            }
            Err(err) => {
                errors.push(format!("malformed version '{name_str}': {err}"));
            }
        }
    }

    manifests.sort_by(|a, b| {
        a.created_epoch_ms
            .cmp(&b.created_epoch_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
    let ids: std::collections::HashSet<String> = manifests.iter().map(|m| m.id.clone()).collect();
    let summaries = manifests
        .into_iter()
        .map(|manifest| {
            let mut warnings = Vec::new();
            let parent_missing = manifest
                .parent_id
                .as_deref()
                .is_some_and(|pid| !ids.contains(pid));
            if parent_missing {
                if let Some(pid) = &manifest.parent_id {
                    warnings.push(format!("parent version '{pid}' is missing"));
                }
            }
            NamedVersionSummary {
                manifest,
                parent_missing,
                warnings,
            }
        })
        .collect();
    Ok((summaries, errors))
}

/// H6 · Load a durable named version for read-only preview or checked restore.
/// Verifies manifest ID, project validation, and canonical project hash, and
/// checks parent existence + recoverable relative/stored asset references.
pub fn load_named_version(
    base_dir: &Path,
    legacy_root: &Path,
    id: &str,
) -> Result<LoadedNamedVersion> {
    validate_version_id(id)?;
    let root = versions_dir(base_dir);
    let dir = root.join(id);
    ensure!(
        dir.is_dir(),
        "named version '{id}' not found in {}",
        root.display()
    );

    let manifest: NamedVersionManifest = serde_json::from_slice(
        &std::fs::read(dir.join("manifest.json"))
            .with_context(|| format!("missing manifest for version '{id}'"))?,
    )
    .with_context(|| format!("corrupt manifest for version '{id}'"))?;
    ensure!(
        manifest.id == id,
        "version manifest id '{}' does not match requested '{id}'",
        manifest.id
    );

    let project: Project = serde_json::from_slice(
        &std::fs::read(dir.join("project.json"))
            .with_context(|| format!("missing project.json for version '{id}'"))?,
    )
    .with_context(|| format!("corrupt project.json for version '{id}'"))?;
    project.validate()?;
    let actual_hash = project_revision(&project)?;
    ensure!(
        actual_hash == manifest.project_hash,
        "version '{id}' integrity check failed (project hash mismatch)"
    );

    let mut warnings = Vec::new();
    let parent_missing = manifest
        .parent_id
        .as_deref()
        .is_some_and(|pid| !root.join(pid).join("manifest.json").is_file());
    if parent_missing {
        if let Some(pid) = &manifest.parent_id {
            warnings.push(format!(
                "parent version '{pid}' is missing; version '{id}' can still be previewed and restored"
            ));
        }
    }

    let mut buf = vec![0u8; ASSET_HASH_BUF_BYTES];
    let mut missing_assets = Vec::new();
    let mut changed_assets = Vec::new();
    for asset in &manifest.assets {
        let candidate = asset
            .relative_path
            .as_deref()
            .map(|rel| base_dir.join(rel))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| resolve_asset_path(&asset.stored_path, base_dir, legacy_root));
        if !candidate.is_file() {
            missing_assets.push(asset.stored_path.clone());
            warnings.push(format!(
                "referenced asset '{}' is missing or moved (checked {})",
                asset.stored_path,
                candidate.display()
            ));
        } else if let Some(expected_sha) = &asset.sha256 {
            if let Ok(actual_sha) = hash_file_streaming(&candidate, &mut buf) {
                if &actual_sha != expected_sha {
                    changed_assets.push(asset.stored_path.clone());
                    warnings.push(format!(
                        "referenced asset '{}' content changed since version '{id}' was saved",
                        asset.stored_path
                    ));
                }
            }
        }
    }

    Ok(LoadedNamedVersion {
        manifest,
        project,
        parent_missing,
        missing_assets,
        changed_assets,
        warnings,
    })
}

/// What daw-ai 0.2.4 and older recorded for versions an agent saved through the
/// open app, whatever the song was called.
const UNKNOWN_LIVE_SONG: &str = "live.daw.json";

/// File name of the song a version was saved from, when it was recorded.
fn version_owner(manifest: &NamedVersionManifest) -> Option<&str> {
    manifest
        .source_project_file
        .as_deref()
        .filter(|owner| !owner.trim().is_empty() && *owner != UNKNOWN_LIVE_SONG)
}

/// Songs in one folder share its `versions` directory. A version of unknown
/// origin stays available to all of them, so older saves are not lost.
fn version_belongs(manifest: &NamedVersionManifest, song_file: Option<&str>) -> bool {
    version_owner(manifest).is_none_or(|owner| song_file == Some(owner))
}

fn ensure_version_belongs(manifest: &NamedVersionManifest, song_file: Option<&str>) -> Result<()> {
    ensure!(
        version_belongs(manifest, song_file),
        "version '{id}' was saved from another song, {owner}. Open that song to use it, \
         or open versions/{id}/project.json as a song of its own",
        id = manifest.id,
        owner = version_owner(manifest).unwrap_or_default(),
    );
    Ok(())
}

/// H6 · Load a version for the open song `song_file` (`None` while it is unsaved),
/// refusing a version that was saved from another song in the same folder.
pub fn load_project_version(
    base_dir: &Path,
    legacy_root: &Path,
    id: &str,
    song_file: Option<&str>,
) -> Result<LoadedNamedVersion> {
    let mut loaded = load_named_version(base_dir, legacy_root, id)?;
    ensure_version_belongs(&loaded.manifest, song_file)?;
    if version_owner(&loaded.manifest).is_none() {
        loaded.warnings.push(format!(
            "version '{id}' does not record which song it was saved from; check it before restoring"
        ));
    }
    Ok(loaded)
}

/// H6 · List the versions in `<base_dir>/versions` that belong to one song. Two
/// songs in one directory never see each other's versions; `None` is a song that
/// has not been saved yet.
pub fn list_named_versions_for_project(
    base_dir: &Path,
    source_project_file: Option<&str>,
) -> Result<(Vec<NamedVersionSummary>, Vec<String>)> {
    let (all, errors) = list_named_versions(base_dir)?;
    let filtered: Vec<_> = all
        .into_iter()
        .filter(|s| version_belongs(&s.manifest, source_project_file))
        .collect();
    let visible_ids: std::collections::HashSet<String> =
        filtered.iter().map(|s| s.manifest.id.clone()).collect();
    let adjusted = filtered
        .into_iter()
        .map(|mut s| {
            let missing = s
                .manifest
                .parent_id
                .as_deref()
                .is_some_and(|pid| !visible_ids.contains(pid));
            if missing && !s.parent_missing {
                s.parent_missing = true;
                if let Some(pid) = &s.manifest.parent_id {
                    s.warnings.push(format!("parent version '{pid}' is missing"));
                }
            }
            s
        })
        .collect();
    Ok((adjusted, errors))
}

/// H6 · Copy all published durable named versions from `from_base_dir` to
/// `to_base_dir` (e.g. during Save As to a new directory), publishing each
/// version atomically via a `.tmp-*` staging directory and skipping any
/// incomplete `.tmp-*` entries in the source.
pub fn copy_named_versions(from_base_dir: &Path, to_base_dir: &Path) -> Result<usize> {
    copy_named_versions_for_project(from_base_dir, to_base_dir, None, None)
}

/// H6 · Copy the versions that belong to `source_project_file` (`None` while the
/// song is unsaved) and record `dest_project_file` as their song during Save As.
/// When two songs share one directory, copying A into C never leaks B's versions.
/// With neither name given, every version in the directory is copied.
pub fn copy_named_versions_for_project(
    from_base_dir: &Path,
    to_base_dir: &Path,
    source_project_file: Option<&str>,
    dest_project_file: Option<&str>,
) -> Result<usize> {
    if from_base_dir == to_base_dir && source_project_file == dest_project_file {
        return Ok(0);
    }
    let src_root = versions_dir(from_base_dir);
    let entries = match std::fs::read_dir(&src_root) {
        Ok(it) => it,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    let dst_root = versions_dir(to_base_dir);
    std::fs::create_dir_all(&dst_root)?;

    let mut copied = 0usize;
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let fname = entry.file_name();
        let name = fname.to_string_lossy();
        if name.starts_with('.') || !entry.path().is_dir() {
            continue;
        }
        let src_proj = entry.path().join("project.json");
        let src_man = entry.path().join("manifest.json");
        if !src_proj.is_file() || !src_man.is_file() {
            continue;
        }
        let man_bytes = std::fs::read(&src_man)?;
        let mut manifest: NamedVersionManifest = serde_json::from_slice(&man_bytes)
            .with_context(|| format!("parsing {}", src_man.display()))?;
        let one_song = source_project_file.is_some() || dest_project_file.is_some();
        if one_song && !version_belongs(&manifest, source_project_file) {
            continue;
        }
        let dst_name = if from_base_dir == to_base_dir {
            // Same-directory Save As under a new song filename needs a distinct ID
            // so the original song's snapshots remain intact alongside the new copy.
            let stem = dest_project_file
                .map(|f| f.trim_end_matches(".daw.json").trim_end_matches(".json"))
                .unwrap_or("copy");
            let safe_stem: String = stem
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                .collect();
            format!("{safe_stem}_{name}")
        } else {
            name.to_string()
        };
        let dst_final = dst_root.join(&dst_name);
        if dst_final.exists() {
            continue;
        }
        if let Some(dst_file) = dest_project_file.filter(|s| !s.trim().is_empty()) {
            manifest.source_project_file = Some(dst_file.to_string());
        }
        if dst_name != manifest.id {
            manifest.id = dst_name.clone();
            if let Some(pid) = manifest.parent_id.clone() {
                let stem = dest_project_file
                    .map(|f| f.trim_end_matches(".daw.json").trim_end_matches(".json"))
                    .unwrap_or("copy");
                let safe_stem: String = stem
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                    .collect();
                manifest.parent_id = Some(format!("{safe_stem}_{pid}"));
            }
        }
        let out_man_bytes = serde_json::to_vec_pretty(&manifest)?;
        let proj_bytes = std::fs::read(&src_proj)?;
        let stage = dst_root.join(format!(
            ".tmp-copy-{dst_name}-{}-{}",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let res = (|| -> Result<()> {
            std::fs::create_dir(&stage)?;
            write_and_sync(&stage.join("project.json"), &proj_bytes)?;
            write_and_sync(&stage.join("manifest.json"), &out_man_bytes)?;
            File::open(&stage)?.sync_all()?;
            std::fs::rename(&stage, &dst_final)?;
            File::open(&dst_root)?.sync_all()?;
            Ok(())
        })();
        if res.is_err() {
            let _ = std::fs::remove_dir_all(&stage);
        }
        res?;
        copied += 1;
    }
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use crate::project::Project;

    #[test]
    fn tracks_without_their_sounds_are_named() {
        use super::super::{Instrument, TrackType};
        use super::{missing_sounds, missing_sounds_summary};
        let here = std::env::temp_dir().join(format!("daw-missing-{}.wav", std::process::id()));
        std::fs::write(&here, "").unwrap();
        let here = here.to_string_lossy().into_owned();
        let mut song = Project::default_project();
        assert!(missing_sounds(&song).is_empty(), "default sounds are not files of the song");
        song.tracks[1].instrument = Instrument::Sfz { path: "/gone/Harp.sfz".into() };
        let audio = song.add_track(TrackType::Audio);
        song.add_audio_clip(&audio, "/gone/solo.wav", 0.0, 1.0);
        song.add_audio_clip(&audio, "/gone/solo.wav", 2.0, 1.0);
        song.add_audio_clip(&audio, &here, 4.0, 1.0);
        let missing = missing_sounds(&song);
        let found: Vec<_> = missing.iter().map(|m| (m.track.as_str(), m.files.join(","))).collect();
        assert_eq!(found, [("Bass", "Harp.sfz".into()), (song.tracks[2].name.as_str(), "solo.wav".into())]);
        assert_eq!(missing_sounds_summary(&missing[..1]).unwrap(), "Bass can't find its sound: Harp.sfz");
        assert_eq!(missing_sounds_summary(&missing).unwrap(), format!("2 tracks can't find their sounds: Bass, {}", song.tracks[2].name));
        let many: Vec<_> = (1..=11).map(|n| super::MissingSounds { track: format!("T{n}"), ..missing[0].clone() }).collect();
        assert_eq!(missing_sounds_summary(&many).unwrap(), "11 tracks can't find their sounds: T1, T2, T3, T4 and 7 more");
        assert_eq!(missing_sounds_summary(&[]), None);
        let _ = std::fs::remove_file(here);
    }

    #[test]
    fn a_song_finds_sounds_in_the_folders_above_it() {
        let root = std::env::temp_dir().join(format!("daw-above-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let song = root.join("projects/harbour");
        for folder in ["projects/harbour", "projects/assets", "assets", "app/assets"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        let app = root.join("app");
        std::fs::write(root.join("assets/trumpet.sfz"), "").unwrap();
        std::fs::write(app.join("assets/default.sf2"), "").unwrap();
        let find = |value: &str| super::resolve_asset_path(value, &song, &app);
        assert_eq!(find("assets/trumpet.sfz"), root.join("assets/trumpet.sfz"));
        assert_eq!(find("assets/default.sf2"), app.join("assets/default.sf2"), "the app's own files still work");
        // The nearest folder wins, starting with the song's own.
        std::fs::write(root.join("projects/assets/trumpet.sfz"), "").unwrap();
        assert_eq!(find("assets/trumpet.sfz"), root.join("projects/assets/trumpet.sfz"));
        // Not found anywhere: named beside the song, where it belongs.
        assert_eq!(find("assets/gone.wav"), song.join("assets/gone.wav"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_writes_and_invalid_projects_preserve_disk_and_backup() {
        let dir = std::env::temp_dir().join(format!(
            "daw-save-{}-{}",
            std::process::id(),
            super::TEMP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("song.json");
        let mut p = Project::default_project();
        let first = super::save_if_unchanged(&p, &path, None).unwrap();
        p.project.bpm = 100.;
        let second = super::save_if_unchanged(&p, &path, Some(&first)).unwrap();
        assert!(super::save_if_unchanged(&p, &path, Some(&first)).is_err());
        assert_eq!(
            super::load(super::sibling(&path, ".bak"))
                .unwrap()
                .project
                .bpm,
            120.
        );
        p.project.bpm = 0.;
        assert!(super::save_if_unchanged(&p, &path, Some(&second)).is_err());
        assert_eq!(super::load(&path).unwrap().project.bpm, 100.);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn concurrent_writers_have_one_winner() {
        let dir = std::env::temp_dir().join(format!("daw-race-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("song.json");
        let _ = std::fs::remove_file(&path);
        let first = super::save_if_unchanged(&Project::default_project(), &path, None).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let workers: Vec<_> = (0..2)
            .map(|i| {
                let path = path.clone();
                let first = first.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let mut p = Project::default_project();
                    p.project.bpm = 90. + i as f64;
                    barrier.wait();
                    super::save_if_unchanged(&p, &path, Some(&first)).is_ok()
                })
            })
            .collect();
        assert_eq!(
            workers
                .into_iter()
                .filter_map(|w| w.join().ok())
                .filter(|ok| *ok)
                .count(),
            1
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn round_trip_default_project() {
        let original = Project::default_project();
        let json = serde_json::to_string_pretty(&original).unwrap();
        let restored: Project = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.version, original.version);
        assert_eq!(restored.project.bpm, original.project.bpm);
        assert_eq!(restored.tracks.len(), original.tracks.len());
        assert_eq!(restored.patterns.len(), original.patterns.len());
        assert_eq!(restored.tracks[0].id, original.tracks[0].id);
        assert_eq!(restored.tracks[0].track_type, original.tracks[0].track_type);
        assert_eq!(restored.patterns[0].id(), original.patterns[0].id());
    }

    #[test]
    fn load_from_json_string() {
        let json = r#"{
            "version": "0.1",
            "project": {"name":"Test","bpm":140.0,"time_signature":[4,4],"key":"A","scale":"minor"},
            "tracks": [],
            "patterns": [],
            "arrangement": []
        }"#;
        let p: Project = serde_json::from_str(json).unwrap();
        assert_eq!(p.project.bpm, 140.0);
        assert_eq!(p.project.name, "Test");
    }
}

#[cfg(test)]
mod sampler_variant_asset_tests {
    use super::*;
    #[test]
    fn alternate_take_paths_resolve_and_affect_asset_identity() {
        let dir=std::env::temp_dir().join(format!("daw-take-assets-{}-{}",std::process::id(),TEMP_ID.fetch_add(1,std::sync::atomic::Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("base.wav"),b"base").unwrap();
        std::fs::write(dir.join("take.wav"),b"take one").unwrap();
        let mut p=Project::default_project();p.tracks.truncate(1);
        p.tracks[0].instrument=serde_json::from_value(serde_json::json!({"type":"sampler","pads":[{"pitch":36,"path":"base.wav","variants":[{"path":"take.wav","min_velocity":1,"max_velocity":127}]}]})).unwrap();
        let resolved=resolve_assets(&p,&dir,Path::new("/missing"));
        let Instrument::Sampler { pads }=&resolved.tracks[0].instrument else { panic!("sampler") };
        assert_eq!(PathBuf::from(&pads[0].variants[0].path),dir.join("take.wav"));
        let first=asset_fingerprints(&resolved,Path::new("/missing.sf2")).unwrap();
        assert_eq!(first.len(),2);
        std::fs::write(dir.join("take.wav"),b"take two").unwrap();
        assert_ne!(first,asset_fingerprints(&resolved,Path::new("/missing.sf2")).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn streaming_asset_fingerprints_match_digest_for_empty_uneven_multiblock_and_changed_files() {
        let dir = std::env::temp_dir().join(format!(
            "daw-e1-stream-{}-{}",
            std::process::id(),
            TEMP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let empty = dir.join("01-empty.wav");
        let uneven = dir.join("02-uneven.wav");
        let multiblock = dir.join("03-multiblock.wav");
        let empty_bytes: Vec<u8> = vec![];
        let uneven_bytes: Vec<u8> = b"uneven-13-byt".to_vec();
        let mut multi_bytes: Vec<u8> = (0..(ASSET_HASH_BUF_BYTES * 3 + 777))
            .map(|i| ((i * 31 + 17) & 0xff) as u8)
            .collect();

        std::fs::write(&empty, &empty_bytes).unwrap();
        std::fs::write(&uneven, &uneven_bytes).unwrap();
        std::fs::write(&multiblock, &multi_bytes).unwrap();

        let mut p = Project::default_project();
        p.tracks.clear();
        for path in [&empty, &uneven, &multiblock] {
            p.audio_clips.push(crate::project::AudioClip {
                track: "t1".into(),
                path: path.display().to_string(),
                start_sec: 0.0,
                offset_sec: 0.0,
                len_sec: 1.0,
                gain: 1.0,
                ..Default::default()
            });
        }

        let fp = asset_fingerprints(&p, Path::new("/unused.sf2")).unwrap();
        let keys: Vec<_> = fp.keys().cloned().collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted, "deterministic ordering");
        assert_eq!(fp[&empty.display().to_string()], digest(&empty_bytes));
        assert_eq!(fp[&uneven.display().to_string()], digest(&uneven_bytes));
        assert_eq!(fp[&multiblock.display().to_string()], digest(&multi_bytes));

        // Mutate a single byte in the middle of the multi-block file (same length) -> digest changes.
        multi_bytes[ASSET_HASH_BUF_BYTES + 123] ^= 0x01;
        std::fs::write(&multiblock, &multi_bytes).unwrap();
        let fp2 = asset_fingerprints(&p, Path::new("/unused.sf2")).unwrap();
        assert_eq!(fp2[&multiblock.display().to_string()], digest(&multi_bytes));
        assert_ne!(fp2[&multiblock.display().to_string()], fp[&multiblock.display().to_string()]);

        // Missing file preserves contextual path error.
        std::fs::remove_file(&uneven).unwrap();
        let err = asset_fingerprints(&p, Path::new("/unused.sf2")).unwrap_err().to_string();
        assert!(err.contains("asset ") && err.contains("02-uneven.wav"), "{err}");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn named_versions_survive_restart_save_as_moved_assets_interrupted_stage_and_missing_parent() {
        let base = std::env::temp_dir().join(format!(
            "daw-h6-versions-{}-{}",
            std::process::id(),
            TEMP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let save_as_dir = base.join("saved_as");
        let proj_dir = base.join("orig");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::create_dir_all(&save_as_dir).unwrap();

        // Create a relative sample asset referenced by the project.
        std::fs::write(proj_dir.join("kick.wav"), b"kick-v1").unwrap();
        let mut p1 = Project::default_project();
        p1.project.bpm = 118.0;
        let audio_tid = p1.add_track(crate::project::TrackType::Audio);
        p1.audio_clips.push(crate::project::AudioClip {
            track: audio_tid,
            path: "kick.wav".into(),
            start_sec: 0.0,
            offset_sec: 0.0,
            len_sec: 0.5,
            gain: 1.0,
            ..Default::default()
        });

        let m1 = save_named_version(
            &proj_dir,
            &proj_dir,
            &p1,
            "v1-base",
            "Base groove",
            "initial pass",
            None,
            Some([8, 12]),
            Some("song.daw.json"),
        )
        .unwrap();
        assert_eq!(m1.id, "v1-base");
        assert_eq!(m1.source_range, Some([8, 12]));
        assert_eq!(m1.assets.len(), 1);
        assert_eq!(m1.assets[0].relative_path.as_deref(), Some("kick.wav"));
        assert!(m1.assets[0].exists_at_save);

        // Save a child version referencing v1-base as parent.
        let mut p2 = p1.clone();
        p2.project.bpm = 124.0;
        let m2 = save_named_version(
            &proj_dir,
            &proj_dir,
            &p2,
            "v2-busier",
            "Busier chorus",
            "more motion",
            Some("v1-base"),
            Some([8, 12]),
            Some("song.daw.json"),
        )
        .unwrap();
        assert_eq!(m2.parent_id.as_deref(), Some("v1-base"));

        // Duplicate version ID rejected without overwriting.
        assert!(save_named_version(
            &proj_dir,
            &proj_dir,
            &p2,
            "v2-busier",
            "dup",
            "",
            None,
            None,
            None,
        )
        .is_err());

        // Interrupted publication (.tmp-* leftover) must NEVER appear in listings or be loadable.
        let interrupted = versions_dir(&proj_dir).join(".tmp-v3-crashed-999");
        std::fs::create_dir_all(&interrupted).unwrap();
        std::fs::write(interrupted.join("project.json"), b"partial").unwrap();

        let (listed, errs) = list_named_versions(&proj_dir).unwrap();
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|s| !s.parent_missing));

        // Save As to a new directory copies durable versions (skipping `.tmp-*`) and preserves relative asset lookup.
        std::fs::write(save_as_dir.join("kick.wav"), b"kick-v1").unwrap();
        let copied = copy_named_versions(&proj_dir, &save_as_dir).unwrap();
        assert_eq!(copied, 2);
        let loaded_after_save_as = load_named_version(&save_as_dir, &save_as_dir, "v2-busier").unwrap();
        assert_eq!(loaded_after_save_as.project.project.bpm, 124.0);
        assert!(loaded_after_save_as.missing_assets.is_empty());
        assert!(loaded_after_save_as.changed_assets.is_empty());
        assert!(!loaded_after_save_as.parent_missing);

        // Moved/missing asset produces warning without failing preview/load.
        std::fs::remove_file(save_as_dir.join("kick.wav")).unwrap();
        let with_moved = load_named_version(&save_as_dir, &save_as_dir, "v2-busier").unwrap();
        assert_eq!(with_moved.missing_assets, vec!["kick.wav".to_string()]);
        assert!(!with_moved.warnings.is_empty());

        // Changed asset content produces changed_assets warning.
        std::fs::write(save_as_dir.join("kick.wav"), b"kick-v2-different").unwrap();
        let with_changed = load_named_version(&save_as_dir, &save_as_dir, "v2-busier").unwrap();
        assert_eq!(with_changed.changed_assets, vec!["kick.wav".to_string()]);

        // Missing parent reports parent_missing=true + warning, yet version remains previewable/recoverable.
        std::fs::remove_dir_all(versions_dir(&save_as_dir).join("v1-base")).unwrap();
        let (listed2, _) = list_named_versions(&save_as_dir).unwrap();
        assert_eq!(listed2.len(), 1);
        assert!(listed2[0].parent_missing);
        let orphan = load_named_version(&save_as_dir, &save_as_dir, "v2-busier").unwrap();
        assert!(orphan.parent_missing);
        assert!(orphan.warnings.iter().any(|w| w.contains("parent version 'v1-base' is missing")));

        // Tampered project.json is rejected by hash integrity check.
        let mut tampered = p2.clone();
        tampered.project.bpm = 199.0;
        std::fs::write(
            versions_dir(&save_as_dir).join("v2-busier").join("project.json"),
            serde_json::to_vec_pretty(&tampered).unwrap(),
        )
        .unwrap();
        assert!(load_named_version(&save_as_dir, &save_as_dir, "v2-busier").is_err());

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn project_revision_roundtrips_captured_clip_duration() {
        let mut p = Project::default_project();
        let tid = p.add_track(crate::project::TrackType::Audio);
        p.audio_clips.push(crate::project::AudioClip {
            track: tid,
            path: "take.wav".into(),
            start_sec: 0.0,
            offset_sec: 0.0,
            // Exact duration captured on 44.1 kHz hardware (66180 / 44100):
            // without serde_json's `float_roundtrip` feature this loses 1 ULP
            // across save -> load and breaks `project_revision` equality.
            len_sec: 66_180.0_f64 / 44_100.0_f64,
            gain: 1.0,
            ..Default::default()
        });
        let dir = std::env::temp_dir().join(format!("daw-fmt-f64-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("song.daw.json");
        save(&p, &path).unwrap();
        let rev_before = project_revision(&p).unwrap();
        let reopened = load(&path).unwrap();
        let rev_after = project_revision(&reopened).unwrap();
        assert_eq!(reopened.audio_clips[0].len_sec.to_bits(), p.audio_clips[0].len_sec.to_bits());
        assert_eq!(rev_after, rev_before);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn h6_two_songs_in_same_directory_isolate_named_versions_and_save_as_reports_errors() {
        let root = std::env::temp_dir().join(format!(
            "daw-h6-samedir-{}-{}",
            std::process::id(),
            TEMP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let shared_dir = root.join("shared");
        let export_dir = root.join("export_c");
        std::fs::create_dir_all(&shared_dir).unwrap();
        std::fs::create_dir_all(&export_dir).unwrap();

        let mut song_a = Project::default_project();
        song_a.project.name = "Song A".into();
        song_a.project.bpm = 112.0;
        let mut song_b = Project::default_project();
        song_b.project.name = "Song B".into();
        song_b.project.bpm = 136.0;

        save_named_version(
            &shared_dir,
            &shared_dir,
            &song_a,
            "a-v1",
            "Song A Base",
            "",
            None,
            None,
            Some("song_a.daw.json"),
        )
        .unwrap();
        save_named_version(
            &shared_dir,
            &shared_dir,
            &song_b,
            "b-v1",
            "Song B Base",
            "",
            None,
            None,
            Some("song_b.daw.json"),
        )
        .unwrap();

        // Listing scoped to song_a returns ONLY song_a's version, never song_b's.
        let (list_a, errs_a) =
            list_named_versions_for_project(&shared_dir, Some("song_a.daw.json")).unwrap();
        assert!(errs_a.is_empty());
        assert_eq!(list_a.len(), 1);
        assert_eq!(list_a[0].manifest.id, "a-v1");

        let (list_b, errs_b) =
            list_named_versions_for_project(&shared_dir, Some("song_b.daw.json")).unwrap();
        assert!(errs_b.is_empty());
        assert_eq!(list_b.len(), 1);
        assert_eq!(list_b[0].manifest.id, "b-v1");

        // Save As song_a -> export_c/song_a_copy.daw.json copies ONLY song_a's versions.
        let copied = copy_named_versions_for_project(
            &shared_dir,
            &export_dir,
            Some("song_a.daw.json"),
            Some("song_a_copy.daw.json"),
        )
        .unwrap();
        assert_eq!(copied, 1);
        let (list_c, _) =
            list_named_versions_for_project(&export_dir, Some("song_a_copy.daw.json")).unwrap();
        assert_eq!(list_c.len(), 1);
        assert_eq!(list_c[0].manifest.id, "a-v1");
        assert_eq!(
            list_c[0].manifest.source_project_file.as_deref(),
            Some("song_a_copy.daw.json")
        );
        assert!(!versions_dir(&export_dir).join("b-v1").exists());

        // The first save of a song without a file must not claim the versions of its neighbours.
        let first_save = root.join("first_save");
        std::fs::create_dir_all(&first_save).unwrap();
        assert_eq!(
            copy_named_versions_for_project(&shared_dir, &first_save, None, Some("new.daw.json")).unwrap(),
            0
        );
        // An unsaved song does not see them either.
        assert!(list_named_versions_for_project(&shared_dir, None).unwrap().0.is_empty());
        // A version cannot descend from another song's version.
        assert!(save_named_version(
            &shared_dir, &shared_dir, &song_b, "b-v2", "B2", "", Some("a-v1"), None, Some("song_b.daw.json"),
        )
        .is_err());

        // Copy error when destination `versions` path is blocked by a regular file is reported!
        let blocked_dir = root.join("blocked");
        std::fs::create_dir_all(&blocked_dir).unwrap();
        std::fs::write(blocked_dir.join("versions"), b"not a directory").unwrap();
        assert!(copy_named_versions_for_project(
            &shared_dir,
            &blocked_dir,
            Some("song_a.daw.json"),
            Some("song_a.daw.json"),
        )
        .is_err());

        std::fs::remove_dir_all(&root).unwrap();
    }
}
