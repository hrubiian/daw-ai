//! J1, J2, J3 & SR9 · Explicit musical preference memory under the musician's
//! strict control.
//!
//! Guarantees:
//! - Only explicit listener responses (`A` or `B`) produce active preferences.
//!   `Tie`, `Neither`, `NoResponse`, silence, export, replay, and take acceptance
//!   NEVER create a preference.
//! - Project-scoped entries live in `<project_dir>/preferences/project-<hash>.json`
//!   (strictly isolated when multiple songs share a directory).
//! - Private style/personal profiles live outside shared project files (in
//!   `private_profile_dir`, never inside `.daw.json`).
//! - Promotion, editing, demotion, and forgetting persist atomically across
//!   restarts; forgetting records a tombstone and purges derived/promoted copies
//!   so reopening can never relearn a forgotten vote.
//! - Retrieval (`get_preferences`) filters strictly by role (SR9), project,
//!   style, and question, enforces opt-out, and resolves conflicts in exact order:
//!   `current_brief` > `project` > explicitly selected `style` > `personal`.

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChoiceOutcome {
    A,
    B,
    Tie,
    Neither,
    NoResponse,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum PreferenceScope {
    Project,
    Style { style: String },
    Personal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreferenceEntry {
    pub id: String,
    pub project_hash: String,
    pub project_name: String,
    /// Role isolation (SR9): e.g. `"player:drums"`, `"player:bass"`, `"producer"`, `"engineer"`.
    pub role: String,
    pub passage_bars: [u32; 2],
    pub question: String,
    pub render_ids: [String; 2],
    pub outcome: ChoiceOutcome,
    /// Revealed ONLY after listener responds (`None` for Tie/Neither/NoResponse).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chosen_render_id: Option<String>,
    pub listener_words: String,
    /// Concise editable preference statement (defaults to `listener_words`).
    pub summary: String,
    pub scope: PreferenceScope,
    pub created_epoch_ms: u64,
    #[serde(default)]
    pub overridden: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PreferenceLedger {
    #[serde(default)]
    entries: Vec<PreferenceEntry>,
    /// Forgotten choice IDs so reopening/re-importing never relearns a deleted vote.
    #[serde(default)]
    forgotten_ids: Vec<String>,
}

fn atomic_write_json<T: Serialize>(path: &Path, val: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(val)?;
    let tmp = path.with_extension(format!(
        "json.{}.{}.tmp",
        std::process::id(),
        daw_io::session::operation_id()
    ));
    let res = (|| -> Result<()> {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn load_ledger(path: &Path) -> Result<PreferenceLedger> {
    match std::fs::read(path) {
        Ok(b) => Ok(serde_json::from_slice(&b).with_context(|| format!("parse {}", path.display()))?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(PreferenceLedger::default()),
        Err(e) => Err(e.into()),
    }
}

fn project_ledger_path(project_dir: &Path, project_hash: &str) -> PathBuf {
    let short: String = project_hash
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(16)
        .collect();
    project_dir
        .join("preferences")
        .join(format!("project-{short}.json"))
}

/// Default private profile directory (kept outside shared song directories).
pub fn default_private_profile_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("DAW_PRIVATE_PREFS_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(std::env::temp_dir)
        .join("daw-ai")
        .join("private_preferences")
}

fn private_ledger_path(private_dir: &Path) -> PathBuf {
    private_dir.join("profile.json")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// J1 · Record one explicit opt-in listener decision, resolving blind labels
/// ONLY after the response. Idempotent by `choice_id`. Rejects incomplete
/// reports (missing render IDs, question, or project hash). Never records an
/// active preference from `Tie`, `Neither`, or `NoResponse`.
#[allow(clippy::too_many_arguments)]
pub fn record_explicit_choice(
    project_dir: &Path,
    choice_id: &str,
    project_hash: &str,
    project_name: &str,
    role: &str,
    passage_bars: [u32; 2],
    question: &str,
    render_a_id: &str,
    render_b_id: &str,
    outcome: ChoiceOutcome,
    listener_words: &str,
    opt_in: bool,
) -> Result<Option<PreferenceEntry>> {
    ensure!(!choice_id.trim().is_empty(), "choice_id must not be empty");
    ensure!(!project_hash.trim().is_empty(), "incomplete report: missing project_hash");
    ensure!(!question.trim().is_empty(), "incomplete report: missing listening question");
    ensure!(
        !render_a_id.trim().is_empty() && !render_b_id.trim().is_empty() && render_a_id != render_b_id,
        "incomplete report: two distinct render_ids are required"
    );
    ensure!(
        passage_bars[0] < passage_bars[1],
        "incomplete report: passage_bars requires start < end"
    );
    ensure!(!role.trim().is_empty(), "role must not be empty");

    if !opt_in {
        return Ok(None);
    }

    let path = project_ledger_path(project_dir, project_hash);
    let mut ledger = load_ledger(&path)?;
    if ledger.forgotten_ids.iter().any(|id| id == choice_id) {
        bail!("choice '{choice_id}' was explicitly forgotten and cannot be re-recorded");
    }
    // Idempotent retry: same choice_id returns existing entry cleanly.
    if let Some(existing) = ledger.entries.iter().find(|e| e.id == choice_id) {
        return Ok(Some(existing.clone()));
    }

    // Resolve blind A/B labels ONLY for explicit A or B responses.
    let chosen_render_id = match outcome {
        ChoiceOutcome::A => Some(render_a_id.to_string()),
        ChoiceOutcome::B => Some(render_b_id.to_string()),
        ChoiceOutcome::Tie | ChoiceOutcome::Neither | ChoiceOutcome::NoResponse => None,
    };

    let entry = PreferenceEntry {
        id: choice_id.to_string(),
        project_hash: project_hash.to_string(),
        project_name: project_name.to_string(),
        role: role.trim().to_ascii_lowercase(),
        passage_bars,
        question: question.trim().to_string(),
        render_ids: [render_a_id.to_string(), render_b_id.to_string()],
        outcome,
        chosen_render_id,
        listener_words: listener_words.trim().to_string(),
        summary: listener_words.trim().to_string(),
        scope: PreferenceScope::Project,
        created_epoch_ms: now_ms(),
        overridden: false,
    };
    ledger.entries.push(entry.clone());
    atomic_write_json(&path, &ledger)?;
    Ok(Some(entry))
}

/// J2 · Inspect project-local + private preferences with missing-render warnings.
pub fn inspect_preferences(
    project_dir: &Path,
    private_dir: &Path,
    project_hash: &str,
) -> Result<serde_json::Value> {
    let proj = load_ledger(&project_ledger_path(project_dir, project_hash))?;
    let priv_l = load_ledger(&private_ledger_path(private_dir))?;
    let check_missing = |e: &PreferenceEntry| -> Vec<String> {
        let mut missing = Vec::new();
        for rid in &e.render_ids {
            let rpath = project_dir.join("renders").join(rid).join("report.json");
            if !rpath.is_file() {
                missing.push(rid.clone());
            }
        }
        missing
    };
    let proj_items: Vec<_> = proj
        .entries
        .iter()
        .map(|e| {
            serde_json::json!({
                "entry": e,
                "missing_renders": check_missing(e),
            })
        })
        .collect();
    let priv_items: Vec<_> = priv_l
        .entries
        .iter()
        .map(|e| serde_json::json!({ "entry": e }))
        .collect();
    Ok(serde_json::json!({
        "project_entries": proj_items,
        "private_profile_entries": priv_items,
        "forgotten_count": proj.forgotten_ids.len() + priv_l.forgotten_ids.len(),
    }))
}

/// J2 · Edit a preference's summary text (persists across restarts).
pub fn edit_preference(
    project_dir: &Path,
    private_dir: &Path,
    project_hash: &str,
    choice_id: &str,
    new_summary: &str,
) -> Result<PreferenceEntry> {
    ensure!(!new_summary.trim().is_empty(), "new_summary must not be empty");
    let mut updated = None;
    for path in [
        project_ledger_path(project_dir, project_hash),
        private_ledger_path(private_dir),
    ] {
        let mut ledger = load_ledger(&path)?;
        let mut touched = false;
        for e in &mut ledger.entries {
            if e.id == choice_id {
                e.summary = new_summary.trim().to_string();
                e.overridden = true;
                updated = Some(e.clone());
                touched = true;
            }
        }
        if touched {
            atomic_write_json(&path, &ledger)?;
        }
    }
    updated.ok_or_else(|| anyhow::anyhow!("unknown preference '{choice_id}'"))
}

/// J2 · Explicitly promote a project preference to a `Style` or `Personal`
/// private profile (stored outside shared song directories).
pub fn promote_preference(
    project_dir: &Path,
    private_dir: &Path,
    project_hash: &str,
    choice_id: &str,
    target_scope: PreferenceScope,
) -> Result<PreferenceEntry> {
    ensure!(
        !matches!(target_scope, PreferenceScope::Project),
        "promote_preference requires Style or Personal scope (use demote_preference to remove promotion)"
    );
    let proj_path = project_ledger_path(project_dir, project_hash);
    let proj_ledger = load_ledger(&proj_path)?;
    let source = proj_ledger
        .entries
        .iter()
        .find(|e| e.id == choice_id)
        .ok_or_else(|| anyhow::anyhow!("unknown project preference '{choice_id}'"))?
        .clone();
    ensure!(
        matches!(source.outcome, ChoiceOutcome::A | ChoiceOutcome::B),
        "only explicit A or B choices can be promoted to a preference profile"
    );

    let priv_path = private_ledger_path(private_dir);
    let mut priv_ledger = load_ledger(&priv_path)?;
    ensure!(
        !priv_ledger.forgotten_ids.iter().any(|id| id == choice_id),
        "choice '{choice_id}' was forgotten and cannot be promoted"
    );
    let mut promoted = source;
    promoted.scope = target_scope;
    priv_ledger.entries.retain(|e| !(e.id == choice_id && e.scope == promoted.scope));
    priv_ledger.entries.push(promoted.clone());
    atomic_write_json(&priv_path, &priv_ledger)?;
    Ok(promoted)
}

/// J2 · Remove a promotion from the private profile without deleting the project entry.
pub fn demote_preference(private_dir: &Path, choice_id: &str) -> Result<usize> {
    let priv_path = private_ledger_path(private_dir);
    let mut priv_ledger = load_ledger(&priv_path)?;
    let before = priv_ledger.entries.len();
    priv_ledger.entries.retain(|e| e.id != choice_id);
    let removed = before - priv_ledger.entries.len();
    if removed > 0 {
        atomic_write_json(&priv_path, &priv_ledger)?;
    }
    Ok(removed)
}

/// J2 · Permanently forget a choice from BOTH project and private ledgers,
/// recording a tombstone so reopening can never relearn the forgotten vote.
pub fn forget_preference(
    project_dir: &Path,
    private_dir: &Path,
    project_hash: &str,
    choice_id: &str,
) -> Result<bool> {
    let mut removed_any = false;
    for path in [
        project_ledger_path(project_dir, project_hash),
        private_ledger_path(private_dir),
    ] {
        let mut ledger = load_ledger(&path)?;
        let before = ledger.entries.len();
        ledger.entries.retain(|e| e.id != choice_id);
        let did_remove = ledger.entries.len() < before;
        removed_any |= did_remove;
        if !ledger.forgotten_ids.iter().any(|id| id == choice_id) {
            ledger.forgotten_ids.push(choice_id.to_string());
        }
        atomic_write_json(&path, &ledger)?;
    }
    Ok(removed_any)
}

#[derive(Clone, Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct PreferenceQuery {
    /// Current project hash (strictly isolates songs by default).
    pub project_hash: Option<String>,
    /// Explicitly selected style profile to consult (optional).
    pub style: Option<String>,
    /// Strict role filter (SR9: e.g. `"engineer"`, `"producer"`, `"player:drums"`).
    pub role: Option<String>,
    /// Musical question keywords to match relevant choices.
    pub question: Option<String>,
    /// Current musician brief (highest precedence — overrides conflicting stored preferences!).
    pub current_brief: Option<String>,
    /// When true, returns zero stored preferences (strict opt-out).
    #[serde(default)]
    pub opt_out: bool,
    /// Bounded result limit (1..=32, default 10).
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RetrievedPreference {
    pub priority_rank: u8, // 1=project, 2=style, 3=personal (0=current_brief override note)
    pub scope_label: String,
    pub reason_used: String,
    pub overridden_by_brief: bool,
    pub entry: PreferenceEntry,
}

/// J3 & SR9 · Retrieve relevant explicit choices only, enforcing opt-out,
/// strict project/role isolation, ignoring `Tie`/`Neither`/`NoResponse`, and
/// resolving conflicts strictly in order:
/// `current_brief` > `project` > explicitly selected `style` > `personal`.
pub fn get_preferences(
    project_dir: &Path,
    private_dir: &Path,
    query: &PreferenceQuery,
) -> Result<serde_json::Value> {
    if query.opt_out {
        return Ok(serde_json::json!({
            "opt_out": true,
            "current_brief": query.current_brief,
            "precedence": ["current_brief", "project", "style", "personal"],
            "preferences": [],
            "musical_quality_rating": serde_json::Value::Null,
        }));
    }

    let limit = query.limit.unwrap_or(10).clamp(1, 32);
    let wanted_role = query.role.as_deref().map(|r| r.trim().to_ascii_lowercase());
    let q_terms: Vec<String> = query
        .question
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_ascii_lowercase())
        .filter(|w| w.len() >= 3)
        .collect();
    let brief_lower = query
        .current_brief
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();

    let mut candidates: Vec<(u8, String, PreferenceEntry)> = Vec::new();
    let mut forgotten: HashSet<String> = HashSet::new();

    if let Some(ph) = query.project_hash.as_deref().filter(|s| !s.is_empty()) {
        let proj = load_ledger(&project_ledger_path(project_dir, ph))?;
        forgotten.extend(proj.forgotten_ids);
        for e in proj.entries {
            if e.project_hash == ph {
                candidates.push((1, "project".into(), e));
            }
        }
    }

    let priv_l = load_ledger(&private_ledger_path(private_dir))?;
    forgotten.extend(priv_l.forgotten_ids);
    for e in priv_l.entries {
        match &e.scope {
            PreferenceScope::Style { style } => {
                if query
                    .style
                    .as_deref()
                    .is_some_and(|wanted| wanted.eq_ignore_ascii_case(style))
                {
                    candidates.push((2, format!("style:{style}"), e));
                }
            }
            PreferenceScope::Personal => {
                candidates.push((3, "personal".into(), e));
            }
            PreferenceScope::Project => {}
        }
    }

    let mut filtered: Vec<RetrievedPreference> = Vec::new();
    let mut seen_ids = HashSet::new();
    // Sort by highest precedence first (1=project, 2=style, 3=personal), then newest first.
    candidates.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.2.created_epoch_ms.cmp(&a.2.created_epoch_ms))
    });

    for (rank, scope_label, entry) in candidates {
        if forgotten.contains(&entry.id) || !seen_ids.insert(entry.id.clone()) {
            continue;
        }
        // NEVER infer a preference from Tie, Neither, or NoResponse!
        if !matches!(entry.outcome, ChoiceOutcome::A | ChoiceOutcome::B) {
            continue;
        }
        // Strict role isolation (SR9): when a role is requested, only matching role entries qualify.
        if let Some(ref role) = wanted_role {
            if &entry.role != role {
                continue;
            }
        }
        // Question relevance filter when question keywords are provided.
        if !q_terms.is_empty() {
            let hay = format!("{} {} {}", entry.question, entry.summary, entry.listener_words)
                .to_ascii_lowercase();
            if !q_terms.iter().any(|t| hay.contains(t)) {
                continue;
            }
        }
        // Detect simple opposition with current_brief (e.g. "tight" vs "loose", "dry" vs "wet").
        let sum_lower = entry.summary.to_ascii_lowercase();
        let overridden_by_brief = !brief_lower.is_empty()
            && ((brief_lower.contains("tight") && sum_lower.contains("loose"))
                || (brief_lower.contains("loose") && sum_lower.contains("tight"))
                || (brief_lower.contains("dry") && sum_lower.contains("wet"))
                || (brief_lower.contains("wet") && sum_lower.contains("dry"))
                || (brief_lower.contains("bright") && sum_lower.contains("dark"))
                || (brief_lower.contains("dark") && sum_lower.contains("bright")));

        let reason_used = if overridden_by_brief {
            format!("matched {scope_label} ({}) but overridden by current_brief precedence", entry.role)
        } else {
            format!(
                "explicit {:?} choice in {scope_label} for role '{}' on bars {}–{}",
                entry.outcome,
                entry.role,
                entry.passage_bars[0] + 1,
                entry.passage_bars[1]
            )
        };
        filtered.push(RetrievedPreference {
            priority_rank: rank,
            scope_label,
            reason_used,
            overridden_by_brief,
            entry,
        });
        if filtered.len() >= limit {
            break;
        }
    }

    Ok(serde_json::json!({
        "opt_out": false,
        "current_brief": query.current_brief,
        "precedence": ["current_brief", "project", "style", "personal"],
        "preferences": filtered,
        "musical_quality_rating": serde_json::Value::Null,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn j1_j2_j3_sr9_explicit_choices_isolation_promotion_forget_precedence_and_restart() {
        let dir = std::env::temp_dir().join(format!("daw_prefs_{}", daw_io::session::operation_id()));
        let proj_dir = dir.join("shared_songs");
        let priv_dir = dir.join("private_profile");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::create_dir_all(&priv_dir).unwrap();

        // 1. J1: Two songs in same directory stay strictly isolated; Tie/Neither/NoResponse never become active preferences.
        let c1 = record_explicit_choice(
            &proj_dir, "ch-1", "hash_song_1", "Song One", "player:drums", [0, 4],
            "drum pocket feel", "r1", "r2", ChoiceOutcome::A, "prefer loose behind-the-beat drums", true,
        ).unwrap().unwrap();
        assert_eq!(c1.chosen_render_id.as_deref(), Some("r1"));
        // Idempotent retry returns same choice.
        let c1_retry = record_explicit_choice(
            &proj_dir, "ch-1", "hash_song_1", "Song One", "player:drums", [0, 4],
            "drum pocket feel", "r1", "r2", ChoiceOutcome::A, "prefer loose behind-the-beat drums", true,
        ).unwrap().unwrap();
        assert_eq!(c1_retry.id, "ch-1");

        // Tie, Neither, NoResponse, and opt_out=false must NEVER produce active preferences.
        record_explicit_choice(
            &proj_dir, "ch-tie", "hash_song_1", "Song One", "player:drums", [0, 4],
            "snare feel", "r3", "r4", ChoiceOutcome::Tie, "both fine", true,
        ).unwrap();
        record_explicit_choice(
            &proj_dir, "ch-neither", "hash_song_1", "Song One", "player:drums", [0, 4],
            "hat feel", "r5", "r6", ChoiceOutcome::Neither, "neither worked", true,
        ).unwrap();
        assert!(record_explicit_choice(
            &proj_dir, "ch-no-opt", "hash_song_1", "Song One", "player:drums", [0, 4],
            "opt out", "r7", "r8", ChoiceOutcome::A, "not saved", false,
        ).unwrap().is_none());

        // Song Two in the SAME directory does NOT see Song One's loose-drums preference!
        let song2_res = get_preferences(&proj_dir, &priv_dir, &PreferenceQuery {
            project_hash: Some("hash_song_2".into()),
            role: Some("player:drums".into()),
            ..Default::default()
        }).unwrap();
        assert!(song2_res["preferences"].as_array().unwrap().is_empty());

        // Song One sees ONLY ch-1 (not tie/neither) and current_brief ("tight quantization") flags override!
        let song1_res = get_preferences(&proj_dir, &priv_dir, &PreferenceQuery {
            project_hash: Some("hash_song_1".into()),
            role: Some("player:drums".into()),
            current_brief: Some("tight quantization on chorus drums".into()),
            ..Default::default()
        }).unwrap();
        let prefs1 = song1_res["preferences"].as_array().unwrap();
        assert_eq!(prefs1.len(), 1);
        assert_eq!(prefs1[0]["entry"]["id"], "ch-1");
        assert_eq!(prefs1[0]["overridden_by_brief"], true);

        // Opt-out returns empty!
        let opted_out = get_preferences(&proj_dir, &priv_dir, &PreferenceQuery {
            project_hash: Some("hash_song_1".into()),
            opt_out: true,
            ..Default::default()
        }).unwrap();
        assert!(opted_out["preferences"].as_array().unwrap().is_empty());

        // 2. SR9: Role isolation — engineer room sound NEVER leaks to producer or players!
        record_explicit_choice(
            &proj_dir, "ch-eng", "hash_song_1", "Song One", "engineer", [4, 8],
            "room sound width", "re1", "re2", ChoiceOutcome::B, "warm plate room send", true,
        ).unwrap();
        let prod_view = get_preferences(&proj_dir, &priv_dir, &PreferenceQuery {
            project_hash: Some("hash_song_1".into()),
            role: Some("producer".into()),
            ..Default::default()
        }).unwrap();
        assert!(prod_view["preferences"].as_array().unwrap().is_empty(), "engineer pref must not leak to producer");
        let eng_view = get_preferences(&proj_dir, &priv_dir, &PreferenceQuery {
            project_hash: Some("hash_song_1".into()),
            role: Some("engineer".into()),
            ..Default::default()
        }).unwrap();
        assert_eq!(eng_view["preferences"].as_array().unwrap().len(), 1);

        // 3. J2: Promote to style & personal (in private_dir, NOT proj_dir), edit, demote, forget + restart check!
        promote_preference(
            &proj_dir, &priv_dir, "hash_song_1", "ch-eng",
            PreferenceScope::Style { style: "indie".into() },
        ).unwrap();
        edit_preference(&proj_dir, &priv_dir, "hash_song_1", "ch-eng", "subtle warm room").unwrap();
        // Song Two with explicitly selected style "indie" sees promoted engineer preference (survives restart via disk).
        let style_hit = get_preferences(&proj_dir, &priv_dir, &PreferenceQuery {
            project_hash: Some("hash_song_2".into()),
            style: Some("indie".into()),
            role: Some("engineer".into()),
            ..Default::default()
        }).unwrap();
        assert_eq!(style_hit["preferences"].as_array().unwrap().len(), 1);
        assert_eq!(style_hit["preferences"][0]["entry"]["summary"], "subtle warm room");

        // Forget permanently purges BOTH project & private copies and prevents relearning on reopen!
        assert!(forget_preference(&proj_dir, &priv_dir, "hash_song_1", "ch-eng").unwrap());
        let after_forget = get_preferences(&proj_dir, &priv_dir, &PreferenceQuery {
            project_hash: Some("hash_song_1".into()),
            style: Some("indie".into()),
            role: Some("engineer".into()),
            ..Default::default()
        }).unwrap();
        assert!(after_forget["preferences"].as_array().unwrap().is_empty());
        assert!(record_explicit_choice(
            &proj_dir, "ch-eng", "hash_song_1", "Song One", "engineer", [4, 8],
            "room sound width", "re1", "re2", ChoiceOutcome::B, "relearn attempt", true,
        ).is_err(), "forgotten choice must never be relearned");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
