//! Pure-Rust near-live jam DSP, Tier-0 intent compiler, horizon math, and band template.
//! Zero TUI, audio-device I/O, HTTP, or ML dependencies.

pub mod clock;
pub mod horizon;
pub mod template;
pub mod tier0;

pub use clock::{ClockEstimate, GrooveDensity, GrooveFeel, LiveClockEstimator};
pub use horizon::{
    forward_undo_edits, needs_horizon_extension, rebase_late_reply, target_bars, JamMode,
    HORIZON_BARS,
};
pub use template::{ensure_jam_band_tracks, JamRoleMap};
pub use tier0::{parse_tier0, starter_drum_mini, GrooveSnapshot, JamShadowState, Tier0Action};
