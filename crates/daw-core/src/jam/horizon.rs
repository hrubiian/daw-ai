//! Horizon window calculation, late-reply rebasing, and forward-only undo edits.

use crate::composition::Part;
use crate::jam::tier0::GrooveSnapshot;
use crate::project::LoopRegion;
use crate::session::Edit;
use serde::{Deserialize, Serialize};

pub const HORIZON_BARS: u32 = 16;
const EXTEND_THRESHOLD_BARS: u32 = 6;
const MAX_COMPOSE_SPAN: u32 = 63;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JamMode {
    Linear,
    Loop,
}

/// Compute the 1-based inclusive `[first, last]` bar range for `Edit::Compose`.
///
/// `current_bar` is zero-based (display bar `current_bar + 1` is currently playing),
/// so in `JamMode::Linear` the next unplayed bar is `current_bar + 2`.
pub fn target_bars(mode: JamMode, current_bar: u32, loop_region: &LoopRegion) -> [u32; 2] {
    match mode {
        JamMode::Linear => {
            let first = current_bar.saturating_add(2);
            let last = first.saturating_add(HORIZON_BARS - 1);
            [first, last]
        }
        JamMode::Loop => {
            let first = loop_region.start_bar.saturating_add(1);
            let last = loop_region
                .end_bar
                .max(first)
                .min(first.saturating_add(MAX_COMPOSE_SPAN));
            [first, last]
        }
    }
}

pub fn needs_horizon_extension(playhead_bar: u32, arranged_end_bar: u32) -> bool {
    arranged_end_bar.saturating_sub(playhead_bar) <= EXTEND_THRESHOLD_BARS
}

pub fn rebase_late_reply(
    reply_user_gen: u64,
    latest_user_gen: u64,
    mode: JamMode,
    new_current_bar: u32,
    loop_region: &LoopRegion,
) -> Option<[u32; 2]> {
    if reply_user_gen < latest_user_gen {
        None
    } else {
        Some(target_bars(mode, new_current_bar, loop_region))
    }
}

/// Restore `prev` strictly on future bars starting at 1-based `current_bar + 1`
/// through `horizon_end` (inclusive), never mutating `1..=current_bar`.
///
/// Note: unlike `target_bars` (which takes a 0-based playhead bar), `current_bar`
/// here is the 1-based last played bar `B`, so `Edit::ComposeHorizon` targets
/// `[B + 1, horizon_end]` and `Edit::Swing` targets 0-based `[B, horizon_end)`.
pub fn forward_undo_edits(
    prev: &GrooveSnapshot,
    current_bar: u32,
    horizon_end: u32,
) -> Vec<Edit> {
    let start = current_bar.saturating_add(1);
    if start > horizon_end {
        return Vec::new();
    }
    let end = horizon_end.min(start.saturating_add(MAX_COMPOSE_SPAN));
    vec![
        Edit::ComposeHorizon {
            bars: [start, end],
            parts: vec![Part {
                track: prev.drum_track_id.clone(),
                rhythm: None,
                mini: Some(prev.drum_mini.clone()),
                root: None,
                scale: None,
                vel: Some(96),
                humanize: None,
                follow: None,
                replace: true,
            }],
        },
        Edit::Swing {
            track_id: Some(prev.drum_track_id.clone()),
            start_bar: start - 1,
            end_bar: end,
            swing: prev.drum_swing.clamp(0.0, 1.0),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_horizon_never_mutates_played_bars_and_rebases_late_replies() {
        let loop_off = LoopRegion::default();
        assert_eq!(target_bars(JamMode::Linear, 6, &loop_off), [8, 23]);
        assert_eq!(
            rebase_late_reply(5, 5, JamMode::Linear, 8, &loop_off),
            Some([10, 25])
        );
        assert_eq!(
            rebase_late_reply(4, 5, JamMode::Linear, 8, &loop_off),
            None
        );

        assert!(needs_horizon_extension(10, 16));
        assert!(needs_horizon_extension(11, 16));
        assert!(!needs_horizon_extension(9, 16));

        let prev = GrooveSnapshot {
            drum_track_id: "t_drums".into(),
            drum_mini: "bd*4, ~ sd ~ sd, hh*8".into(),
            drum_swing: 0.12,
        };
        let edits = forward_undo_edits(&prev, 7, 23);
        assert!(!edits.is_empty());
        match &edits[0] {
            Edit::ComposeHorizon { bars, parts } => {
                assert_eq!(*bars, [8, 23]);
                assert_eq!(parts[0].track, "t_drums");
                assert_eq!(parts[0].mini.as_deref(), Some("bd*4, ~ sd ~ sd, hh*8"));
                assert!(parts[0].replace);
            }
            other => panic!("expected Edit::ComposeHorizon, got {other:?}"),
        }
        if let Some(Edit::Swing {
            track_id,
            start_bar,
            end_bar,
            swing,
        }) = edits.get(1)
        {
            assert_eq!(track_id.as_deref(), Some("t_drums"));
            assert_eq!((*start_bar, *end_bar), (7, 23));
            assert!((*swing - 0.12).abs() < 1e-6);
        } else {
            panic!("expected Edit::Swing following Edit::ComposeHorizon, got {edits:?}");
        }

        assert!(forward_undo_edits(&prev, 23, 23).is_empty());
    }

    #[test]
    fn loop_mode_targets_one_based_inclusive_loop_region() {
        let loop_on = LoopRegion {
            start_bar: 4,
            end_bar: 8,
            enabled: true,
            punch_in: false,
            punch_out: false,
        };
        assert_eq!(target_bars(JamMode::Loop, 6, &loop_on), [5, 8]);
        assert_eq!(
            rebase_late_reply(3, 3, JamMode::Loop, 7, &loop_on),
            Some([5, 8])
        );
        assert_eq!(rebase_late_reply(2, 3, JamMode::Loop, 7, &loop_on), None);
    }
}
