//! Copy a song together with the sounds it uses, so the folder opens anywhere.

use super::{format, ClapSlot, Instrument, Project};
use crate::audio::{export, sfz};
use anyhow::{ensure, Context, Result};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Progress of a copy, in bytes, and the way to stop it.
#[derive(Default)]
pub struct CopyProgress {
    pub cancelled: AtomicBool,
    pub copied: AtomicU64,
    pub total: AtomicU64,
}

/// A finished copy.
#[derive(Debug)]
pub struct SharedSong {
    pub folder: PathBuf,
    pub song: PathBuf,
    /// Sounds that could not be included, by file name.
    pub missing: Vec<String>,
    /// Plugins the other computer needs.
    pub plugins: Vec<String>,
}

/// Song files can come from other people, so a path in one is not proof that the
/// file behind it is a sound. Only these are copied.
const SOUNDS: [&str; 11] = ["wav", "mp3", "flac", "ogg", "aif", "aiff", "sf2", "sf3", "sfz", "nam", "w64"];
const SFZ_PARTS: [&str; 4] = ["sfzh", "sfzi", "inc", "h"];
const MAX_LICENSE_BYTES: u64 = 4 * 1024 * 1024;

/// Make a new folder in `into` that holds the song and every sound it uses. The
/// open song and its files are left alone. `base` is the song's own folder and
/// `legacy` the app's.
pub fn save_copy_with_sounds(
    project: &Project,
    name: &str,
    base: &Path,
    legacy: &Path,
    into: &Path,
    progress: &CopyProgress,
) -> Result<SharedSong> {
    let mut song = project.clone();
    let mut plan = Plan { base, legacy, files: BTreeMap::new(), missing: Vec::new() };
    let mut plugins = Vec::new();
    for track in &mut song.tracks {
        match &mut track.instrument {
            Instrument::Soundfont { soundfont: Some(path), .. } | Instrument::AudioFile { path } => plan.include(path),
            Instrument::Sampler { pads } => {
                for pad in pads {
                    plan.include(&mut pad.path);
                    for variant in &mut pad.variants {
                        plan.include(&mut variant.path);
                    }
                }
            }
            Instrument::Sfz { path } => plan.include_instrument(path),
            Instrument::Clap(slot) => plugins.push(plugin(slot)),
            Instrument::Soundfont { soundfont: None, .. } => {}
        }
        plugins.extend(track.clap_fx.iter_mut().map(plugin));
        if let Some(freeze) = &mut track.freeze {
            plan.include(&mut freeze.audio_path);
            for (path, _) in &mut freeze.asset_fingerprints {
                if path.to_lowercase().ends_with(".sfz") { plan.include_instrument(path) } else { plan.include(path) }
            }
        }
    }
    for clip in &mut song.audio_clips {
        plan.include(&mut clip.path);
    }
    for path in song.recorded_passes.iter_mut().filter_map(|pass| pass.source_path.as_mut()) {
        plan.include(path);
    }
    if let Some(path) = &mut song.nam_capture {
        plan.include(path);
    }
    // A numbered file has a new name, which a freeze would take for an edit.
    let current: Vec<bool> = project.tracks.iter().map(|track| export::freeze_is_current(project, track)).collect();
    for (index, current) in current.into_iter().enumerate() {
        if current {
            let hash = export::compute_track_freeze_source_hash(&song, &song.tracks[index].id)?;
            if let Some(freeze) = &mut song.tracks[index].freeze {
                freeze.source_hash = hash;
            }
        }
    }
    plugins.sort();
    plugins.dedup();
    let Plan { files, mut missing, .. } = plan;
    let mut seen = std::collections::HashSet::new();
    missing.retain(|file| seen.insert(file.clone()));

    let name = file_name(name);
    let partial = into.join(format!(".{name}.{}.partial", std::process::id()));
    std::fs::create_dir(&partial).with_context(|| format!("cannot write to {}", into.display()))?;
    let written = (|| -> Result<PathBuf> {
        let sizes = files.values().map(|(_, source)| std::fs::metadata(source).map_or(0, |m| m.len()));
        progress.total.store(sizes.sum(), Ordering::Relaxed);
        for (target, source) in files.values() {
            copy_file(source, &partial.join(target), progress)?;
        }
        format::save(&song, partial.join(format!("{name}.daw.json")))?;
        let _ = std::fs::remove_file(partial.join(format!("{name}.daw.json.lock")));
        std::fs::write(partial.join("READ ME.txt"), read_me(&name, &song, &plugins, &missing))?;
        let folder = (1..)
            .map(|n| into.join(if n == 1 { name.clone() } else { format!("{name} {n}") }))
            .find(|folder| !folder.exists())
            .context("no free folder name")?;
        std::fs::rename(&partial, &folder)?;
        Ok(folder)
    })();
    if written.is_err() {
        let _ = std::fs::remove_dir_all(&partial);
    }
    let folder = written?;
    Ok(SharedSong { song: folder.join(format!("{name}.daw.json")), folder, missing, plugins })
}

/// Which file goes where. Targets are relative to the new folder and keyed in
/// lower case: names that differ only in case are one file on many computers.
struct Plan<'a> {
    base: &'a Path,
    legacy: &'a Path,
    files: BTreeMap<String, (PathBuf, PathBuf)>,
    missing: Vec<String>,
}

impl Plan<'_> {
    /// Add one sound and point `value` at its place in the copy.
    fn include(&mut self, value: &mut String) {
        if value.trim().is_empty() {
            return;
        }
        let source = tidy(&format::resolve_asset_path(value, self.base, self.legacy));
        let own_name = PathBuf::from("assets").join(source.file_name().unwrap_or_default());
        if !source.is_file() || !has_extension(&source, &SOUNDS) {
            self.leave_out(value, &source);
            return;
        }
        let wanted = inside(value).or_else(|| Some(source.strip_prefix(tidy(self.base)).ok()?.to_path_buf())).unwrap_or(own_name);
        let target = (1..).map(|n| numbered(&wanted, n)).find(|target| self.fits(target, &source)).unwrap_or(wanted);
        *value = slashes(&target);
        self.add(target, source);
    }

    /// Add an SFZ instrument with its samples, which it finds by their place next
    /// to it, and the license files that come with them.
    fn include_instrument(&mut self, value: &mut String) {
        if value.trim().is_empty() {
            return;
        }
        let source = tidy(&format::resolve_asset_path(value, self.base, self.legacy));
        let Some(parts) = has_extension(&source, &["sfz"]).then(|| sfz::files_used(&source).ok()).flatten() else {
            self.leave_out(value, &source);
            return;
        };
        self.missing.extend(parts.missing.iter().map(|sample| last_name(Path::new(sample))));
        let (mut found, other): (Vec<PathBuf>, Vec<PathBuf>) = parts.found.iter().map(|path| tidy(path))
            .partition(|path| has_extension(path, &SOUNDS) || has_extension(path, &SFZ_PARTS));
        self.missing.extend(other.iter().map(|path| last_name(path)));
        let folder = source.parent().unwrap_or(Path::new("")).to_path_buf();
        let root = found.iter().fold(folder.clone(), |root, file| {
            root.ancestors().find(|above| file.starts_with(above)).unwrap_or(Path::new("")).to_path_buf()
        });
        found.extend(licenses(&folder));
        if root != folder {
            found.extend(licenses(&root));
        }
        // Keep the library where the song expects it, if all of it stays inside.
        let within = source.strip_prefix(&root).unwrap_or(&source).to_path_buf();
        let kept = inside(value).and_then(|path| {
            path.ends_with(&within).then(|| path.ancestors().nth(within.components().count()).map(Path::to_path_buf))?
        });
        let wanted = kept.unwrap_or_else(|| {
            Path::new("assets").join(root.file_name().or(source.file_stem()).unwrap_or_default())
        });
        let place = |library: &Path, file: &Path| library.join(file.strip_prefix(&root).unwrap_or(file));
        let library = (1..)
            .map(|n| numbered(&wanted, n))
            .find(|library| found.iter().all(|file| self.fits(&place(library, file), file)))
            .unwrap_or(wanted);
        *value = slashes(&library.join(&within));
        for file in found {
            self.add(place(&library, &file), file);
        }
    }

    fn leave_out(&mut self, value: &mut String, source: &Path) {
        // Where the file was is nobody else's business; its name helps to find it.
        let name = last_name(source);
        *value = format!("assets/{name}");
        self.missing.push(name);
    }

    fn add(&mut self, target: PathBuf, source: PathBuf) {
        self.files.entry(target.to_string_lossy().to_lowercase()).or_insert((target, source));
    }

    /// Whether `target` is free or already holds the same sound.
    fn fits(&self, target: &Path, source: &Path) -> bool {
        self.files.get(&target.to_string_lossy().to_lowercase()).is_none_or(|(taken, other)| {
            taken == target && (other == source || same_bytes(other, source))
        })
    }
}

/// Describe a plugin, and keep a home folder out of the shared song. Plugins are
/// found by name where the saved path does not exist.
fn plugin(slot: &mut ClapSlot) -> String {
    let path = Path::new(&slot.path);
    let label = format!("{} ({})", path.file_stem().unwrap_or_default().to_string_lossy(), slot.id);
    let system = ["/usr/", "/Library/", "/opt/"].iter().any(|folder| slot.path.starts_with(folder));
    if !system {
        slot.path = last_name(path);
    }
    label
}

fn last_name(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    text.rsplit('/').next().unwrap_or_default().to_owned()
}

fn has_extension(path: &Path, allowed: &[&str]) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| allowed.iter().any(|a| a.eq_ignore_ascii_case(e)))
}

/// Resolve `.` and `..` by name only.
fn tidy(path: &Path) -> PathBuf {
    path.components().fold(PathBuf::new(), |mut tidy, part| {
        match part {
            Component::CurDir => {}
            Component::ParentDir => { tidy.pop(); }
            other => tidy.push(other),
        }
        tidy
    })
}

/// A saved path that stays inside the song's folder.
fn inside(value: &str) -> Option<PathBuf> {
    let path = Path::new(value);
    path.components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
        .then(|| tidy(path))
}

fn slashes(path: &Path) -> String {
    path.components().map(|part| part.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

/// `kick.wav`, `kick 2.wav`, `kick 3.wav`, …
fn numbered(path: &Path, n: usize) -> PathBuf {
    if n == 1 {
        return path.to_path_buf();
    }
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    path.with_file_name(match path.extension() {
        Some(extension) => format!("{stem} {n}.{}", extension.to_string_lossy()),
        None => format!("{stem} {n}"),
    })
}

fn licenses(folder: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path());
    entries
        .filter(|path| {
            let name = last_name(path).to_lowercase();
            path.is_file()
                && ["license", "licence", "copying", "readme", "read me"].iter().any(|word| name.contains(word))
                && std::fs::metadata(path).is_ok_and(|file| file.len() <= MAX_LICENSE_BYTES)
        })
        .collect()
}

fn same_bytes(a: &Path, b: &Path) -> bool {
    let size = |path| std::fs::metadata(path).map(|file| file.len()).ok();
    if size(a).is_none() || size(a) != size(b) {
        return false;
    }
    let read = |path| std::fs::File::open(path).map(std::io::BufReader::new);
    let (Ok(a), Ok(b)) = (read(a), read(b)) else { return false };
    a.bytes().zip(b.bytes()).all(|(a, b)| matches!((a, b), (Ok(a), Ok(b)) if a == b))
}

fn copy_file(source: &Path, target: &Path, progress: &CopyProgress) -> Result<()> {
    if let Some(folder) = target.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let mut from = std::fs::File::open(source).with_context(|| format!("cannot read {}", source.display()))?;
    let mut to = std::fs::File::create(target)?;
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        ensure!(!progress.cancelled.load(Ordering::Relaxed), "copy cancelled");
        let read = from.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        to.write_all(&buffer[..read]).with_context(|| format!("cannot write {}", last_name(target)))?;
        progress.copied.fetch_add(read as u64, Ordering::Relaxed);
    }
}

/// A folder name that every system accepts.
fn file_name(name: &str) -> String {
    let safe: String = name.chars().map(|c| if c.is_control() || "/\\:*?\"<>|".contains(c) { '-' } else { c }).collect();
    let safe = safe.trim().trim_matches('.').trim();
    if safe.is_empty() { "Song".into() } else { safe.chars().take(80).collect() }
}

fn read_me(name: &str, song: &Project, plugins: &[String], missing: &[String]) -> String {
    let mut text = format!(
        "{name}\n\nOpen {name}.daw.json in daw-ai (https://github.com/hrubiian/daw-ai).\nKeep it in this folder: the sounds it uses are in the folders beside it.\n"
    );
    let mut section = |title: &str, lines: &[String]| {
        if !lines.is_empty() {
            text.push_str(&format!("\n{title}\n"));
            lines.iter().for_each(|line| text.push_str(&format!("- {line}\n")));
        }
    };
    section("Install these plugins first:", plugins);
    section("These sounds could not be included. Put them in the assets folder if you have them:", missing);
    let default = |instrument: &Instrument| matches!(instrument, Instrument::Soundfont { soundfont: None, .. });
    let tracks: Vec<String> = song.tracks.iter().filter(|t| default(&t.instrument)).map(|t| t.name.clone()).collect();
    section("These tracks use daw-ai's default sounds, which can differ between computers:", &tracks);
    text.push_str("\nSound libraries keep their own licenses. Check them before you publish this folder.\n");
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{Instrument, TrackType};
    use std::collections::BTreeSet;
    use std::sync::atomic::Ordering;

    struct Folder(PathBuf);
    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("daw-share-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn write(&self, file: &str, bytes: &[u8]) -> String {
            let path = self.0.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            path.to_string_lossy().into_owned()
        }
        fn files(&self, under: &Path) -> BTreeSet<String> {
            let mut found = BTreeSet::new();
            let mut folders = vec![under.to_path_buf()];
            while let Some(folder) = folders.pop() {
                for entry in std::fs::read_dir(folder).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() { folders.push(path) } else {
                        found.insert(path.strip_prefix(under).unwrap().to_string_lossy().into_owned());
                    }
                }
            }
            found
        }
    }
    impl Drop for Folder {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn sfz(song: &mut Project, path: &str) {
        let id = song.add_track(TrackType::Melodic);
        song.tracks.iter_mut().find(|t| t.id == id).unwrap().instrument = Instrument::Sfz { path: path.into() };
    }

    fn copy(song: &Project, dir: &Folder) -> SharedSong {
        let out = dir.0.join("out");
        std::fs::create_dir_all(&out).unwrap();
        save_copy_with_sounds(song, "Harbour", &dir.0.join("projects/harbour"), Path::new("/nowhere"), &out, &CopyProgress::default()).unwrap()
    }

    #[test]
    fn the_copy_holds_every_sound_the_song_uses_and_nothing_else() {
        let dir = Folder::new("whole");
        std::fs::create_dir_all(dir.0.join("projects/harbour")).unwrap();
        // A library whose instruments sit beside a shared sample folder.
        dir.write("assets/sfz/vsco2/Programs/Trumpet.sfz", b"#include \"env.sfzh\"\n<control> default_path=../Samples/\n<region> sample=t1.flac key=60\n<region> sample=t2.wav key=62\n<region> sample=gone.wav key=64\n");
        dir.write("assets/sfz/vsco2/Programs/env.sfzh", b"<global> ampeg_release=0.5\n");
        dir.write("assets/sfz/vsco2/Programs/Unused.sfz", b"<region> sample=../Samples/u.wav\n");
        dir.write("assets/sfz/vsco2/Samples/t1.wav", b"one"); // listed as .flac, shipped as .wav
        dir.write("assets/sfz/vsco2/Samples/t2.wav", b"two");
        dir.write("assets/sfz/vsco2/Samples/u.wav", b"unused");
        dir.write("assets/sfz/vsco2/LICENSE", b"CC");
        dir.write("projects/harbour/recordings/solo.wav", b"solo");
        dir.write("projects/harbour/renders/old.wav", b"old");
        let mut song = Project::default_project();
        sfz(&mut song, "assets/sfz/vsco2/Programs/Trumpet.sfz");
        let audio = song.add_track(TrackType::Audio);
        song.add_audio_clip(&audio, "recordings/solo.wav", 0.0, 1.0);
        song.add_audio_clip(&audio, &dir.0.join("projects/harbour/recordings/solo.wav").to_string_lossy(), 2.0, 1.0);

        let shared = copy(&song, &dir);
        assert_eq!(shared.folder, dir.0.join("out/Harbour"));
        assert_eq!(shared.missing, ["gone.wav"]);
        assert_eq!(dir.files(&shared.folder), [
            "Harbour.daw.json", "READ ME.txt", "recordings/solo.wav",
            "assets/sfz/vsco2/LICENSE", "assets/sfz/vsco2/Programs/Trumpet.sfz", "assets/sfz/vsco2/Programs/env.sfzh",
            "assets/sfz/vsco2/Samples/t1.wav", "assets/sfz/vsco2/Samples/t2.wav",
        ].map(String::from).into());
        let opened = crate::project::format::load(&shared.song).unwrap();
        assert!(opened.audio_clips.iter().all(|c| c.path == "recordings/solo.wav"));
        assert_eq!(dir.files(&dir.0.join("out")).len(), 8, "no temporary files stay behind");

        // A second copy does not touch the first.
        assert_eq!(copy(&song, &dir).folder, dir.0.join("out/Harbour 2"));
    }

    #[test]
    fn sounds_from_anywhere_get_their_own_names_and_no_private_paths() {
        let dir = Folder::new("names");
        std::fs::create_dir_all(dir.0.join("projects/harbour")).unwrap();
        let mut song = Project::default_project();
        let audio = song.add_track(TrackType::Audio);
        for file in [
            dir.write("a/kick.wav", b"first"),
            dir.write("b/Kick.wav", b"second"),
            dir.write("c/kick.wav", b"first"),
            dir.write("private/notes.txt", b"secret"),
            "/home/ana/lost.wav".into(),
        ] {
            song.add_audio_clip(&audio, &file, 0.0, 1.0);
        }
        let lib = dir.write("elsewhere/horns/horn.sfz", b"<region> sample=wavs/h.wav\n");
        dir.write("elsewhere/horns/wavs/h.wav", b"horn");
        let other = dir.write("more/horns/horn.sfz", b"<region> sample=wavs/h.wav\n");
        dir.write("more/horns/wavs/h.wav", b"another");
        sfz(&mut song, &lib);
        sfz(&mut song, &other);

        let shared = copy(&song, &dir);
        let opened = crate::project::format::load(&shared.song).unwrap();
        let clips: Vec<_> = opened.audio_clips.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(clips, ["assets/kick.wav", "assets/Kick 2.wav", "assets/kick.wav", "assets/notes.txt", "assets/lost.wav"]);
        assert_eq!(shared.missing, ["notes.txt", "lost.wav"], "only sounds are copied");
        let text = std::fs::read_to_string(&shared.song).unwrap();
        assert!(!text.contains("/home/ana") && !text.contains(&*dir.0.to_string_lossy()), "{text}");
        for (track, sound) in [(3, b"horn".as_slice()), (4, b"another")] {
            let Instrument::Sfz { path } = &opened.tracks[track].instrument else { panic!() };
            let sample = shared.folder.join(path).with_file_name("wavs").join("h.wav");
            assert_eq!(std::fs::read(sample).unwrap(), sound, "{path}");
        }
        let readme = std::fs::read_to_string(shared.folder.join("READ ME.txt")).unwrap();
        assert!(readme.contains("lost.wav") && readme.contains("notes.txt"), "{readme}");
    }

    #[test]
    fn plugins_are_listed_and_a_cancelled_copy_leaves_nothing() {
        let dir = Folder::new("cancel");
        std::fs::create_dir_all(dir.0.join("projects/harbour")).unwrap();
        let mut song = Project::default_project();
        song.tracks[1].instrument = Instrument::Clap(serde_json::from_value(serde_json::json!({
            "uid": "a", "path": "/home/ana/.clap/Surge XT.clap", "id": "org.surge-synth-team.surge-xt",
        })).unwrap());
        let shared = copy(&song, &dir);
        assert_eq!(shared.plugins, ["Surge XT (org.surge-synth-team.surge-xt)"]);
        assert!(std::fs::read_to_string(shared.folder.join("READ ME.txt")).unwrap().contains("Surge XT"));
        std::fs::remove_dir_all(&shared.folder).unwrap();

        let progress = CopyProgress::default();
        progress.cancelled.store(true, Ordering::Relaxed);
        let audio = song.add_track(TrackType::Audio);
        song.add_audio_clip(&audio, &dir.write("a/kick.wav", b"first"), 0.0, 1.0);
        let out = dir.0.join("out");
        assert!(save_copy_with_sounds(&song, "Harbour", &dir.0, Path::new("/nowhere"), &out, &progress).is_err());
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);
    }
}
