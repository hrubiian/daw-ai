//! daw-mcp: MCP server library — project store, editing tools, listening
//! analysis. The binary (`main.rs`) adds the rmcp stdio layer.

pub mod analysis;
pub mod arrangement;
pub mod audition;
pub mod context;
pub mod compose;
pub mod diff;
pub mod ensemble;
pub mod evidence;
pub mod groove;
pub mod groove_compare;
pub mod jam;
pub mod melody;
pub mod mix_analysis;
pub mod preferences;
pub mod reference;
pub mod render_budget;
pub(crate) mod render_cache;
pub mod snapshot;
pub mod sound_design;
pub mod sound_traits;
pub mod store;
pub mod synth_map;
pub mod tools;
mod track_review;

pub mod jobs;
