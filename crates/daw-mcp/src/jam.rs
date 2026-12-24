//! Live MCP Mode tools for conversational jamming from Antigravity / Claude / ChatGPT.
//!
//! All tools operate over the live `daw-ai` session Unix socket (`daw-mcp --live`):
//! - `jam_status`: inspect live transport, bar, armed recording state, live guitar BPM clock, and safe future horizon.
//! - `jam_horizon_edit`: apply drum/bass/keys/mix edits silently onto future bars while playback keeps rolling.
//! - `jam_record_start`: save a checkpoint and start live recording + optional backing band (locking to guitar downbeat when available).
//! - `jam_record_stop`: stop recording, commit the WAV clip, save a checkpoint, flush `.daw.json`, and return the new clip metadata.
//! - `jam_log`: post a status/chat note directly into the `daw-ai` Live Log bar.

use crate::tools::DawTools;
use daw_core::composition::Part;
use daw_core::jam::horizon::{target_bars, JamMode};
use daw_core::project::TrackType;
use daw_core::session::{Command, Edit, Request, Response, PROTOCOL_VERSION};
use serde_json::json;

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JamTrackMixEdit {
    /// Track ID (e.g. `"t1"`, `"t2"`).
    pub id: String,
    /// Optional linear track volume (`0.0..=1.5`).
    pub volume: Option<f32>,
    /// Optional stereo pan (`-1.0..=1.0`).
    pub pan: Option<f32>,
    /// Optional mute state.
    pub muted: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JamHorizonEditArgs {
    /// What the musician asked in chat (displayed in `daw-ai`'s Live Log bar).
    pub prompt: Option<String>,
    /// Short summary label for this live edit (e.g. `"Half-time drums + warm Rhodes"`).
    pub label: String,
    /// Optional 1–16 musical parts written via `ComposeHorizon` (silent future-bar swap while rolling).
    pub parts: Option<Vec<Part>>,
    /// Optional 1-based inclusive display bars `[first, last]`. When omitted while playing,
    /// automatically targets safe future bars `[current_bar + 1, current_bar + 8]` (or loop bounds).
    pub bars: Option<[u32; 2]>,
    /// Optional track mix adjustments applied atomically alongside the parts.
    pub track_edits: Option<Vec<JamTrackMixEdit>>,
    /// Optional tempo update (BPM).
    pub tempo_bpm: Option<f64>,
    /// Flush `.daw.json` to disk after applying (default `true`).
    pub auto_save: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JamRecordStartArgs {
    /// What the musician asked in chat (displayed in `daw-ai`'s Live Log bar).
    pub prompt: Option<String>,
    /// Audio track ID to record onto. Defaults to the first audio track in the project.
    pub track_id: Option<String>,
    /// Optional backing band parts (drums/bass/keys) dropped in simultaneously on beat 1.
    pub parts: Option<Vec<Part>>,
    /// Optional 1-based inclusive bars for `parts` (defaults to `[1, 8]` or current horizon).
    pub bars: Option<[u32; 2]>,
    /// Optional explicit tempo override (BPM). When omitted and `live_clock` is locked, locks to guitar BPM.
    pub bpm: Option<f64>,
    /// Lock recording start to the armed guitar's live downbeat clock when locked (default `true`).
    /// Experimental: pass `false` for a normal count-in if the start lands off the beat.
    pub lock_to_guitar_clock: Option<bool>,
    /// Count-in bars when starting without a locked guitar downbeat (default `1` if stopped, `0` if rolling).
    pub count_in_bars: Option<u8>,
    /// Save a `"jam-start"` named checkpoint before rolling (default `true`).
    pub checkpoint: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JamRecordStopArgs {
    /// What the musician asked in chat (displayed in `daw-ai`'s Live Log bar).
    pub prompt: Option<String>,
    /// Optional checkpoint label saved before stopping (default `"pre-stop"`).
    pub checkpoint_label: Option<String>,
    /// Flush `.daw.json` to disk after committing the recorded take (default `true`).
    pub save_project: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JamLogArgs {
    /// Text to show in `daw-ai`'s Live Log bar (e.g. what the user asked or what the AI is doing).
    pub text: String,
    /// Optional badge kind (default `"CHAT"`). Examples: `"CHAT"`, `"NOTE"`, `"PLAN"`.
    pub kind: Option<String>,
    /// Optional short right-hand detail label.
    pub detail: Option<String>,
}

impl DawTools {
    fn log_live_activity(&self, kind: &str, text: &str, detail: Option<String>) {
        if self.store.live_socket.is_none() || text.trim().is_empty() {
            return;
        }
        let req = Request {
            version: PROTOCOL_VERSION,
            operation_id: daw_io::session::operation_id(),
            expected_revision: None,
            expected_document_generation: self.store.bound_document_generation(),
            command: Command::LogLiveActivity {
                kind: kind.to_owned(),
                text: text.trim().to_owned(),
                detail,
            },
        };
        let _ = self.store.live_request(req);
    }

    fn require_live_socket(&self) -> Result<(), String> {
        if self.store.live_socket.is_none() {
            return Err("Live Jam MCP tools require live mode (`daw-mcp --live` with `daw-ai` running).".into());
        }
        Ok(())
    }

    fn send_checked_live(&self, req: Request) -> Result<Response, String> {
        let resp = self.store.live_request(req)?;
        if let Some(err) = resp.error {
            return Err(format!("{}: {} (revision {})", err.code, err.message, resp.revision));
        }
        Ok(resp)
    }

    pub fn jam_status(&self) -> Result<String, String> {
        self.require_live_socket()?;
        let state = self.store.inspect_live_and_bind()?;
        let tpb = state.project.ticks_per_bar().max(1);
        let current_bar_zero = state.playback_tick / tpb;
        let current_bar = current_bar_zero + 1;
        let mode = if state.project.loop_region.enabled {
            JamMode::Loop
        } else {
            JamMode::Linear
        };
        let safe_horizon_bars = if state.playing || current_bar_zero > 0 {
            target_bars(mode, current_bar_zero, &state.project.loop_region)
        } else if state.project.loop_region.enabled {
            target_bars(mode, 0, &state.project.loop_region)
        } else {
            [1, daw_core::jam::horizon::HORIZON_BARS]
        };

        let tracks: Vec<_> = state
            .project
            .tracks
            .iter()
            .map(|t| {
                json!({
                    "id": t.id,
                    "name": t.name,
                    "type": format!("{:?}", t.track_type),
                    "volume": t.volume,
                    "pan": t.pan,
                    "muted": t.muted,
                })
            })
            .collect();
        let audio_clips: Vec<_> = state
            .project
            .audio_clips
            .iter()
            .enumerate()
            .map(|(index, c)| {
                json!({
                    "index": index,
                    "track": c.track,
                    "path": c.path,
                    "start_sec": c.start_sec,
                    "len_sec": c.len_sec,
                    "gain": c.gain,
                })
            })
            .collect();

        serde_json::to_string_pretty(&json!({
            "live": true,
            "playing": state.playing,
            "current_bar": current_bar,
            "playback_tick": state.playback_tick,
            "safe_horizon_bars": safe_horizon_bars,
            "bpm": state.project.project.bpm,
            "time_signature": state.project.project.time_signature,
            "key": state.project.project.key,
            "scale": state.project.project.scale,
            "loop_region": state.project.loop_region,
            "revision": state.revision,
            "document_generation": state.document_generation,
            "engine_status": state.engine_status,
            "recording_phase": state.recording_phase.unwrap_or_else(|| "idle".into()),
            "live_clock": state.live_clock,
            "project_directory": state.project_directory,
            "tracks": tracks,
            "audio_clips": audio_clips,
        }))
        .map_err(|e| e.to_string())
    }

    pub fn jam_horizon_edit(&self, args: JamHorizonEditArgs) -> Result<String, String> {
        self.require_live_socket()?;
        let state = self.store.inspect_live_for_write()?;
        if let Some(ref prompt) = args.prompt {
            self.log_live_activity("CHAT", prompt, Some("jam_horizon_edit".into()));
        }

        let tpb = state.project.ticks_per_bar().max(1);
        let current_bar_zero = state.playback_tick / tpb;
        let mode = if state.project.loop_region.enabled {
            JamMode::Loop
        } else {
            JamMode::Linear
        };
        let bars = args.bars.unwrap_or_else(|| {
            if state.playing || current_bar_zero > 0 {
                target_bars(mode, current_bar_zero, &state.project.loop_region)
            } else if state.project.loop_region.enabled {
                target_bars(mode, 0, &state.project.loop_region)
            } else {
                [1, daw_core::jam::horizon::HORIZON_BARS]
            }
        });

        let mut edits = Vec::new();
        if let Some(bpm) = args.tempo_bpm {
            edits.push(Edit::Tempo { bpm });
        }
        if let Some(track_edits) = args.track_edits {
            for te in track_edits {
                edits.push(Edit::Track {
                    id: te.id,
                    volume: te.volume,
                    pan: te.pan,
                    muted: te.muted,
                });
            }
        }
        if let Some(parts) = args.parts {
            if !parts.is_empty() {
                edits.push(Edit::ComposeHorizon { bars, parts });
            }
        }
        if edits.is_empty() {
            return Err("jam_horizon_edit requires at least one of parts, track_edits, or tempo_bpm".into());
        }

        let resp = self.send_checked_live(Request {
            version: PROTOCOL_VERSION,
            operation_id: daw_io::session::operation_id(),
            expected_revision: Some(state.revision),
            expected_document_generation: state.document_generation,
            command: Command::Batch {
                label: args.label.clone(),
                edits,
            },
        })?;

        let mut saved = false;
        if args.auto_save.unwrap_or(true) {
            let save_req = Request {
                version: PROTOCOL_VERSION,
                operation_id: daw_io::session::operation_id(),
                expected_revision: Some(resp.revision),
                expected_document_generation: resp.document_generation,
                command: Command::SaveProject,
            };
            if let Ok(sr) = self.store.live_request(save_req) {
                saved = sr.error.is_none();
            }
        }

        serde_json::to_string_pretty(&json!({
            "label": args.label,
            "bars": bars,
            "revision": resp.revision,
            "playing": resp.playing,
            "engine_status": resp.engine_status,
            "saved": saved,
        }))
        .map_err(|e| e.to_string())
    }

    pub fn jam_record_start(&self, args: JamRecordStartArgs) -> Result<String, String> {
        self.require_live_socket()?;
        let state = self.store.inspect_live_for_write()?;
        if let Some(ref prompt) = args.prompt {
            self.log_live_activity("CHAT", prompt, Some("jam_record_start".into()));
        }

        let track_id = match args.track_id {
            Some(id) => id,
            None => state
                .project
                .tracks
                .iter()
                .find(|t| t.track_type == TrackType::Audio)
                .map(|t| t.id.clone())
                .ok_or("No audio track found in project. Add an audio track and arm it (⏺ Rec once) first.")?,
        };

        if args.checkpoint.unwrap_or(true) {
            let _ = self.store.live_request(Request {
                version: PROTOCOL_VERSION,
                operation_id: daw_io::session::operation_id(),
                expected_revision: Some(state.revision),
                expected_document_generation: state.document_generation,
                command: Command::SaveCheckpoint {
                    label: "jam-start".into(),
                },
            });
        }

        let lock_to_clock = args.lock_to_guitar_clock.unwrap_or(true);
        let clock = state.live_clock.as_ref().filter(|c| c.locked);
        let effective_bpm = args
            .bpm
            .or_else(|| clock.filter(|_| lock_to_clock).and_then(|c| c.bpm));
        let target_device_frame = clock
            .filter(|_| lock_to_clock)
            .and_then(|c| c.next_downbeat_frame);
        let locked_to_clock = target_device_frame.is_some();
        let count_in_bars = if target_device_frame.is_some() {
            0
        } else {
            args.count_in_bars
                .unwrap_or(if state.playing { 0 } else { 1 })
        };

        let tpb = state.project.ticks_per_bar().max(1);
        let current_bar_zero = state.playback_tick / tpb;
        let mode = if state.project.loop_region.enabled {
            JamMode::Loop
        } else {
            JamMode::Linear
        };
        let bars = args.bars.unwrap_or_else(|| {
            if state.playing || current_bar_zero > 0 {
                target_bars(mode, current_bar_zero, &state.project.loop_region)
            } else {
                [1, daw_core::jam::horizon::HORIZON_BARS]
            }
        });

        let mut edits = Vec::new();
        if let Some(bpm) = effective_bpm {
            edits.push(Edit::Tempo { bpm });
        }
        if let Some(parts) = args.parts {
            if !parts.is_empty() {
                edits.push(Edit::ComposeHorizon { bars, parts });
            }
        }

        let resp = self.send_checked_live(Request {
            version: PROTOCOL_VERSION,
            operation_id: daw_io::session::operation_id(),
            expected_revision: Some(state.revision),
            expected_document_generation: state.document_generation,
            command: Command::ScheduledStartRecording {
                edits,
                track_id: track_id.clone(),
                target_device_frame,
                count_in_bars,
            },
        })?;

        serde_json::to_string_pretty(&json!({
            "track_id": track_id,
            "revision": resp.revision,
            "locked_to_clock": locked_to_clock,
            "bpm": effective_bpm.unwrap_or(resp.project.project.bpm),
            "target_device_frame": target_device_frame,
            "count_in_bars": count_in_bars,
            "bars": bars,
            "engine_status": resp.engine_status,
        }))
        .map_err(|e| e.to_string())
    }

    pub fn jam_record_stop(&self, args: JamRecordStopArgs) -> Result<String, String> {
        self.require_live_socket()?;
        let state = self.store.inspect_live_for_write()?;
        if let Some(ref prompt) = args.prompt {
            self.log_live_activity("CHAT", prompt, Some("jam_record_stop".into()));
        }

        let checkpoint_label = args
            .checkpoint_label
            .unwrap_or_else(|| "pre-stop".to_owned());
        if !checkpoint_label.trim().is_empty() {
            let _ = self.store.live_request(Request {
                version: PROTOCOL_VERSION,
                operation_id: daw_io::session::operation_id(),
                expected_revision: Some(state.revision),
                expected_document_generation: state.document_generation,
                command: Command::SaveCheckpoint {
                    label: checkpoint_label,
                },
            });
        }

        let resp = self.send_checked_live(Request {
            version: PROTOCOL_VERSION,
            operation_id: daw_io::session::operation_id(),
            expected_revision: Some(state.revision),
            expected_document_generation: state.document_generation,
            command: Command::StopRecording,
        })?;

        let mut saved = false;
        if args.save_project.unwrap_or(true) {
            let save_req = Request {
                version: PROTOCOL_VERSION,
                operation_id: daw_io::session::operation_id(),
                expected_revision: Some(resp.revision),
                expected_document_generation: resp.document_generation,
                command: Command::SaveProject,
            };
            if let Ok(sr) = self.store.live_request(save_req) {
                saved = sr.error.is_none();
            }
        }

        let latest_clip = resp.project.audio_clips.last().map(|c| {
            json!({
                "index": resp.project.audio_clips.len() - 1,
                "track": c.track,
                "path": c.path,
                "start_sec": c.start_sec,
                "len_sec": c.len_sec,
                "gain": c.gain,
            })
        });

        serde_json::to_string_pretty(&json!({
            "revision": resp.revision,
            "playing": resp.playing,
            "audio_clips_count": resp.project.audio_clips.len(),
            "latest_clip": latest_clip,
            "saved": saved,
            "engine_status": resp.engine_status,
        }))
        .map_err(|e| e.to_string())
    }

    pub fn jam_log(&self, args: JamLogArgs) -> Result<String, String> {
        self.require_live_socket()?;
        let kind = args.kind.unwrap_or_else(|| "CHAT".to_owned());
        self.log_live_activity(&kind, &args.text, args.detail.clone());
        Ok(json!({
            "logged": true,
            "kind": kind,
            "text": args.text,
        })
        .to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ProjectStore;
    use daw_core::project::{Project, TrackType};
    use daw_io::session::LiveSession;

    #[cfg(unix)]
    #[test]
    fn live_mcp_jam_tools_roundtrip_status_horizon_edit_and_activity_log() {
        let dir = std::env::temp_dir().join(format!(
            "daw-mcp-live-jam-{}-{}",
            std::process::id(),
            daw_io::session::operation_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let song_path = dir.join("live-jam.daw.json");
        let sock = dir.join("live-jam.sock");
        let mut proj = Project::default_project();
        proj.add_track(TrackType::Audio);
        daw_core::project::format::save(&proj, &song_path).unwrap();

        let (live, _rx) =
            LiveSession::start_headless(proj, Some(&song_path), sock.clone()).unwrap();
        let store = ProjectStore::live(sock).unwrap();
        let tools = DawTools::with_store(store);

        let status_json = tools.jam_status().unwrap();
        let status: serde_json::Value = serde_json::from_str(&status_json).unwrap();
        assert_eq!(status["live"], true);
        assert_eq!(status["recording_phase"], "idle");
        assert_eq!(
            status["safe_horizon_bars"],
            json!([1, daw_core::jam::horizon::HORIZON_BARS])
        );

        let edit_json = tools
            .jam_horizon_edit(JamHorizonEditArgs {
                prompt: Some("give me a simple boom-bap beat".into()),
                label: "Boom-bap drums".into(),
                parts: Some(vec![Part {
                    track: "t1".into(),
                    rhythm: None,
                    mini: Some("bd ~ sd ~".into()),
                    root: None,
                    scale: None,
                    vel: Some(100),
                    humanize: None,
                    follow: None,
                    replace: true,
                }]),
                bars: None,
                track_edits: Some(vec![JamTrackMixEdit {
                    id: "t1".into(),
                    volume: Some(0.9),
                    pan: None,
                    muted: None,
                }]),
                tempo_bpm: Some(96.0),
                auto_save: Some(true),
            })
            .unwrap();
        let edit_val: serde_json::Value = serde_json::from_str(&edit_json).unwrap();
        assert_eq!(edit_val["revision"], 1);
        assert_eq!(edit_val["saved"], true);

        let log = live.live_activity();
        assert!(
            log.iter().any(|e| e.kind == "CHAT" && e.text.contains("boom-bap")),
            "expected CHAT entry in live activity log, got {log:?}"
        );
        assert!(
            log.iter().any(|e| e.kind == "EDIT" && e.text == "Boom-bap drums"),
            "expected EDIT entry in live activity log, got {log:?}"
        );

        let stop_json = tools
            .jam_record_stop(JamRecordStopArgs {
                prompt: Some("stop and save".into()),
                checkpoint_label: Some("pre-stop".into()),
                save_project: Some(true),
            })
            .unwrap();
        let stop_val: serde_json::Value = serde_json::from_str(&stop_json).unwrap();
        assert_eq!(stop_val["saved"], true);

        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
