//! G2 · Structured evidence scoping shared across symbolic (`melody.rs`),
//! scheduled (`groove_compare.rs`), rendered (`mix_analysis.rs`), and reference
//! listening (`reference.rs`) analyzers.

use serde::{Deserialize, Serialize};

/// Epistemic source of an observation — keeps written notes, scheduled events,
/// rendered audio measurements, and actual listener judgments strictly separate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceSource {
    Written,
    Scheduled,
    Rendered,
    Listener,
}

/// Scoped observation carrying exact provenance, bar range, track IDs,
/// methodological limitations, and a neutral bar-specific audition suggestion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedEvidence {
    pub source: EvidenceSource,
    pub project_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// Zero-based half-open arrangement bar range `[start_bar, end_bar)`.
    pub range: [u32; 2],
    pub track_ids: Vec<String>,
    pub observation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limitation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audition_suggestion: Option<String>,
}
