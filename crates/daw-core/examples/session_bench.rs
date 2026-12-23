//! Run with:
//!   cargo run -p daw-core --example session_bench --release
//!   cargo run -p daw-core --example session_bench --release -- --memory-probe tempo
//!   cargo run -p daw-core --example session_bench --release -- --memory-probe replace
use daw_core::{
    project::{format, Note, Pattern, Project},
    session::{Command, Edit, Request, Session, PROTOCOL_VERSION},
};

fn rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

fn memory_probe(mode: &str) {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let quickstart = manifest_dir.join("../../examples/quickstart.daw.json");
    let mut project = format::load(&quickstart).expect("load examples/quickstart.daw.json");
    // Replace bass notes with 8,192 notes over 128 bars (matches docs/daw-ai-review.md).
    let bass = project
        .patterns
        .iter_mut()
        .find_map(|p| match p {
            Pattern::PianoRoll(pr) if pr.id == "bass_phrase" => Some(pr),
            _ => None,
        })
        .expect("bass_phrase piano roll in quickstart");
    bass.bars = 128;
    bass.notes = (0..8192u32)
        .map(|i| Note {
            tick: 30 * (i / 4),
            pitch: (36 + (i % 4)) as u8,
            duration: 26,
            vel: 87,
        })
        .collect();

    let mut session = Session::new(project).expect("valid 8192-note project");
    let rss0 = rss_kib().unwrap_or(0) as f64 / 1024.0;
    let mut rss128 = 0.0;
    let mut recent_requests = Vec::with_capacity(128);
    let start = std::time::Instant::now();

    for i in 0..256u64 {
        let bpm = if i % 2 == 0 { 120.0 } else { 121.0 };
        let edit = match mode {
            "tempo" => Edit::Tempo { bpm },
            "replace" => {
                let mut cloned = session.project.clone();
                cloned.project.bpm = bpm;
                Edit::Replace { project: cloned }
            }
            other => panic!("unknown mode '{other}' (expected tempo|replace)"),
        };
        let req = Request {
            version: PROTOCOL_VERSION,
            operation_id: format!("op-{i}"),
            expected_revision: Some(session.revision),
            expected_document_generation: None,
            command: Command::Batch {
                label: format!("tempo {bpm}"),
                edits: vec![edit],
            },
        };
        let resp = session.execute(&req);
        assert!(resp.error.is_none(), "commit {i} failed: {:?}", resp.error);
        assert_eq!(resp.revision, i + 1);
        if i >= 128 {
            recent_requests.push((req, resp.revision));
        }
        if i == 127 {
            rss128 = rss_kib().unwrap_or(0) as f64 / 1024.0;
        }
    }
    let mean_ms = start.elapsed().as_secs_f64() * 1000.0 / 256.0;
    let rss256 = rss_kib().unwrap_or(0) as f64 / 1024.0;

    // Replay all 128 retained operation IDs and verify zero duplicate commits.
    let rev_before_replay = session.revision;
    for (req, expected_rev) in &recent_requests {
        let replayed = session.execute(req);
        assert!(replayed.error.is_none(), "replay failed: {:?}", replayed.error);
        assert_eq!(replayed.revision, *expected_rev, "replay returned wrong revision");
    }
    assert_eq!(session.revision, rev_before_replay, "replay must not double-commit");

    println!(
        "memory-probe({mode}): rss0={rss0:.1} MiB  rss128={rss128:.1} MiB  rss256={rss256:.1} MiB  mean={mean_ms:.2} ms  replayed_128=ok"
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--memory-probe") {
        let mode = args.get(1).map(String::as_str).unwrap_or("tempo");
        memory_probe(mode);
        return;
    }
    let mut session = Session::new(Project::default_project()).unwrap();
    let mut timings = Vec::new();
    for index in 0..1000 {
        let request = Request {
            version: 1,
            operation_id: index.to_string(),
            expected_revision: Some(session.revision),
            expected_document_generation: None,
            command: Command::Batch {
                label: "benchmark".into(),
                edits: vec![Edit::Tempo {
                    bpm: 100. + (index % 50) as f64,
                }],
            },
        };
        let start = std::time::Instant::now();
        assert!(session.execute(&request).error.is_none());
        timings.push(start.elapsed().as_micros());
    }
    timings.sort_unstable();
    println!(
        "session transactions: n=1000 median={}us p95={}us max={}us",
        timings[500], timings[950], timings[999]
    );
}
