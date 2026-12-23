//! "AI ear" #2: arrangement shape — per-bar density + dynamic arc, so the agent
//! can tell a building, evolving piece from a flat static texture.

use daw_core::project::Project;
use std::path::Path;

const SPARK: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

fn spark_u32(vals: &[u32], max: u32) -> String {
    if max == 0 {
        return "·".repeat(vals.len());
    }
    vals.iter()
        .map(|&v| if v == 0 { '·' } else { SPARK[(v as usize * 7 / max as usize).min(7)] })
        .collect()
}

fn spark_db(vals: &[f32]) -> String {
    let aud: Vec<f32> = vals.iter().copied().filter(|d| *d > SILENT_DB).collect();
    let (lo, hi) = if aud.len() >= 2 {
        (aud.iter().copied().fold(f32::MAX, f32::min), aud.iter().copied().fold(f32::MIN, f32::max))
    } else {
        (SILENT_DB, 0.0)
    };
    let span = (hi - lo).max(1.0);
    vals.iter()
        .map(|&d| {
            if d <= SILENT_DB {
                '·'
            } else {
                SPARK[(((d - lo) / span * 7.0).round().clamp(0.0, 7.0)) as usize]
            }
        })
        .collect()
}

fn pattern_has_events(pat: &daw_core::project::Pattern) -> bool {
    match pat {
        daw_core::project::Pattern::Step(sp) => sp.rows.iter().any(|r| r.steps.iter().any(|&v| v > 0)),
        daw_core::project::Pattern::PianoRoll(pr) => !pr.notes.is_empty(),
    }
}

/// Convert a half-open audio interval `[start_sec, end_sec)` to `(start_bar, len_bars)`
/// by comparing against actual mapped bar boundaries under the project's meter and tempo map.
fn audio_interval_to_bar_span(project: &Project, start_sec: f64, end_sec: f64) -> Option<(u32, u32)> {
    let start_sec = start_sec.max(0.0);
    if !start_sec.is_finite() || !end_sec.is_finite() || end_sec <= start_sec {
        return None;
    }
    let tpb = project.ticks_per_bar();
    let bpm = project.project.bpm;
    let tc = &project.tempo_changes;
    let mut first: Option<u32> = None;
    let mut last_excl = 0u32;
    let max_bars = project.song_bars().saturating_add(256).max(512);
    for b in 0..max_bars {
        let Some(lo_tick) = b.checked_mul(tpb) else { break };
        let Some(hi_tick) = b.checked_add(1).and_then(|n| n.checked_mul(tpb)) else { break };
        let bar_lo = daw_core::musical_time::tick_to_seconds(bpm, tc, lo_tick);
        let bar_hi = daw_core::musical_time::tick_to_seconds(bpm, tc, hi_tick);
        if bar_lo >= end_sec {
            break;
        }
        if start_sec < bar_hi && end_sec > bar_lo {
            if first.is_none() {
                first = Some(b);
            }
            last_excl = b + 1;
        }
    }
    first.map(|s| (s, last_excl.saturating_sub(s).max(1)))
}

/// Collect `(start_bar, len_bars)` spans from both pattern clips (including sub-bar
/// offsets) and audio clips / legacy audio files mapped through the tempo map.
pub fn project_clip_spans(project: &Project) -> Vec<(u32, u32)> {
    let spb_steps = project.steps_per_bar();
    let tpb = project.ticks_per_bar();
    let mut slots: Vec<(u32, u32)> = project
        .arrangement
        .iter()
        .map(|s| {
            let len_bars = s.len_bars.unwrap_or_else(|| {
                project
                    .patterns
                    .iter()
                    .find(|p| p.id() == s.pattern)
                    .map(|p| p.bars_in(spb_steps))
                    .unwrap_or(1)
            }).max(1);
            let start_tick = s.bar.saturating_mul(tpb).saturating_add(s.offset_ticks);
            let end_tick = start_tick.saturating_add(len_bars.saturating_mul(tpb));
            let first_bar = start_tick / tpb;
            let end_bar = end_tick.div_ceil(tpb);
            (first_bar, end_bar.saturating_sub(first_bar).max(1))
        })
        .collect();
    for c in &project.audio_clips {
        let muted = project.tracks.iter().find(|t| t.id == c.track).is_some_and(|t| t.muted);
        if muted || c.gain <= 0.0 || c.len_sec <= 0.0 {
            continue;
        }
        if let Some(span) = audio_interval_to_bar_span(project, c.start_sec, c.start_sec + c.len_sec) {
            slots.push(span);
        }
    }
    for t in &project.tracks {
        if t.muted {
            continue;
        }
        if let daw_core::project::Instrument::AudioFile { path } = &t.instrument {
            if !path.is_empty() {
                if let Ok(dur) = daw_core::audio::wav_duration_sec(Path::new(path)) {
                    if let Some(span) = audio_interval_to_bar_span(project, 0.0, dur) {
                        slots.push(span);
                    }
                }
            }
        }
    }
    slots
}

/// Separate per-bar occupancy counts distinguishing total clip overlaps from
/// distinct unmuted tracks that carry playable placements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarOccupancy {
    /// Total clip spans covering each bar (counts multiple clips on one track separately).
    pub clip_overlaps: Vec<u32>,
    /// Distinct unmuted tracks with at least one playable (non-zero-gain, non-empty) placement per bar.
    pub active_tracks: Vec<u32>,
}

pub fn project_bar_occupancy(project: &Project, song_bars: u32) -> BarOccupancy {
    let slots = project_clip_spans(project);
    let clip_overlaps = bar_activity(&slots, song_bars);
    let tpb = project.ticks_per_bar();
    let bpm = project.project.bpm;
    let tc = &project.tempo_changes;
    let bar_bounds: Vec<(u32, u32, f64, f64)> = (0..song_bars)
        .map(|b| {
            let lo_t = b.saturating_mul(tpb);
            let hi_t = b.saturating_add(1).saturating_mul(tpb);
            (
                lo_t,
                hi_t,
                daw_core::musical_time::tick_to_seconds(bpm, tc, lo_t),
                daw_core::musical_time::tick_to_seconds(bpm, tc, hi_t),
            )
        })
        .collect();

    let mut active_tracks = vec![0u32; song_bars as usize];
    for track in &project.tracks {
        if track.muted {
            continue;
        }
        let pat_intervals: Vec<(u32, u32)> = daw_core::sequencer::engine::arranged_track_patterns(project, &track.id)
            .into_iter()
            .filter(|clip| clip.gain > 0.0 && clip.end > clip.start && pattern_has_events(clip.pattern))
            .map(|clip| (clip.start, clip.end))
            .collect();
        let loop_playable = project.arrangement.is_empty()
            && track
                .patterns
                .first()
                .and_then(|pid| project.patterns.iter().find(|p| p.id() == pid))
                .is_some_and(pattern_has_events);
        let mut audio_intervals: Vec<(f64, f64)> = project
            .audio_clips
            .iter()
            .filter(|c| c.track == track.id && c.gain > 0.0 && c.len_sec > 0.0)
            .map(|c| (c.start_sec.max(0.0), c.start_sec.max(0.0) + c.len_sec))
            .collect();
        if let daw_core::project::Instrument::AudioFile { path } = &track.instrument {
            if !path.is_empty() {
                if let Ok(dur) = daw_core::audio::wav_duration_sec(Path::new(path)) {
                    if dur > 0.0 {
                        audio_intervals.push((0.0, dur));
                    }
                }
            }
        }
        for (bi, &(lo_t, hi_t, lo_s, hi_s)) in bar_bounds.iter().enumerate() {
            let has_playable = loop_playable
                || pat_intervals.iter().any(|&(lo, hi)| lo < hi_t && hi > lo_t)
                || audio_intervals.iter().any(|&(lo, hi)| lo < hi_s && hi > lo_s);
            if has_playable {
                active_tracks[bi] += 1;
            }
        }
    }
    BarOccupancy {
        clip_overlaps,
        active_tracks,
    }
}

/// Whole-song arrangement report: clip overlaps, distinct active tracks,
/// measured audio activity / dynamic-arc sparkline, and structural findings.
pub fn arrangement_report(project: &Project, sf2: &Path) -> anyhow::Result<String> {
    let song_bars = project.song_bars();
    let occupancy = project_bar_occupancy(project, song_bars);

    // Dynamic arc: per-bar loudness from one whole-mix render (cached by revision).
    let rendered = crate::render_cache::render_cached(project, sf2, None)?;
    let (samples, sr) = (&rendered.0, rendered.1);
    let l: Vec<f32> = samples.iter().step_by(2).copied().collect();
    let r: Vec<f32> = samples.iter().skip(1).step_by(2).copied().collect();
    let rep = crate::analysis::analyze_with_timing(
        &l,
        &r,
        sr,
        project.project.bpm,
        project.project.time_signature,
        &project.tempo_changes,
    );
    let mut bar_db = vec![-120.0f32; song_bars.max(1) as usize];
    for (bar, d) in &rep.bar_rms_db {
        let i = (*bar as usize).saturating_sub(1);
        if i < bar_db.len() {
            bar_db[i] = *d;
        }
    }

    let findings = arc_findings(&bar_db, &occupancy.active_tracks);
    let max_clips = occupancy.clip_overlaps.iter().copied().max().unwrap_or(0);
    let max_tracks = occupancy.active_tracks.iter().copied().max().unwrap_or(0);
    let audible_bars = bar_db.iter().filter(|&&d| d > SILENT_DB).count();
    let tail_bars = bar_db
        .iter()
        .enumerate()
        .filter(|&(i, &d)| d > SILENT_DB && occupancy.active_tracks.get(i).copied().unwrap_or(0) == 0)
        .count();
    let mut s = format!(
        "arrangement: {song_bars} bars, {} tracks, {} clips\n",
        project.tracks.len(),
        project.arrangement.len() + project.audio_clips.len()
    );
    s.push_str(&format!(
        "clip overlaps (max {max_clips}/bar): {}\n",
        spark_u32(&occupancy.clip_overlaps, max_clips)
    ));
    s.push_str(&format!(
        "active tracks (max {max_tracks}/bar): {}\n",
        spark_u32(&occupancy.active_tracks, max_tracks)
    ));
    let tail_note = if tail_bars > 0 {
        format!(", {tail_bars} bar(s) held tail without new clip")
    } else {
        String::new()
    };
    s.push_str(&format!(
        "measured audio ({audible_bars}/{song_bars} bars audible{tail_note}): {}\n",
        spark_db(&bar_db)
    ));
    s.push_str(&format!("loudness (per-bar dBFS): {}\n", spark_db(&bar_db)));
    if findings.is_empty() {
        s.push_str("no structural issues: the arrangement builds/varies.\n");
    } else {
        s.push_str("\nfindings:\n");
        for f in &findings {
            s.push_str(&format!("  - {}\n", f.0));
        }
    }
    Ok(s)
}

/// A dynamics/structure observation about the whole song.
pub struct ArcFinding(pub String);

/// A song with less than this dynamic range (dB) across its non-silent bars is
/// flagged as a flat/static texture.
const FLAT_RANGE_DB: f32 = 3.0;
/// Bars quieter than this (dBFS) don't count toward the dynamic range.
const SILENT_DB: f32 = -60.0;

/// Active track count per bar `0..song_bars`, from arrangement clips given as
/// `(start_bar, len_bars)`.
pub fn bar_activity(slots: &[(u32, u32)], song_bars: u32) -> Vec<u32> {
    (0..song_bars)
        .map(|b| slots.iter().filter(|(s, len)| *s <= b && b < s + len).count() as u32)
        .collect()
}

/// Structural/dynamics findings from the per-bar loudness curve and density map.
pub fn arc_findings(bar_db: &[f32], activity: &[u32]) -> Vec<ArcFinding> {
    let mut out = Vec::new();

    // Flat dynamics: tiny loudness range across the audible bars.
    let audible: Vec<f32> = bar_db.iter().copied().filter(|d| *d > SILENT_DB).collect();
    if audible.len() >= 2 {
        let max = audible.iter().copied().fold(f32::MIN, f32::max);
        let min = audible.iter().copied().fold(f32::MAX, f32::min);
        let range = max - min;
        if range < FLAT_RANGE_DB {
            out.push(ArcFinding(format!(
                "flat: only {range:.1} dB of dynamic variation across {} bars \
                 (static texture — consider a build, breakdown, or section changes)",
                bar_db.len()
            )));
        }
    }

    // No intro build: full density already at the first bar.
    if let (Some(&first), Some(&max)) = (activity.first(), activity.iter().max()) {
        if max > 0 && first == max && activity.len() > 1 {
            out.push(ArcFinding(format!(
                "no intro build: all {max} tracks active from bar 1 \
                 (stagger entries for a build)"
            )));
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(f: &[ArcFinding]) -> String {
        f.iter().map(|x| x.0.clone()).collect::<Vec<_>>().join(" | ")
    }

    #[test]
    fn activity_counts_overlapping_clips_per_bar() {
        // two 4-bar clips both from bar 0 => 2 active every bar
        assert_eq!(bar_activity(&[(0, 4), (0, 4)], 4), vec![2, 2, 2, 2]);
    }

    #[test]
    fn activity_tracks_staggered_entries() {
        // clips entering at bars 0,1,2 (each 4 long) over a 4-bar span
        assert_eq!(bar_activity(&[(0, 4), (1, 4), (2, 4)], 4), vec![1, 2, 3, 3]);
    }

    #[test]
    fn flat_loudness_is_flagged_static() {
        let bar_db = vec![-20.0, -20.5, -19.8, -20.2]; // ~0.7 dB range
        let activity = vec![3, 3, 3, 3];
        let f = arc_findings(&bar_db, &activity);
        assert!(texts(&f).contains("flat"), "{}", texts(&f));
    }

    #[test]
    fn building_loudness_is_not_flagged_static() {
        let bar_db = vec![-30.0, -25.0, -20.0, -15.0]; // 15 dB build
        let activity = vec![1, 2, 3, 4];
        let f = arc_findings(&bar_db, &activity);
        assert!(!texts(&f).contains("flat"), "{}", texts(&f));
    }

    #[test]
    fn all_tracks_from_bar_zero_flags_no_intro() {
        let bar_db = vec![-18.0, -12.0, -20.0, -14.0]; // varied, so only the intro flag
        let activity = vec![4, 4, 4, 4]; // full density from the first bar
        let f = arc_findings(&bar_db, &activity);
        assert!(texts(&f).contains("no intro"), "{}", texts(&f));
    }

    #[test]
    fn staggered_entry_has_no_intro_flag() {
        let bar_db = vec![-24.0, -18.0, -14.0, -12.0];
        let activity = vec![1, 2, 3, 4]; // builds up
        let f = arc_findings(&bar_db, &activity);
        assert!(!texts(&f).contains("no intro"), "{}", texts(&f));
    }

    #[test]
    fn audio_clips_contribute_to_arrangement_activity() {
        let mut p = Project::default_project(); // 120 BPM => 2.0s per bar
        p.arrangement.clear();
        let tid = p.add_track(daw_core::project::TrackType::Audio);
        p.add_audio_clip(&tid, "solo.wav", 4.0, 4.0); // bars 2..4
        let spans = project_clip_spans(&p);
        let act = bar_activity(&spans, 6);
        assert_eq!(act, vec![0, 0, 1, 1, 0, 0]);
    }

    #[test]
    fn occupancy_separates_clip_overlaps_from_distinct_playable_tracks_across_tempo_map() {
        use daw_core::project::{ArrangementSlot, Note, Pattern, PianoRollPattern, TempoPoint};
        let mut p = Project::default_project();
        p.project.bpm = 120.0;
        p.project.time_signature = [4, 4];
        // Step 120 -> 60 BPM at tick 1920 (bar 4 = 8.0 s, bar 5 = 12.0 s, bar 6 = 16.0 s).
        p.tempo_changes = vec![TempoPoint { tick: 1920, bpm: 60.0, ramp: false }];
        p.patterns.push(Pattern::PianoRoll(PianoRollPattern {
            id: "empty".into(), name: "Empty".into(), bars: 2, ticks_per_bar: 480,
            notes: vec![], legato: false, cc_events: vec![], pitch_bends: vec![],
            legato_overlap_ticks: 0, legato_max_gap_ticks: None, swing: None,
        }));
        p.patterns.push(Pattern::PianoRoll(PianoRollPattern {
            id: "note1".into(), name: "Note1".into(), bars: 2, ticks_per_bar: 480,
            notes: vec![Note { pitch: 60, tick: 0, duration: 120, vel: 90 }],
            legato: false, cc_events: vec![], pitch_bends: vec![],
            legato_overlap_ticks: 0, legato_max_gap_ticks: None, swing: None,
        }));
        p.tracks[0].muted = true; // t1 muted
        p.tracks[1].patterns.extend(["empty".into(), "note1".into()]);
        p.arrangement = vec![
            // Muted track clip on bar 0..1 -> counts in clip_overlaps, NOT in active_tracks.
            ArrangementSlot { track: "t1".into(), pattern: "p1".into(), bar: 0, offset_ticks: 0, len_bars: Some(1), gain: 1.0 },
            // Two overlapping clips on ONE track (t2) covering bar 0..2 -> clip_overlaps +2, active_tracks +1!
            ArrangementSlot { track: "t2".into(), pattern: "note1".into(), bar: 0, offset_ticks: 0, len_bars: Some(2), gain: 1.0 },
            ArrangementSlot { track: "t2".into(), pattern: "note1".into(), bar: 0, offset_ticks: 120, len_bars: Some(1), gain: 1.0 },
            // Empty-note clip at bar 2 -> NOT playable in active_tracks.
            ArrangementSlot { track: "t2".into(), pattern: "empty".into(), bar: 2, offset_ticks: 0, len_bars: Some(1), gain: 1.0 },
            // Zero-gain clip at bar 3 -> NOT playable in active_tracks.
            ArrangementSlot { track: "t2".into(), pattern: "note1".into(), bar: 3, offset_ticks: 0, len_bars: Some(1), gain: 0.0 },
        ];
        // Audio track clip [8.0, 12.0) = bar 4 only under 120->60 BPM step (exact half-open end at bar 5).
        let audio_id = p.add_track(daw_core::project::TrackType::Audio);
        p.add_audio_clip(&audio_id, "bed.wav", 8.0, 4.0);
        // Zero-gain audio clip at bar 5 -> excluded.
        let z_idx = p.add_audio_clip(&audio_id, "muted.wav", 12.0, 4.0);
        p.set_audio_clip_gain(z_idx, 0.0);

        let occ = project_bar_occupancy(&p, 6);
        // Bar 0: muted t1 + two overlapping t2 clips = 3 clip overlaps, but only 1 distinct active track (t2).
        assert_eq!(occ.clip_overlaps[0], 3);
        assert_eq!(occ.active_tracks[0], 1);
        // Bar 1: t2 bar 0..2 + t2 0+120t spilling into bar 1 = 2 clip overlaps, 1 active track.
        assert_eq!(occ.clip_overlaps[1], 2);
        assert_eq!(occ.active_tracks[1], 1);
        // Bar 2 (empty pattern) & Bar 3 (zero-gain): 0 active tracks.
        assert_eq!(occ.active_tracks[2], 0);
        assert_eq!(occ.active_tracks[3], 0);
        // Bar 4: [8.0, 12.0) audio clip covers bar 4 only. Bar 5 (exact end boundary + zero-gain): 0.
        assert_eq!(occ.active_tracks[4], 1);
        assert_eq!(occ.active_tracks[5], 0);
    }
}
