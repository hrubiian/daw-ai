//! Combine two edits that were made to the same song at the same time.

use super::Project;
use serde_json::{Map, Value};

type Merged = Result<Option<Value>, String>;

/// Apply what changed between `base` and `local` to `remote`. Fails with a short
/// description when both sides changed the same thing in different ways.
///
/// A track's settings are combined one by one. A pattern, an instrument or the
/// clips on one track belong together, so only one side may change them.
pub fn merge(base: &Project, local: &Project, remote: &Project) -> Result<Project, String> {
    let value = |project| serde_json::to_value(project).map(Some).map_err(|e| e.to_string());
    let merged = fields(value(base)?, value(local)?, value(remote)?, &|key, b, l, r| match key {
        "project" => fields(b, l, r, &|key, b, l, r| either(b, l, r, || format!("the song's {}", plain(key)))),
        "returns" => fields(b, l, r, &|key, b, l, r| either(b, l, r, || format!("the {key} return"))),
        "tracks" => by_id(b, l, r, &track),
        "patterns" | "sections" | "recorded_passes" => by_id(b, l, r, &|name, b, l, r| either(b, l, r, || name.into())),
        "arrangement" | "audio_clips" => by_track(b, l, r, remote),
        _ => either(b, l, r, || format!("the {}", plain(key))),
    })?;
    serde_json::from_value(merged.unwrap_or_default()).map_err(|e| e.to_string())
}

fn plain(key: &str) -> String {
    key.replace('_', " ")
}

fn track(name: &str, base: Option<Value>, local: Option<Value>, remote: Option<Value>) -> Merged {
    fields(base, local, remote, &|key, b, l, r| match key {
        "effects" => fields(b, l, r, &|key, b, l, r| either(b, l, r, || format!("the {} of {name}", plain(key)))),
        "patterns" => Ok(names(b, l, r)),
        _ => either(b, l, r, || format!("the {} of {name}", plain(key))),
    })
}

/// The side that changed, or the change both made.
fn settled(base: &Option<Value>, local: &Option<Value>, remote: &Option<Value>) -> Option<Option<Value>> {
    if local == remote || remote == base {
        Some(local.clone())
    } else if local == base {
        Some(remote.clone())
    } else {
        None
    }
}

fn either(base: Option<Value>, local: Option<Value>, remote: Option<Value>, what: impl Fn() -> String) -> Merged {
    settled(&base, &local, &remote).ok_or_else(what)
}

fn fields(
    base: Option<Value>,
    local: Option<Value>,
    remote: Option<Value>,
    each: &dyn Fn(&str, Option<Value>, Option<Value>, Option<Value>) -> Merged,
) -> Merged {
    if let Some(done) = settled(&base, &local, &remote) {
        return Ok(done);
    }
    let object = |value| match value {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let (mut base, mut local, mut remote) = (object(base), object(local), object(remote));
    let keys: std::collections::BTreeSet<String> = local.keys().chain(remote.keys()).cloned().collect();
    let mut merged = Map::new();
    for key in keys {
        if let Some(value) = each(&key, base.remove(&key), local.remove(&key), remote.remove(&key))? {
            merged.insert(key, value);
        }
    }
    Ok(Some(Value::Object(merged)))
}

fn list(value: Option<Value>) -> Vec<Value> {
    match value {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    }
}

fn text<'a>(item: &'a Value, key: &str) -> &'a str {
    item[key].as_str().unwrap_or_default()
}

/// Items with an `id`, in the shared order, followed by the ones added locally.
fn by_id(
    base: Option<Value>,
    local: Option<Value>,
    remote: Option<Value>,
    each: &dyn Fn(&str, Option<Value>, Option<Value>, Option<Value>) -> Merged,
) -> Merged {
    if let Some(done) = settled(&base, &local, &remote) {
        return Ok(done);
    }
    let (base, local, remote) = (list(base), list(local), list(remote));
    let ids = |items: &[Value]| items.iter().map(|item| text(item, "id").to_owned()).collect::<Vec<_>>();
    let find = |items: &[Value], id: &str| items.iter().find(|item| text(item, "id") == id).cloned();
    // Keep an order the user changed; otherwise use the shared one.
    let shared_by_all = |items: &[Value]| -> Vec<String> {
        ids(items).into_iter().filter(|id| [&base, &local, &remote].iter().all(|side| find(side, id).is_some())).collect()
    };
    let (first, second) = if shared_by_all(&local) != shared_by_all(&base) { (&local, &remote) } else { (&remote, &local) };
    let mut order = ids(first);
    for id in ids(second) {
        if !order.contains(&id) {
            order.push(id);
        }
    }
    let mut merged = Vec::new();
    for id in order {
        let (b, l, r) = (find(&base, &id), find(&local, &id), find(&remote, &id));
        let item = match settled(&b, &l, &r) {
            Some(done) => done,
            None => {
                let named = r.as_ref().or(l.as_ref()).map_or("", |item| text(item, "name"));
                let name = if named.is_empty() { id } else { named.to_owned() };
                // Removed on one side and changed on the other, or added twice.
                if b.is_none() || l.is_none() || r.is_none() {
                    return Err(name);
                }
                each(&name, b, l, r)?
            }
        };
        merged.extend(item);
    }
    Ok(Some(Value::Array(merged)))
}

/// Clips have no ids, so the clips of one track are kept together. The user's
/// list keeps its order, because the selection refers to positions in it.
fn by_track(base: Option<Value>, local: Option<Value>, remote: Option<Value>, song: &Project) -> Merged {
    if let Some(done) = settled(&base, &local, &remote) {
        return Ok(done);
    }
    let (base, mut merged, remote) = (list(base), list(local), list(remote));
    let on = |items: &[Value], track: &str| -> Option<Value> {
        Some(items.iter().filter(|clip| text(clip, "track") == track).cloned().collect())
    };
    let tracks: std::collections::BTreeSet<String> =
        base.iter().chain(&merged).chain(&remote).map(|clip| text(clip, "track").to_owned()).collect();
    for track in tracks {
        let mine = on(&merged, &track);
        let kept = either(on(&base, &track), mine.clone(), on(&remote, &track), || {
            let name = song.tracks.iter().find(|t| t.id == track).map_or(track.as_str(), |t| t.name.as_str());
            format!("the clips on {name}")
        })?;
        if kept != mine {
            merged.retain(|clip| text(clip, "track") != track);
            merged.extend(list(kept));
        }
    }
    Ok(Some(Value::Array(merged)))
}

/// A list of names: the shared one, with the names added and removed locally.
fn names(base: Option<Value>, local: Option<Value>, remote: Option<Value>) -> Option<Value> {
    let (base, local, mut merged) = (list(base), list(local), list(remote));
    merged.retain(|name| local.contains(name) || !base.contains(name));
    for name in local {
        if !base.contains(&name) && !merged.contains(&name) {
            merged.push(name);
        }
    }
    Some(Value::Array(merged))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{ArrangementSlot, Pattern, PianoRollPattern, TrackType};

    fn song() -> Project {
        let mut song = Project::default_project();
        let audio = song.add_track(TrackType::Audio);
        song.add_audio_clip(&audio, "take.wav", 1.0, 4.0);
        song
    }

    /// The agent edit that left the window behind: a new bass pattern, clip and sound.
    fn new_bass(song: &Project) -> Project {
        let mut next = song.clone();
        next.patterns.push(Pattern::PianoRoll(PianoRollPattern {
            id: "bass-2".into(), name: "Bass 2".into(), bars: 4, ticks_per_bar: 480, notes: vec![],
            legato: false, cc_events: vec![], pitch_bends: vec![], legato_overlap_ticks: 0,
            legato_max_gap_ticks: None, swing: None,
        }));
        next.tracks[1].patterns.push("bass-2".into());
        next.tracks[1].instrument = crate::project::Instrument::Soundfont { preset: 38, bank: 0, soundfont: None };
        next.arrangement.retain(|slot| slot.track != "t2");
        next.arrangement.push(ArrangementSlot {
            track: "t2".into(), pattern: "bass-2".into(), bar: 0, offset_ticks: 0, len_bars: Some(4), gain: 1.0,
        });
        next
    }

    fn same(a: &Project, b: &Project) -> bool {
        serde_json::to_value(a).unwrap() == serde_json::to_value(b).unwrap()
    }

    #[test]
    fn edits_to_different_parts_of_the_song_are_combined() {
        let base = song();
        let remote = new_bass(&base);
        let edits: [fn(&mut Project); 6] = [
            |p| p.move_audio_clip(0, 3.0),
            |p| p.tracks[0].volume = 0.4,
            |p| p.tracks[1].volume = 0.4,
            |p| p.project.bpm = 98.0,
            |p| p.arrangement.iter_mut().find(|s| s.track == "t1").unwrap().bar = 6,
            |p| { p.add_track(TrackType::Melodic); },
        ];
        for (i, edit) in edits.into_iter().enumerate() {
            let mut local = base.clone();
            edit(&mut local);
            let merged = merge(&base, &local, &remote).unwrap();
            let mut expected = remote.clone();
            edit(&mut expected);
            merged.validate().unwrap();
            let slots = |p: &Project| {
                let mut slots: Vec<_> = p.arrangement.iter().map(|s| (s.track.clone(), s.bar, s.pattern.clone())).collect();
                slots.sort();
                slots
            };
            assert_eq!(slots(&merged), slots(&expected), "edit {i}");
            let without_order = |p: &Project| Project { arrangement: vec![], ..p.clone() };
            assert!(same(&without_order(&merged), &without_order(&expected)), "edit {i}");
        }
    }

    #[test]
    fn an_edit_on_one_side_only_is_taken_whole() {
        let base = song();
        let changed = new_bass(&base);
        assert!(same(&merge(&base, &changed, &base).unwrap(), &changed));
        assert!(same(&merge(&base, &base, &changed).unwrap(), &changed));
        assert!(same(&merge(&base, &changed, &changed).unwrap(), &changed));
    }

    #[test]
    fn removals_are_kept_and_the_users_clip_order_stays() {
        let mut base = song();
        base.add_audio_clip("t3", "second.wav", 8.0, 1.0);
        let other = base.add_track(TrackType::Audio);
        base.add_audio_clip(&other, "theirs.wav", 0.0, 1.0);
        let mut local = base.clone();
        local.move_audio_clip(1, 9.0);
        let mut remote = base.clone();
        remote.audio_clips.retain(|c| c.track != other);
        remote.arrangement.retain(|s| s.track != "t2");
        let merged = merge(&base, &local, &remote).unwrap();
        let clips: Vec<_> = merged.audio_clips.iter().map(|c| (c.path.as_str(), c.start_sec)).collect();
        assert_eq!(clips, [("take.wav", 1.0), ("second.wav", 9.0)]);
        assert!(merged.arrangement.iter().all(|s| s.track != "t2"));
    }

    #[test]
    fn a_clash_names_what_both_sides_changed() {
        let base = song();
        let clash = |a: fn(&mut Project), b: fn(&mut Project)| {
            let (mut local, mut remote) = (base.clone(), base.clone());
            a(&mut local);
            b(&mut remote);
            merge(&base, &local, &remote).unwrap_err()
        };
        assert_eq!(clash(|p| p.project.bpm = 90.0, |p| p.project.bpm = 140.0), "the song's bpm");
        assert_eq!(clash(|p| p.tracks[1].volume = 0.2, |p| p.tracks[1].volume = 0.9), "the volume of Bass");
        assert_eq!(clash(|p| p.arrangement[1].bar = 4, |p| p.arrangement[1].bar = 8), "the clips on Bass");
        assert_eq!(clash(|p| { p.tracks.remove(1); }, |p| p.tracks[1].volume = 0.9), "Bass");
    }
}
