//! Music CI, slice B: semantic musical diff. Describes the *musical* changes
//! between two project versions (added tracks, volume/instrument/effect edits,
//! note-count changes, arrangement moves) rather than a JSON line-diff.

use daw_core::project::{Instrument, Pattern, Project, Track};

fn instrument_label(i: &Instrument) -> String {
    match i {
        Instrument::Soundfont { preset, bank, .. } => format!("sf {bank}:{preset}"),
        Instrument::Sampler { pads } => format!("sampler ({} pads)", pads.len()),
        Instrument::AudioFile { .. } => "audio".into(),
        Instrument::Clap(_) => "clap".into(),
        Instrument::Sfz { path } => format!("sfz ({})", std::path::Path::new(path).file_name().and_then(|s| s.to_str()).unwrap_or(path)),
    }
}

fn changed(a: f32, b: f32) -> bool {
    (a - b).abs() > 1e-6
}

fn diff_meta(o: &Project, n: &Project, out: &mut Vec<String>) {
    let (om, nm) = (&o.project, &n.project);
    if changed(om.bpm as f32, nm.bpm as f32) {
        out.push(format!("tempo: {:.0} -> {:.0} bpm", om.bpm, nm.bpm));
    }
    if om.time_signature != nm.time_signature {
        out.push(format!(
            "time signature: {}/{} -> {}/{}",
            om.time_signature[0], om.time_signature[1], nm.time_signature[0], nm.time_signature[1]
        ));
    }
    if o.tempo_changes != n.tempo_changes {
        out.push(format!(
            "tempo changes: {} -> {} points",
            o.tempo_changes.len(),
            n.tempo_changes.len()
        ));
    }
    if om.key != nm.key || om.scale != nm.scale {
        out.push(format!("key: {} {} -> {} {}", om.key, om.scale, nm.key, nm.scale));
    }
    for (name, a, b) in [
        ("swing", om.swing, nm.swing),
        ("humanize", om.humanize, nm.humanize),
        ("timing", om.timing, nm.timing),
    ] {
        if changed(a, b) {
            out.push(format!("{name}: {a:.2} -> {b:.2}"));
        }
    }
}

fn diff_track_fields(o: &Track, n: &Track, out: &mut Vec<String>) {
    let who = &n.name;
    if o.name != n.name {
        out.push(format!("track {}: renamed \"{}\" -> \"{}\"", o.id, o.name, n.name));
    }
    if changed(o.volume, n.volume) {
        out.push(format!("{who}: volume {:.2} -> {:.2}", o.volume, n.volume));
    }
    if changed(o.pan, n.pan) {
        out.push(format!("{who}: pan {:+.2} -> {:+.2}", o.pan, n.pan));
    }
    if o.muted != n.muted {
        out.push(format!("{who}: {}", if n.muted { "muted" } else { "unmuted" }));
    }
    let (ol, nl) = (instrument_label(&o.instrument), instrument_label(&n.instrument));
    if ol != nl {
        out.push(format!("{who}: instrument {ol} -> {nl}"));
    }
    if changed(o.tuning_cents, n.tuning_cents) {
        out.push(format!("{who}: tuning {:+.0}c -> {:+.0}c", o.tuning_cents, n.tuning_cents));
    }
    if o.volume_automation.len() != n.volume_automation.len()
        || o.volume_automation
            .iter()
            .zip(&n.volume_automation)
            .any(|(a, b)| a.tick != b.tick || changed(a.gain, b.gain))
    {
        out.push(format!(
            "{who}: volume_automation {} -> {} points",
            o.volume_automation.len(),
            n.volume_automation.len()
        ));
        for p in &o.volume_automation {
            match n.volume_automation.iter().find(|q| q.tick == p.tick) {
                None => out.push(format!("{who}: automation @tick {} removed (was {:.2})", p.tick, p.gain)),
                Some(q) if changed(p.gain, q.gain) => out.push(format!(
                    "{who}: automation @tick {} {:.2} -> {:.2}",
                    p.tick, p.gain, q.gain
                )),
                _ => {}
            }
        }
        for q in &n.volume_automation {
            if !o.volume_automation.iter().any(|p| p.tick == q.tick) {
                out.push(format!("{who}: automation @tick {} added ({:.2})", q.tick, q.gain));
            }
        }
    }
    for (name, a, b) in [
        ("reverb", o.effects.reverb, n.effects.reverb),
        ("chorus", o.effects.chorus, n.effects.chorus),
        ("cutoff", o.effects.cutoff, n.effects.cutoff),
        ("resonance", o.effects.resonance, n.effects.resonance),
        ("send_delay", o.effects.send_delay, n.effects.send_delay),
        ("drive", o.effects.drive, n.effects.drive),
    ] {
        if changed(a, b) {
            out.push(format!("{who}: {name} {a:.2} -> {b:.2}"));
        }
    }
}

fn diff_tracks(old: &Project, new: &Project, out: &mut Vec<String>) {
    for n in &new.tracks {
        if !old.tracks.iter().any(|o| o.id == n.id) {
            out.push(format!("added track \"{}\" ({})", n.name, instrument_label(&n.instrument)));
        }
    }
    for o in &old.tracks {
        match new.tracks.iter().find(|n| n.id == o.id) {
            None => out.push(format!("removed track \"{}\"", o.name)),
            Some(n) => diff_track_fields(o, n, out),
        }
    }
}

fn active_steps(p: &Pattern) -> usize {
    match p {
        Pattern::Step(s) => s.rows.iter().flat_map(|r| &r.steps).filter(|&&v| v != 0).count(),
        _ => 0,
    }
}

fn fmt_bar_tick(tick: u32, tpb: u32) -> String {
    let tpb = tpb.max(1);
    format!("bar {}+{}t", tick / tpb + 1, tick % tpb)
}

fn diff_piano_roll_contents(
    name: &str,
    a: &daw_core::project::PianoRollPattern,
    b: &daw_core::project::PianoRollPattern,
    out: &mut Vec<String>,
) {
    let tpb = b.ticks_per_bar.max(1);
    if a.notes.len() != b.notes.len() {
        out.push(format!(
            "pattern \"{name}\": {} -> {} notes",
            a.notes.len(),
            b.notes.len()
        ));
    }
    // Position-aware note diff (catches equal note counts with different pitches/vel/dur!).
    let mut a_sorted = a.notes.clone();
    let mut b_sorted = b.notes.clone();
    a_sorted.sort_by_key(|n| (n.tick, n.pitch, n.duration, n.vel));
    b_sorted.sort_by_key(|n| (n.tick, n.pitch, n.duration, n.vel));
    if a_sorted != b_sorted {
        if a_sorted.len() == b_sorted.len() {
            for (na, nb) in a_sorted.iter().zip(&b_sorted) {
                if na != nb {
                    out.push(format!(
                        "pattern \"{name}\": note @{} pitch {} -> {}, vel {} -> {}, dur {} -> {}",
                        fmt_bar_tick(nb.tick, tpb),
                        na.pitch,
                        nb.pitch,
                        na.vel,
                        nb.vel,
                        na.duration,
                        nb.duration
                    ));
                }
            }
        } else {
            for na in &a_sorted {
                if !b_sorted.contains(na) {
                    out.push(format!(
                        "pattern \"{name}\": removed note @{} pitch {} vel {} dur {}",
                        fmt_bar_tick(na.tick, tpb),
                        na.pitch,
                        na.vel,
                        na.duration
                    ));
                }
            }
            for nb in &b_sorted {
                if !a_sorted.contains(nb) {
                    out.push(format!(
                        "pattern \"{name}\": added note @{} pitch {} vel {} dur {}",
                        fmt_bar_tick(nb.tick, tpb),
                        nb.pitch,
                        nb.vel,
                        nb.duration
                    ));
                }
            }
        }
    }
    if a.legato != b.legato {
        out.push(format!(
            "pattern \"{name}\": legato {}",
            if b.legato { "on" } else { "off" }
        ));
    }
    if a.cc_events != b.cc_events {
        if a.cc_events.len() != b.cc_events.len() {
            out.push(format!(
                "pattern \"{name}\": {} -> {} CC events",
                a.cc_events.len(),
                b.cc_events.len()
            ));
        }
        for ca in &a.cc_events {
            match b.cc_events.iter().find(|cb| cb.tick == ca.tick && cb.cc == ca.cc) {
                None => out.push(format!(
                    "pattern \"{name}\": removed CC{} @{} (was {})",
                    ca.cc,
                    fmt_bar_tick(ca.tick, tpb),
                    ca.value
                )),
                Some(cb) if cb.value != ca.value => out.push(format!(
                    "pattern \"{name}\": CC{} @{} {} -> {}",
                    ca.cc,
                    fmt_bar_tick(ca.tick, tpb),
                    ca.value,
                    cb.value
                )),
                _ => {}
            }
        }
        for cb in &b.cc_events {
            if !a.cc_events.iter().any(|ca| ca.tick == cb.tick && ca.cc == cb.cc) {
                out.push(format!(
                    "pattern \"{name}\": added CC{} @{} = {}",
                    cb.cc,
                    fmt_bar_tick(cb.tick, tpb),
                    cb.value
                ));
            }
        }
    }
    if a.pitch_bends != b.pitch_bends {
        for pa in &a.pitch_bends {
            match b.pitch_bends.iter().find(|pb| pb.tick == pa.tick) {
                None => out.push(format!(
                    "pattern \"{name}\": removed pitch_bend @{} (was {:+.0}c)",
                    fmt_bar_tick(pa.tick, tpb),
                    pa.cents
                )),
                Some(pb) if changed(pa.cents, pb.cents) => out.push(format!(
                    "pattern \"{name}\": pitch_bend @{} {:+.0}c -> {:+.0}c",
                    fmt_bar_tick(pa.tick, tpb),
                    pa.cents,
                    pb.cents
                )),
                _ => {}
            }
        }
        for pb in &b.pitch_bends {
            if !a.pitch_bends.iter().any(|pa| pa.tick == pb.tick) {
                out.push(format!(
                    "pattern \"{name}\": added pitch_bend @{} {:+.0}c",
                    fmt_bar_tick(pb.tick, tpb),
                    pb.cents
                ));
            }
        }
    }
}

fn diff_patterns(old: &Project, new: &Project, out: &mut Vec<String>) {
    for n in &new.patterns {
        if !old.patterns.iter().any(|o| o.id() == n.id()) {
            out.push(format!("added pattern \"{}\"", n.name()));
        }
    }
    for o in &old.patterns {
        let Some(n) = new.patterns.iter().find(|x| x.id() == o.id()) else {
            out.push(format!("removed pattern \"{}\"", o.name()));
            continue;
        };
        match (o, n) {
            (Pattern::PianoRoll(a), Pattern::PianoRoll(b)) => {
                diff_piano_roll_contents(n.name(), a, b, out);
            }
            (Pattern::Step(_), Pattern::Step(_)) => {
                let (a, b) = (active_steps(o), active_steps(n));
                if a != b {
                    out.push(format!("pattern \"{}\": {a} -> {b} active steps", n.name()));
                }
            }
            _ => out.push(format!("pattern \"{}\": type changed", n.name())),
        }
    }
}

fn diff_arrangement(old: &Project, new: &Project, out: &mut Vec<String>) {
    let key = |s: &daw_core::project::ArrangementSlot| (s.track.clone(), s.pattern.clone());
    for n in &new.arrangement {
        match old.arrangement.iter().find(|o| key(o) == key(n)) {
            None => out.push(format!("clip: added {} on {} @bar {}", n.pattern, n.track, n.bar + 1)),
            Some(o) => {
                if o.bar != n.bar {
                    out.push(format!("clip {} on {}: moved bar {} -> {}", n.pattern, n.track, o.bar + 1, n.bar + 1));
                }
                if o.len_bars != n.len_bars {
                    out.push(format!("clip {} on {}: length {:?} -> {:?}", n.pattern, n.track, o.len_bars, n.len_bars));
                }
                if changed(o.gain, n.gain) {
                    out.push(format!("clip {} on {}: gain {:.2} -> {:.2}", n.pattern, n.track, o.gain, n.gain));
                }
            }
        }
    }
    for o in &old.arrangement {
        if !new.arrangement.iter().any(|n| key(n) == key(o)) {
            out.push(format!("clip: removed {} on {}", o.pattern, o.track));
        }
    }
}

/// Readable list of musical changes from `old` to `new`; a single
/// "no musical changes" line when the two are musically identical.
pub fn diff_projects(old: &Project, new: &Project) -> Vec<String> {
    let mut out = Vec::new();
    diff_meta(old, new, &mut out);
    diff_tracks(old, new, &mut out);
    diff_patterns(old, new, &mut out);
    diff_arrangement(old, new, &mut out);
    if out.is_empty() {
        out.push("no musical changes".into());
    }
    out
}

/// Structured diff report supporting blind-voting redaction (H4). When
/// `blind` is true, identifying differences (pattern names, pitch directions,
/// labels, before/after values) are withheld until a listener choice is recorded.
pub fn diff_projects_structured(old: &Project, new: &Project, blind: bool) -> serde_json::Value {
    if blind {
        return serde_json::json!({
            "blind": true,
            "differences_hidden": true,
            "changes": [],
            "message": "Identifying musical differences are hidden during blind voting; record the listener's choice before revealing details.",
        });
    }
    let changes = diff_projects(old, new);
    let identical = changes.len() == 1 && changes[0] == "no musical changes";
    serde_json::json!({
        "blind": false,
        "differences_hidden": false,
        "identical": identical,
        "changes": changes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use daw_core::project::{Note, Pattern, Project, TrackType};

    fn base() -> Project {
        Project::default_project()
    }

    fn contains(v: &[String], needle: &str) -> bool {
        v.iter().any(|s| s.contains(needle))
    }

    #[test]
    fn identical_projects_report_no_changes() {
        let p = base();
        assert_eq!(diff_projects(&p, &p.clone()), vec!["no musical changes".to_string()]);
    }

    #[test]
    fn tempo_change_reported() {
        let old = base();
        let mut new = old.clone();
        new.project.bpm = old.project.bpm + 10.0;
        assert!(contains(&diff_projects(&old, &new), "tempo"), "{:?}", diff_projects(&old, &new));
    }

    #[test]
    fn added_track_reported() {
        let old = base();
        let mut new = old.clone();
        new.add_track(TrackType::Melodic);
        assert!(contains(&diff_projects(&old, &new), "added track"), "{:?}", diff_projects(&old, &new));
    }

    #[test]
    fn volume_change_reported() {
        let old = base();
        let mut new = old.clone();
        new.set_track_volume("t2", 1.5);
        let d = diff_projects(&old, &new);
        assert!(contains(&d, "volume"), "{d:?}");
    }

    #[test]
    fn notes_added_reported() {
        let old = base();
        let mut new = old.clone();
        for pat in &mut new.patterns {
            if let Pattern::PianoRoll(pr) = pat {
                if pr.id == "p2" {
                    pr.notes.push(Note { pitch: 60, tick: 960, duration: 120, vel: 80 });
                }
            }
        }
        assert!(contains(&diff_projects(&old, &new), "notes"), "{:?}", diff_projects(&old, &new));
    }

    #[test]
    fn equal_note_count_pitch_change_cc_bend_automation_and_blind_redaction() {
        use daw_core::project::{CcPoint, PitchBendPoint, VolumePoint};
        let mut old = base();
        if let Pattern::PianoRoll(pr) = &mut old.patterns[1] {
            pr.cc_events.push(CcPoint { tick: 0, cc: 64, value: 0 });
            pr.pitch_bends.push(PitchBendPoint { tick: 120, cents: 0.0 });
        }
        old.tracks[1].volume_automation.push(VolumePoint { tick: 0, gain: 0.8 });

        let mut new = old.clone();
        // Keep exact same note count, CC count, bend count, and automation count — change values!
        if let Pattern::PianoRoll(pr) = &mut new.patterns[1] {
            pr.notes[0].pitch += 5;
            pr.cc_events[0].value = 127;
            pr.pitch_bends[0].cents = 150.0;
        }
        new.tracks[1].volume_automation[0].gain = 1.1;

        let d = diff_projects(&old, &new);
        assert!(contains(&d, "pitch "), "must detect equal-count pitch change: {d:?}");
        assert!(contains(&d, "CC64") && contains(&d, "0 -> 127"), "must detect CC value change: {d:?}");
        assert!(contains(&d, "pitch_bend") && contains(&d, "+150c"), "must detect bend change: {d:?}");
        assert!(contains(&d, "automation @tick 0 0.80 -> 1.10"), "must detect automation value change: {d:?}");

        // Blind mode hides all identifying differences.
        let blind = diff_projects_structured(&old, &new, true);
        assert_eq!(blind["blind"], true);
        assert_eq!(blind["differences_hidden"], true);
        assert!(blind["changes"].as_array().unwrap().is_empty());
        let blind_str = serde_json::to_string(&blind).unwrap();
        assert!(!blind_str.contains("CC64") && !blind_str.contains("+150c"));
    }
}
