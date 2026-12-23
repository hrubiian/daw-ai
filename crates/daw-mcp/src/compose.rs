//! Single-call composition. Only the compact edit crosses the live request boundary.
use crate::tools::DawTools;
use daw_core::{
    composition::{compose, Part},
    project::{format, Pattern, Project},
    session::{Command, Edit, Request, PROTOCOL_VERSION},
};
use serde_json::{json, Value};

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ComposeArgs {
    /// Display bars [first,last], one-based inclusive, up to 64 bars.
    bars: [u32; 2],
    /// 1–16 parts, one per track, in guide-first order.
    parts: Vec<Part>,
    /// Validate only. No write or playback.
    #[serde(default)]
    preview: bool,
    /// Live only. Required observed revision.
    expected_revision: Option<u64>,
    /// Live only. Unique per operation, reuse only for exact retries.
    operation_id: Option<String>,
    /// File only. Use the hash returned by a preview to guard a later save.
    expected_hash: Option<String>,
}

impl ComposeArgs {
    fn live_request(self, generation: Option<u64>) -> Result<Request, String> {
        if self.expected_hash.is_some() {
            return Err("use expected_revision in live mode".into());
        }
        let revision = self
            .expected_revision
            .ok_or("inspect_context first, then provide expected_revision")?;
        let operation_id = self
            .operation_id
            .filter(|s| !s.trim().is_empty() && s.len() <= 128)
            .ok_or("provide a unique operation_id (1–128 bytes)")?;
        let label = format!("Compose bars {}–{}", self.bars[0], self.bars[1]);
        let edits = vec![Edit::Compose {
            bars: self.bars,
            parts: self.parts,
        }];
        Ok(Request {
            version: PROTOCOL_VERSION,
            operation_id,
            expected_revision: Some(revision),
            expected_document_generation: generation,
            command: if self.preview {
                Command::Preview { label, edits }
            } else {
                Command::Batch { label, edits }
            },
        })
    }
}

// Never echo the expanded note lists or the entire arrangement.
fn receipt(song: &Project, tracks: &[String], first: u32) -> Result<Vec<Value>, String> {
    tracks
        .iter()
        .map(|id| {
            let slot = song
                .arrangement
                .iter()
                .find(|c| c.track == *id && c.bar == first - 1 && c.offset_ticks == 0)
                .ok_or("missing composed clip")?;
            let Some(Pattern::PianoRoll(pattern)) =
                song.patterns.iter().find(|p| p.id() == slot.pattern)
            else {
                return Err("missing composed pattern".into());
            };
            Ok(json!({"track":id,"pattern":pattern.id,"notes":pattern.notes.len()}))
        })
        .collect()
}

impl DawTools {
    pub fn compose(&self, args: ComposeArgs) -> Result<String, String> {
        let bars = args.bars;
        let preview = args.preview;
        let tracks: Vec<_> = args.parts.iter().map(|p| p.track.clone()).collect();
        if self.store.live_socket.is_some() {
            let req = args.live_request(self.store.bound_document_generation())?;
            let result = self.store.live_request(req)?;
            if let Some(error) = result.error {
                return Err(format!(
                    "{}: {} (revision {})",
                    error.code, error.message, result.revision
                ));
            }
            let song = if preview {
                result.preview.as_ref().ok_or("missing preview")?
            } else {
                &result.project
            };
            return Ok(json!({"status":if preview{"preview"}else{"committed"},
                "revision":result.revision,"applied_revision":result.applied_revision,
                "bars":bars,"parts":receipt(song,&tracks,bars[0])?})
            .to_string());
        }
        if args.expected_revision.is_some() || args.operation_id.is_some() {
            return Err("file mode uses expected_hash, not live revision or operation_id".into());
        }
        let path = &self.store.path;
        let (base, previous) = if path.try_exists().map_err(|e| e.to_string())? {
            let (p, h) = format::load_versioned(path).map_err(|e| e.to_string())?;
            (p, Some(h))
        } else {
            (Project::default_project(), None)
        };
        let base_hash = previous.as_deref().unwrap_or("missing");
        if args
            .expected_hash
            .as_deref()
            .is_some_and(|h| h != base_hash)
        {
            return Err("file changed. Inspect or preview again".into());
        }
        let song = compose(base, bars, &args.parts).map_err(|e| e.to_string())?;
        let parts = receipt(&song, &tracks, bars[0])?;
        let hash = if preview {
            base_hash.to_owned()
        } else {
            format::save_if_unchanged(&song, path, previous.as_deref())
                .map_err(|e| e.to_string())?
        };
        Ok(json!({"status":if preview{"preview"}else{"saved"},"bars":bars,"parts":parts,"hash":hash}).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use daw_core::session::Session;

    fn example() -> Value {
        json!({"bars":[1,8],"expected_revision":0,"operation_id":"groove-1","parts":[
            {"track":"t1","mini":"bd*4, ~ sd ~ sd, hh*8","replace":true},
            {"track":"t2","root":"A","scale":"minor","rhythm":"1..13..15..13..1","humanize":0.12,"follow":"kick","replace":true}
        ]})
    }

    fn live(args: Value) -> Request {
        serde_json::from_value::<ComposeArgs>(args)
            .unwrap()
            .live_request(Some(17))
            .unwrap()
    }

    #[test]
    fn compose_live_preview_retry_rollback_undo_redo() {
        let mut session = Session::new(Project::default_project()).unwrap();
        let initial = session.snapshot("before").project_hash;
        let mut preview = example();
        preview["operation_id"] = "try-1".into();
        preview["preview"] = true.into();
        let request = live(preview);
        assert_eq!(request.expected_document_generation, Some(17));
        let preview = session.execute(&request).preview.unwrap();
        assert_eq!(session.revision, 0);
        assert_eq!(session.undo_len(), 0);
        let mut invalid = example();
        invalid["operation_id"] = "broken".into();
        invalid["parts"][1]["track"] = "unknown".into();
        assert!(session.execute(&live(invalid)).error.is_some());
        assert_eq!(session.snapshot("after").project_hash, initial);
        let commit = live(example());
        let applied = session.execute(&commit);
        assert!(applied.error.is_none());
        assert_eq!(
            applied.project_hash,
            format::project_revision(&preview).unwrap()
        );
        assert_eq!(session.execute(&commit).revision, 1);
        assert_eq!(session.undo_len(), 1);
        let mut stale = example();
        stale["operation_id"] = "new-operation".into();
        assert_eq!(
            session.execute(&live(stale)).error.unwrap().code,
            "revision_conflict"
        );
        let undo = session.execute(&Request {
            command: Command::Undo,
            operation_id: "undo".into(),
            expected_revision: Some(1),
            ..commit.clone()
        });
        assert_eq!(undo.project_hash, initial);
        let redo = session.execute(&Request {
            command: Command::Redo,
            operation_id: "redo".into(),
            expected_revision: Some(2),
            ..commit
        });
        assert_eq!(redo.project_hash, applied.project_hash);
    }

    #[test]
    fn compose_matches_explicit_batch_with_smaller_request() {
        use crate::tools::BatchEditArg;
        let small = example();
        let result = Session::new(Project::default_project())
            .unwrap()
            .execute(&live(small.clone()));
        let mut edits = Vec::new();
        let mut explicit = Vec::new();
        let mut count = 0;
        for clip in &result.project.arrangement {
            let Some(Pattern::PianoRoll(p)) = result
                .project
                .patterns
                .iter()
                .find(|p| p.id() == clip.pattern)
            else {
                panic!()
            };
            count += p.notes.len();
            explicit.push(json!({"type":"add_piano_roll","track_id":clip.track,"pattern_id":p.id,"name":p.name,"bars":p.bars,"notes":p.notes}));
            explicit.push(
                json!({"type":"place_clip","track_id":clip.track,"pattern_id":p.id,"bar":clip.bar}),
            );
        }
        for edit in &explicit {
            edits.push(
                serde_json::from_value::<BatchEditArg>(edit.clone())
                    .unwrap()
                    .into_core_edit()
                    .unwrap(),
            );
        }
        let label = "Compose bars 1–8";
        let full = json!({"name":"edit_batch","arguments":{"label":label,"expected_revision":0,"operation_id":"groove-1","edits":explicit}});
        let compact = json!({"name":"compose","arguments":small});
        let mut original = Session::new(Project::default_project()).unwrap();
        let reference = original.execute(&Request {
            command: Command::Batch {
                label: label.into(),
                edits,
            },
            ..live(example())
        });
        assert!(reference.error.is_none());
        assert_eq!(reference.project_hash, result.project_hash);
        assert_eq!(count, 176);
        let (a, b) = (compact.to_string().len(), full.to_string().len());
        println!("{count} notes, compose {a} bytes, explicit edit_batch {b} bytes");
        assert!(a * 20 < b);
    }
}
