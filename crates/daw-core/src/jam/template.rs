//! Pre-loaded Jam Band role mapping and track template builder.

use crate::audio::input::InputChannels;
use crate::project::{
    EffectChain, Instrument, Project, RecordingSource, Track, TrackInput, TrackType,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JamRoleMap {
    pub guitar: String,
    pub drums: String,
    pub bass: String,
    pub keys: String,
}

fn find_black_pearl_sfz(sfz_root: Option<&Path>) -> Option<PathBuf> {
    let root = sfz_root?;
    let candidates = [
        root.join("avl-drumkits").join("Black_Pearl_4pc.sfz"),
        root.join("Black_Pearl_4pc.sfz"),
        root.join("sfz")
            .join("avl-drumkits")
            .join("Black_Pearl_4pc.sfz"),
        root.join("assets")
            .join("sfz")
            .join("avl-drumkits")
            .join("Black_Pearl_4pc.sfz"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn unique_track_id(project: &Project, preferred: &str) -> String {
    if project.tracks.iter().all(|t| t.id != preferred) {
        return preferred.to_owned();
    }
    (2..)
        .map(|n| format!("{preferred}_{n}"))
        .find(|cand| project.tracks.iter().all(|t| t.id != *cand))
        .expect("track ID search exhausted")
}

fn new_track(
    id: String,
    name: &str,
    track_type: TrackType,
    instrument: Instrument,
    volume: f32,
    input: Option<TrackInput>,
) -> Track {
    Track {
        id,
        name: name.into(),
        track_type,
        instrument,
        volume,
        volume_automation: Vec::new(),
        pan: 0.0,
        muted: false,
        patterns: Vec::new(),
        comments: Vec::new(),
        input,
        effects: EffectChain::default(),
        modulators: Vec::new(),
        clap_fx: Vec::new(),
        tuning_cents: 0.0,
        pitch_bend_range_semitones: 2,
        freeze: None,
        sidechain_source: None,
    }
}

fn pick_existing<F>(project: &Project, exclude: Option<&str>, predicate: F) -> Option<String>
where
    F: Fn(&Track) -> bool,
{
    project
        .tracks
        .iter()
        .find(|t| exclude != Some(t.id.as_str()) && predicate(t))
        .map(|t| t.id.clone())
}

/// Ensure the project contains pre-loaded guitar, drums, bass, and keys strips,
/// mapping existing compatible tracks by role without duplicating them.
pub fn ensure_jam_band_tracks(project: &mut Project, sfz_root: Option<&Path>) -> JamRoleMap {
    let guitar = pick_existing(project, None, |t| {
        t.track_type == TrackType::Audio && t.id == "t_guitar"
    })
    .or_else(|| {
        pick_existing(project, None, |t| {
            t.track_type == TrackType::Audio && t.name.to_ascii_lowercase().contains("guitar")
        })
    })
    .or_else(|| pick_existing(project, None, |t| t.track_type == TrackType::Audio))
    .unwrap_or_else(|| {
        let id = unique_track_id(project, "t_guitar");
        project.tracks.push(new_track(
            id.clone(),
            "Guitar",
            TrackType::Audio,
            Instrument::AudioFile {
                path: String::new(),
            },
            0.85,
            Some(TrackInput {
                device: None,
                channels: InputChannels::Mono(0),
                source: RecordingSource::Auto,
            }),
        ));
        id
    });

    let drums = pick_existing(project, None, |t| {
        t.track_type == TrackType::Drum && t.id == "t_drums"
    })
    .or_else(|| {
        pick_existing(project, None, |t| {
            t.track_type == TrackType::Drum && {
                let name = t.name.to_ascii_lowercase();
                name.contains("drum") || name.contains("kit")
            }
        })
    })
    .or_else(|| pick_existing(project, None, |t| t.track_type == TrackType::Drum))
    .unwrap_or_else(|| {
        let id = unique_track_id(project, "t_drums");
        let instrument = match find_black_pearl_sfz(sfz_root) {
            Some(path) => Instrument::Sfz {
                path: path.to_string_lossy().into_owned(),
            },
            None => Instrument::Soundfont {
                preset: 0,
                bank: 128,
                soundfont: None,
            },
        };
        project.tracks.push(new_track(
            id.clone(),
            "Drums",
            TrackType::Drum,
            instrument,
            0.85,
            None,
        ));
        id
    });

    let bass = pick_existing(project, None, |t| {
        t.track_type == TrackType::Melodic && t.id == "t_bass"
    })
    .or_else(|| {
        pick_existing(project, None, |t| {
            t.track_type == TrackType::Melodic && t.name.to_ascii_lowercase().contains("bass")
        })
    })
    .unwrap_or_else(|| {
        let id = unique_track_id(project, "t_bass");
        project.tracks.push(new_track(
            id.clone(),
            "Bass",
            TrackType::Melodic,
            Instrument::Soundfont {
                preset: 33,
                bank: 0,
                soundfont: None,
            },
            0.78,
            None,
        ));
        id
    });

    let keys = pick_existing(project, Some(&bass), |t| {
        t.track_type == TrackType::Melodic && t.id == "t_keys"
    })
    .or_else(|| {
        pick_existing(project, Some(&bass), |t| {
            t.track_type == TrackType::Melodic && {
                let name = t.name.to_ascii_lowercase();
                name.contains("key")
                    || name.contains("piano")
                    || name.contains("organ")
                    || name.contains("synth")
                    || name.contains("pad")
                    || name == "ep"
            }
        })
    })
    .unwrap_or_else(|| {
        let id = unique_track_id(project, "t_keys");
        project.tracks.push(new_track(
            id.clone(),
            "Keys",
            TrackType::Melodic,
            Instrument::Soundfont {
                preset: 4,
                bank: 0,
                soundfont: None,
            },
            0.72,
            None,
        ));
        id
    });

    JamRoleMap {
        guitar,
        drums,
        bass,
        keys,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::ProjectMeta;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn empty_project() -> Project {
        Project {
            version: "0.1".into(),
            project: ProjectMeta {
                name: "Jam".into(),
                bpm: 120.0,
                time_signature: [4, 4],
                key: "C".into(),
                scale: "major".into(),
                swing: 0.0,
                metronome: false,
                humanize: 0.0,
                timing: 0.0,
            },
            tracks: Vec::new(),
            patterns: Vec::new(),
            arrangement: Vec::new(),
            audio_clips: Vec::new(),
            nam_capture: None,
            returns: Default::default(),
            loop_region: Default::default(),
            tempo_changes: Vec::new(),
            sections: Vec::new(),
            chords: Vec::new(),
            recorded_passes: Vec::new(),
        }
    }

    fn simple_track(id: &str, name: &str, track_type: TrackType, instrument: Instrument) -> Track {
        Track {
            id: id.into(),
            name: name.into(),
            track_type,
            instrument,
            volume: 0.8,
            volume_automation: Vec::new(),
            pan: 0.0,
            muted: false,
            patterns: Vec::new(),
            comments: Vec::new(),
            input: None,
            effects: EffectChain::default(),
            modulators: Vec::new(),
            clap_fx: Vec::new(),
            tuning_cents: 0.0,
            pitch_bend_range_semitones: 2,
            freeze: None,
            sidechain_source: None,
        }
    }

    #[test]
    fn ensure_jam_band_creates_four_strips_or_maps_existing_without_duplicating() {
        let mut empty = empty_project();
        let roles = ensure_jam_band_tracks(&mut empty, None);
        assert_eq!(roles.guitar, "t_guitar");
        assert_eq!(roles.drums, "t_drums");
        assert_eq!(roles.bass, "t_bass");
        assert_eq!(roles.keys, "t_keys");
        assert_eq!(empty.tracks.len(), 4);
        assert!(empty.validate().is_ok());

        let drum = empty.tracks.iter().find(|t| t.id == "t_drums").unwrap();
        assert_eq!(drum.track_type, TrackType::Drum);
        assert_eq!(
            drum.instrument,
            Instrument::Soundfont {
                preset: 0,
                bank: 128,
                soundfont: None,
            }
        );

        let guitar = empty.tracks.iter().find(|t| t.id == "t_guitar").unwrap();
        assert_eq!(guitar.track_type, TrackType::Audio);
        assert!(guitar.input.is_some());

        // Idempotent second call.
        let roles_again = ensure_jam_band_tracks(&mut empty, None);
        assert_eq!(roles_again, roles);
        assert_eq!(empty.tracks.len(), 4);

        // Existing custom drum + bass tracks are reused without duplicating.
        let mut existing = empty_project();
        existing.tracks.push(simple_track(
            "kit_custom",
            "My Kit",
            TrackType::Drum,
            Instrument::Soundfont {
                preset: 0,
                bank: 128,
                soundfont: None,
            },
        ));
        existing.tracks.push(simple_track(
            "bass_custom",
            "Upright Bass",
            TrackType::Melodic,
            Instrument::Soundfont {
                preset: 32,
                bank: 0,
                soundfont: None,
            },
        ));
        let mapped = ensure_jam_band_tracks(&mut existing, None);
        assert_eq!(mapped.drums, "kit_custom");
        assert_eq!(mapped.bass, "bass_custom");
        assert_eq!(mapped.guitar, "t_guitar");
        assert_eq!(mapped.keys, "t_keys");
        assert_eq!(existing.tracks.len(), 4);
        assert!(existing.validate().is_ok());
    }

    #[test]
    fn ensure_jam_band_prefers_bundled_black_pearl_sfz_when_present() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("daw-jam-sfz-{nanos}"));
        let sfz_path = root.join("avl-drumkits").join("Black_Pearl_4pc.sfz");
        fs::create_dir_all(sfz_path.parent().unwrap()).unwrap();
        fs::write(&sfz_path, "<region> sample=kick.wav\n").unwrap();

        let mut p = empty_project();
        let roles = ensure_jam_band_tracks(&mut p, Some(&root));
        let drum = p.tracks.iter().find(|t| t.id == roles.drums).unwrap();
        assert_eq!(
            drum.instrument,
            Instrument::Sfz {
                path: sfz_path.to_string_lossy().into_owned(),
            }
        );

        let _ = fs::remove_dir_all(&root);
    }
}
