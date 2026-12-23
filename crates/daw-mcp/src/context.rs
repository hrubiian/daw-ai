//! Compact structured orientation (`inspect_context`) for agents:
//! session/document state, timing, scoped tracks/clips/patterns, pattern reuse,
//! musical comments, and explicit pagination cursors without raw plugin blobs.

use daw_core::{
    musical_time::TICKS_PER_BEAT,
    project::{format, Instrument, Pattern, Project, TempoPoint, TrackType},
    session::Response as SessionResponse,
};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

pub const DEFAULT_TRACK_LIMIT: usize = 8;
pub const MAX_TRACK_LIMIT: usize = 64;
pub const DEFAULT_COMMENT_LIMIT: usize = 12;
pub const MAX_COMMENT_LIMIT: usize = 64;

#[derive(Clone, Debug, Default)]
pub struct ContextFilter {
    pub track_ids: Option<Vec<String>>,
    pub start_bar: Option<u32>,
    pub end_bar: Option<u32>,
    pub track_offset: usize,
    pub track_limit: usize,
    pub comment_offset: usize,
    pub comment_limit: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct CompactContext {
    pub mode: &'static str,
    pub document: DocumentInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    pub project_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied_revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_status: Option<String>,
    pub loading_audio_resources: bool,
    pub errors: Vec<String>,
    pub playhead: PlayheadInfo,
    pub timing: TimingInfo,
    pub loop_region: LoopInfo,
    pub range: RangeInfo,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_track_ids: Vec<String>,
    pub tracks: Vec<CompactTrack>,
    pub tracks_page: PageCursor,
    pub patterns: Vec<CompactPattern>,
    pub comments: Vec<ScopedComment>,
    pub comments_page: CommentPageCursor,
    /// I2 · Active chord sounding at the left edge of the inspected passage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_chord_at_start: Option<daw_core::project::ChordChange>,
    /// I2 · Sections overlapping the inspected passage (including offscreen section starts).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<daw_core::project::SectionMarker>,
    /// I2 · Chord changes occurring inside the inspected passage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chords: Vec<daw_core::project::ChordChange>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DocumentInfo {
    pub name: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_generation: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PlayheadInfo {
    pub playing: bool,
    pub tick: u32,
    pub bar: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct TimingInfo {
    pub bpm: f64,
    pub meter: [u8; 2],
    pub ticks_per_bar: u32,
    pub ticks_per_quarter: u32,
    pub swing: f32,
    pub timing: f32,
    pub key: String,
    pub scale: String,
    pub tempo_points: Vec<TempoPoint>,
    pub total_tempo_points: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct LoopInfo {
    pub enabled: bool,
    pub start_bar: u32,
    pub end_bar: u32,
    #[serde(skip_serializing_if = "is_false")]
    pub punch_in: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub punch_out: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct RangeInfo {
    pub start_bar: Option<u32>,
    pub end_bar: Option<u32>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ClapSlotSummary {
    pub uid: String,
    pub id: String,
    pub role: &'static str,
    pub has_state: bool,
    #[serde(skip_serializing_if = "is_zero")]
    pub state_bytes: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct CompactClip {
    pub pattern: String,
    pub bar: u32,
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub offset_ticks: u32,
    pub len_bars: u32,
    #[serde(skip_serializing_if = "is_unity")]
    pub gain: f32,
}

#[derive(Clone, Debug, Serialize)]
pub struct CompactTrack {
    pub id: String,
    pub name: String,
    pub track_type: &'static str,
    pub instrument: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub clap_slots: Vec<ClapSlotSummary>,
    pub volume: f32,
    pub pan: f32,
    pub muted: bool,
    pub pattern_ids: Vec<String>,
    pub clips: Vec<CompactClip>,
    #[serde(skip_serializing_if = "is_zero")]
    pub audio_clips: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct CompactPattern {
    pub id: String,
    pub kind: &'static str,
    pub bars: u8,
    pub count: usize,
    pub reuse_clips: usize,
    pub used_by_tracks: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScopedComment {
    pub track_id: String,
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bar: Option<u32>,
    pub text: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct PageCursor {
    pub offset: usize,
    pub limit: usize,
    pub returned: usize,
    pub total: usize,
    pub next_offset: Option<usize>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CommentPageCursor {
    pub offset: usize,
    pub limit: usize,
    pub returned: usize,
    pub total: usize,
    pub omitted: usize,
    pub next_offset: Option<usize>,
}

fn is_false(v: &bool) -> bool { !*v }
fn is_zero(v: &usize) -> bool { *v == 0 }
fn is_zero_u32(v: &u32) -> bool { *v == 0 }
fn is_unity(v: &f32) -> bool { (*v - 1.0).abs() <= 1e-3 }

fn track_type_label(ty: TrackType) -> &'static str {
    match ty {
        TrackType::Drum => "drum",
        TrackType::Melodic => "melodic",
        TrackType::Audio => "audio",
    }
}

fn compact_instrument(inst: &Instrument) -> String {
    match inst {
        Instrument::Soundfont { preset, bank, .. } => format!("sf2 {bank}:{preset}"),
        Instrument::AudioFile { path } => {
            let name = Path::new(path).file_name().and_then(|s| s.to_str()).unwrap_or(path);
            format!("audio {name}")
        }
        Instrument::Sampler { pads } => format!("sampler({} pads)", pads.len()),
        Instrument::Clap(c) => format!("clap {}", c.id),
        Instrument::Sfz { path } => {
            let name = Path::new(path).file_name().and_then(|s| s.to_str()).unwrap_or(path);
            format!("sfz {name}")
        }
    }
}

fn pattern_bars_map(project: &Project) -> BTreeMap<&str, u32> {
    project
        .patterns
        .iter()
        .map(|p| (p.id(), p.bars().max(1)))
        .collect()
}

pub fn build_context(
    project: &Project,
    path: &Path,
    live: Option<&SessionResponse>,
    filter: &ContextFilter,
) -> Result<CompactContext, String> {
    if let (Some(s), Some(e)) = (filter.start_bar, filter.end_bar) {
        if e <= s {
            return Err(format!("invalid bar range [{s}, {e}): end_bar must be > start_bar"));
        }
    }
    let track_limit = if filter.track_limit == 0 {
        DEFAULT_TRACK_LIMIT
    } else {
        filter.track_limit.min(MAX_TRACK_LIMIT)
    };
    let comment_limit = if filter.comment_limit == 0 {
        DEFAULT_COMMENT_LIMIT
    } else {
        filter.comment_limit.min(MAX_COMMENT_LIMIT)
    };

    let tpb = project.ticks_per_bar();
    let project_hash = match live {
        Some(resp) => resp.project_hash.clone(),
        None => format::project_revision(project).map_err(|e| e.to_string())?,
    };

    let mut errors = Vec::new();
    if let Some(resp) = live {
        if let Some(err) = &resp.error {
            errors.push(format!("{}: {}", err.code, err.message));
        }
        let status = resp.engine_status.as_str();
        if status.starts_with("failed:")
            || status.starts_with("unavailable:")
            || status.starts_with("overloaded:")
        {
            errors.push(status.to_string());
        }
    }

    // Filter tempo points to requested bar range when provided.
    let start_tick = filter.start_bar.map(|b| u64::from(b) * u64::from(tpb));
    let end_tick = filter.end_bar.map(|b| u64::from(b) * u64::from(tpb));
    let tempo_points: Vec<TempoPoint> = project
        .tempo_changes
        .iter()
        .filter(|pt| {
            let t = u64::from(pt.tick);
            start_tick.is_none_or(|s| t >= s) && end_tick.is_none_or(|e| t < e)
        })
        .cloned()
        .collect();

    // Validate requested track_ids while keeping stable project order.
    let existing_ids: HashSet<&str> = project.tracks.iter().map(|t| t.id.as_str()).collect();
    let mut missing_track_ids = Vec::new();
    let requested_set: Option<HashSet<&str>> = filter.track_ids.as_ref().map(|ids| {
        let mut seen_missing = HashSet::new();
        for id in ids {
            if !existing_ids.contains(id.as_str()) && seen_missing.insert(id.as_str()) {
                missing_track_ids.push(id.clone());
            }
        }
        ids.iter().map(String::as_str).collect()
    });

    let matching_tracks: Vec<&daw_core::project::Track> = project
        .tracks
        .iter()
        .filter(|t| requested_set.as_ref().is_none_or(|set| set.contains(t.id.as_str())))
        .collect();
    let total_tracks = matching_tracks.len();
    let page_tracks: Vec<&daw_core::project::Track> = matching_tracks
        .iter()
        .skip(filter.track_offset)
        .take(track_limit)
        .copied()
        .collect();
    let tracks_next = if filter.track_offset + page_tracks.len() < total_tracks {
        Some(filter.track_offset + page_tracks.len())
    } else {
        None
    };

    let pat_bars = pattern_bars_map(project);
    let mut compact_tracks = Vec::with_capacity(page_tracks.len());
    let mut referenced_patterns: HashSet<&str> = HashSet::new();

    for t in &page_tracks {
        let mut clap_slots = Vec::new();
        if let Instrument::Clap(c) = &t.instrument {
            clap_slots.push(ClapSlotSummary {
                uid: c.uid.clone(),
                id: c.id.clone(),
                role: "instrument",
                has_state: c.state.as_ref().is_some_and(|s| !s.is_empty()),
                state_bytes: c.state.as_ref().map_or(0, String::len),
            });
        }
        for fx in &t.clap_fx {
            clap_slots.push(ClapSlotSummary {
                uid: fx.uid.clone(),
                id: fx.id.clone(),
                role: "fx",
                has_state: fx.state.as_ref().is_some_and(|s| !s.is_empty()),
                state_bytes: fx.state.as_ref().map_or(0, String::len),
            });
        }

        for pid in &t.patterns {
            referenced_patterns.insert(pid.as_str());
        }

        let mut clips: Vec<CompactClip> = project
            .arrangement
            .iter()
            .filter(|a| a.track == t.id)
            .filter_map(|a| {
                let len = a
                    .len_bars
                    .unwrap_or_else(|| pat_bars.get(a.pattern.as_str()).copied().unwrap_or(1))
                    .max(1);
                let clip_start = a.bar;
                let clip_end = a.bar.saturating_add(len).saturating_add(u32::from(a.offset_ticks > 0));
                if let Some(s) = filter.start_bar {
                    if clip_end <= s {
                        return None;
                    }
                }
                if let Some(e) = filter.end_bar {
                    if clip_start >= e {
                        return None;
                    }
                }
                referenced_patterns.insert(a.pattern.as_str());
                Some(CompactClip {
                    pattern: a.pattern.clone(),
                    bar: a.bar,
                    offset_ticks: a.offset_ticks,
                    len_bars: len,
                    gain: a.gain,
                })
            })
            .collect();
        clips.sort_by(|a, b| {
            a.bar
                .cmp(&b.bar)
                .then(a.offset_ticks.cmp(&b.offset_ticks))
                .then(a.pattern.cmp(&b.pattern))
        });

        let audio_clips = project.audio_clips.iter().filter(|c| c.track == t.id).count();

        compact_tracks.push(CompactTrack {
            id: t.id.clone(),
            name: t.name.clone(),
            track_type: track_type_label(t.track_type),
            instrument: compact_instrument(&t.instrument),
            clap_slots,
            volume: t.volume,
            pan: t.pan,
            muted: t.muted,
            pattern_ids: t.patterns.clone(),
            clips,
            audio_clips,
        });
    }

    // Whole-project pattern reuse index so agents always know before editing a shared pattern.
    let mut reuse_counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut pattern_tracks: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for slot in &project.arrangement {
        *reuse_counts.entry(slot.pattern.as_str()).or_insert(0) += 1;
        let list = pattern_tracks.entry(slot.pattern.as_str()).or_default();
        if !list.iter().any(|tid| tid == &slot.track) {
            list.push(slot.track.clone());
        }
    }
    for t in &project.tracks {
        for pid in &t.patterns {
            let list = pattern_tracks.entry(pid.as_str()).or_default();
            if !list.iter().any(|tid| tid == &t.id) {
                list.push(t.id.clone());
            }
        }
    }

    let filter_patterns = requested_set.is_some() || total_tracks > track_limit;
    let patterns: Vec<CompactPattern> = project
        .patterns
        .iter()
        .filter(|p| !filter_patterns || referenced_patterns.contains(p.id()))
        .map(|p| {
            let (kind, bars, count) = match p {
                Pattern::Step(sp) => ("step", (p.bars() as u8).max(1), sp.rows.len()),
                Pattern::PianoRoll(pr) => ("piano_roll", pr.bars, pr.notes.len()),
            };
            CompactPattern {
                id: p.id().to_string(),
                kind,
                bars,
                count,
                reuse_clips: reuse_counts.get(p.id()).copied().unwrap_or(0),
                used_by_tracks: pattern_tracks.remove(p.id()).unwrap_or_default(),
            }
        })
        .collect();

    // Scoped comments across all matching tracks (whole-track comments always apply;
    // bar-scoped comments apply when inside [start_bar, end_bar)).
    let mut all_comments = Vec::new();
    for t in &matching_tracks {
        let mut track_comments: Vec<_> = t
            .comments
            .iter()
            .filter(|c| match c.bar {
                None => true,
                Some(b) => {
                    filter.start_bar.is_none_or(|s| b >= s)
                        && filter.end_bar.is_none_or(|e| b < e)
                }
            })
            .collect();
        track_comments.sort_by_key(|c| (c.bar.is_some(), c.bar.unwrap_or(0)));
        for c in track_comments {
            let scope = match c.bar {
                None => "whole_track".to_string(),
                Some(b) => format!("bar {}", b + 1),
            };
            all_comments.push(ScopedComment {
                track_id: t.id.clone(),
                scope,
                bar: c.bar,
                text: c.text.clone(),
            });
        }
    }
    let total_comments = all_comments.len();
    let comments: Vec<ScopedComment> = all_comments
        .into_iter()
        .skip(filter.comment_offset)
        .take(comment_limit)
        .collect();
    let returned_comments = comments.len();
    let comments_next = if filter.comment_offset + returned_comments < total_comments {
        Some(filter.comment_offset + returned_comments)
    } else {
        None
    };
    let omitted_comments = total_comments.saturating_sub(returned_comments);

    // I2 · Passage sections & chords (active chord at left edge + overlapping/offscreen sections).
    let range_start_tick = filter.start_bar.unwrap_or(0).saturating_mul(tpb);
    let range_end_tick = filter
        .end_bar
        .unwrap_or_else(|| project.song_bars().max(1))
        .saturating_mul(tpb)
        .max(range_start_tick.saturating_add(1));
    let (active_chord_at_start, range_chords) =
        project.chords_in_range(range_start_tick, range_end_tick);
    let active_chord_at_start = active_chord_at_start.cloned();
    let chords: Vec<daw_core::project::ChordChange> = range_chords.into_iter().cloned().collect();
    let sections: Vec<daw_core::project::SectionMarker> = project
        .sections_overlapping(range_start_tick, range_end_tick)
        .into_iter()
        .cloned()
        .collect();

    let (mode, revision, applied_revision, engine_status, loading_audio_resources, playhead, project_directory, document_generation) =
        match live {
            Some(resp) => (
                "live",
                Some(resp.revision),
                Some(resp.applied_revision),
                Some(resp.engine_status.clone()),
                resp.loading_audio_resources,
                PlayheadInfo {
                    playing: resp.playing,
                    tick: resp.playback_tick,
                    bar: resp.playback_tick / tpb.max(1),
                },
                resp.project_directory.as_ref().map(|p| p.display().to_string()),
                resp.document_generation,
            ),
            None => (
                "offline",
                None,
                None,
                None,
                false,
                PlayheadInfo { playing: false, tick: 0, bar: 0 },
                path.parent().map(|p| p.display().to_string()),
                None,
            ),
        };

    Ok(CompactContext {
        mode,
        document: DocumentInfo {
            name: project.project.name.clone(),
            path: path.display().to_string(),
            project_directory,
            document_generation,
        },
        revision,
        project_hash,
        applied_revision,
        engine_status,
        loading_audio_resources,
        errors,
        playhead,
        timing: TimingInfo {
            bpm: project.project.bpm,
            meter: project.project.time_signature,
            ticks_per_bar: tpb,
            ticks_per_quarter: TICKS_PER_BEAT,
            swing: project.project.swing,
            timing: project.project.timing,
            key: project.project.key.clone(),
            scale: project.project.scale.clone(),
            tempo_points,
            total_tempo_points: project.tempo_changes.len(),
        },
        loop_region: LoopInfo {
            enabled: project.loop_region.enabled,
            start_bar: project.loop_region.start_bar,
            end_bar: project.loop_region.end_bar,
            punch_in: project.loop_region.punch_in,
            punch_out: project.loop_region.punch_out,
        },
        range: RangeInfo {
            start_bar: filter.start_bar,
            end_bar: filter.end_bar,
        },
        missing_track_ids,
        tracks: compact_tracks,
        tracks_page: PageCursor {
            offset: filter.track_offset,
            limit: track_limit,
            returned: page_tracks.len(),
            total: total_tracks,
            next_offset: tracks_next,
        },
        patterns,
        comments,
        comments_page: CommentPageCursor {
            offset: filter.comment_offset,
            limit: comment_limit,
            returned: returned_comments,
            total: total_comments,
            omitted: omitted_comments,
            next_offset: comments_next,
        },
        active_chord_at_start,
        sections,
        chords,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use daw_core::project::{ArrangementSlot, ClapSlot};

    #[test]
    fn compact_context_excludes_huge_plugin_state_and_stays_under_4kib_for_24_tracks() {
        let mut p = Project::default_project();
        p.project.name = "Big Session".into();
        p.project.time_signature = [7, 4];
        p.tempo_changes = vec![
            TempoPoint { tick: 0, bpm: 120.0, ramp: false },
            TempoPoint { tick: 840 * 4, bpm: 132.0, ramp: false },
            TempoPoint { tick: 840 * 12, bpm: 96.0, ramp: true },
        ];
        // Attach a 128 KiB CLAP plugin state blob to t2.
        let huge_blob = "A".repeat(128 * 1024);
        p.tracks[1].instrument = Instrument::Clap(ClapSlot {
            uid: "inst1".into(),
            path: "/usr/lib/clap/surge.clap".into(),
            id: "org.surge-synth-team.surge-xt".into(),
            state: Some(huge_blob),
            params: Default::default(),
        });
        // Share pattern p2 across two tracks and multiple bars to verify reuse reporting.
        p.arrangement.push(ArrangementSlot {
            track: "t2".into(),
            pattern: "p2".into(),
            bar: 4,
            len_bars: Some(2),
            offset_ticks: 0,
            gain: 1.0,
        });
        for i in 3..=24 {
            let tid = p.add_track(TrackType::Melodic);
            let t = p.tracks.iter_mut().find(|t| t.id == tid).unwrap();
            t.name = format!("Track {i}");
            t.set_comment(None, &format!("Keep track {i} balanced.")).unwrap();
            if i == 3 {
                t.set_comment(Some(4), "Bring in counter-melody at bar 5.").unwrap();
                t.set_comment(Some(10), "Fade out by bar 11.").unwrap();
            }
        }

        // Default page (8 tracks) on a 24-track project with a 128 KiB plugin blob.
        let ctx = build_context(&p, Path::new("/tmp/big.daw.json"), None, &ContextFilter::default()).unwrap();
        let json = serde_json::to_string(&ctx).unwrap();
        assert!(json.len() <= 4096, "expected <= 4 KiB compact page, got {} bytes:\n{json}", json.len());
        assert_eq!(ctx.timing.ticks_per_bar, 840);
        assert_eq!(ctx.timing.ticks_per_quarter, 120);
        assert_eq!(ctx.tracks_page.total, 24);
        assert_eq!(ctx.tracks_page.returned, 8);
        assert_eq!(ctx.tracks_page.next_offset, Some(8));
        assert!(ctx.tracks[1].clap_slots[0].has_state);
        assert_eq!(ctx.tracks[1].clap_slots[0].state_bytes, 128 * 1024);
        let p2 = ctx.patterns.iter().find(|pat| pat.id == "p2").unwrap();
        assert!(p2.reuse_clips >= 2, "pattern reuse must be reported: {p2:?}");
        assert!(ctx.comments_page.omitted > 0 && ctx.comments_page.next_offset == Some(12));

        // Range + track filtering + missing IDs + comment scoping.
        let scoped = build_context(
            &p,
            Path::new("/tmp/big.daw.json"),
            None,
            &ContextFilter {
                track_ids: Some(vec!["t3".into(), "does_not_exist".into(), "t2".into()]),
                start_bar: Some(4),
                end_bar: Some(8),
                track_offset: 0,
                track_limit: 8,
                comment_offset: 0,
                comment_limit: 1,
            },
        )
        .unwrap();
        // Project order preserved (t2 before t3), missing IDs reported explicitly.
        assert_eq!(
            scoped.tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["t2", "t3"]
        );
        assert_eq!(scoped.missing_track_ids, vec!["does_not_exist"]);
        // Tempo point at bar 4 (tick 3360) is inside [4, 8), bar 0 and bar 12 are outside.
        assert_eq!(scoped.timing.tempo_points.len(), 1);
        assert_eq!(scoped.timing.tempo_points[0].bpm, 132.0);
        assert_eq!(scoped.timing.total_tempo_points, 3);
        // Comment pagination: t3 has whole-track + bar 4 (bar 10 excluded by [4,8)).
        assert_eq!(scoped.comments_page.total, 2);
        assert_eq!(scoped.comments_page.returned, 1);
        assert_eq!(scoped.comments_page.omitted, 1);
        assert_eq!(scoped.comments_page.next_offset, Some(1));
        assert_eq!(scoped.comments[0].scope, "whole_track");

        // Second comment page returns bar 5 comment and clears next_offset.
        let page2 = build_context(
            &p,
            Path::new("/tmp/big.daw.json"),
            None,
            &ContextFilter {
                track_ids: Some(vec!["t3".into(), "t2".into()]),
                start_bar: Some(4),
                end_bar: Some(8),
                track_offset: 0,
                track_limit: 8,
                comment_offset: 1,
                comment_limit: 1,
            },
        )
        .unwrap();
        assert_eq!(page2.comments.len(), 1);
        assert_eq!(page2.comments[0].bar, Some(4));
        assert_eq!(page2.comments_page.next_offset, None);

        // Final track page boundary (offset 16..24).
        let last_tracks = build_context(
            &p,
            Path::new("/tmp/big.daw.json"),
            None,
            &ContextFilter {
                track_offset: 16,
                track_limit: 8,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(last_tracks.tracks.len(), 8);
        assert_eq!(last_tracks.tracks_page.next_offset, None);
    }
}
