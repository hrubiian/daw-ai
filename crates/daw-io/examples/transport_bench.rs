//! Measure 100 alternating Inspect reads and Edit::Tempo writes over a real Unix
//! socket with a headless LiveSession host and the 8,192-note fixture.
//! Run with: cargo run --locked -p daw-io --example transport_bench --release
use daw_core::{
    project::{format, Note, Pattern},
    session::{Command, Edit, Request, PROTOCOL_VERSION},
};
use daw_io::session;
use std::time::Instant;

fn percentile(sorted: &[u128], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)] as f64 / 1000.0
}

#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let quickstart = manifest_dir.join("../../examples/quickstart.daw.json");
    let mut project = format::load(&quickstart)?;
    let bass = project
        .patterns
        .iter_mut()
        .find_map(|p| match p {
            Pattern::PianoRoll(pr) if pr.id == "bass_phrase" => Some(pr),
            _ => None,
        })
        .expect("bass_phrase");
    bass.bars = 128;
    bass.notes = (0..8192u32)
        .map(|i| Note {
            tick: 30 * (i / 4),
            pitch: (36 + (i % 4)) as u8,
            duration: 26,
            vel: 87,
        })
        .collect();

    let tmp_dir = std::env::temp_dir().join(format!("daw-transport-bench-{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir)?;
    let socket = tmp_dir.join("bench.sock");
    let _ = std::fs::remove_file(&socket);

    let (live, rx) = session::LiveSession::start_headless(project, Some(&quickstart), socket.clone())?;
    let drain = std::thread::spawn(move || {
        while rx.recv().is_ok() {}
    });

    let mut read_us = Vec::with_capacity(50);
    let mut write_us = Vec::with_capacity(50);
    let mut all_us = Vec::with_capacity(100);
    let mut total_req_bytes = 0usize;
    let mut total_resp_bytes = 0usize;
    let mut connects = 0usize;
    let mut rev;

    // 100 alternating operations: 50 reads + 50 writes.
    for i in 0..50u64 {
        let inspect_req = Request {
            version: PROTOCOL_VERSION,
            operation_id: format!("bench-r-{i}"),
            expected_revision: None,
            expected_document_generation: None,
            command: Command::Inspect,
        };
        total_req_bytes += serde_json::to_vec(&inspect_req)?.len() + 1;
        let t0 = Instant::now();
        let resp = session::call(&socket, &inspect_req)?;
        let elapsed = t0.elapsed().as_micros();
        connects += 1;
        total_resp_bytes += serde_json::to_vec(&resp)?.len() + 1;
        assert!(resp.error.is_none());
        rev = resp.revision;
        read_us.push(elapsed);
        all_us.push(elapsed);

        let bpm = if i % 2 == 0 { 121.0 } else { 120.0 };
        let write_req = Request {
            version: PROTOCOL_VERSION,
            operation_id: format!("bench-w-{i}"),
            expected_revision: Some(rev),
            expected_document_generation: resp.document_generation,
            command: Command::Batch {
                label: format!("tempo {bpm}"),
                edits: vec![Edit::Tempo { bpm }],
            },
        };
        total_req_bytes += serde_json::to_vec(&write_req)?.len() + 1;
        let t1 = Instant::now();
        let wresp = session::call(&socket, &write_req)?;
        let welapsed = t1.elapsed().as_micros();
        connects += 1;
        total_resp_bytes += serde_json::to_vec(&wresp)?.len() + 1;
        assert!(wresp.error.is_none(), "{:?}", wresp.error);
        write_us.push(welapsed);
        all_us.push(welapsed);
    }

    // Measure in-process lock/execute time directly on the same session for comparison.
    let mut lock_us = Vec::with_capacity(20);
    for _ in 0..20 {
        let t0 = Instant::now();
        let _ = live.inspect()?;
        lock_us.push(t0.elapsed().as_micros());
    }

    read_us.sort_unstable();
    write_us.sort_unstable();
    all_us.sort_unstable();
    lock_us.sort_unstable();

    println!(
        "transport-bench (100 alternating R/W, 8192 notes): connects={connects} req_bytes={total_req_bytes} resp_bytes={total_resp_bytes}"
    );
    println!(
        "  all   p50={:.2} ms  p95={:.2} ms  max={:.2} ms",
        percentile(&all_us, 0.50),
        percentile(&all_us, 0.95),
        percentile(&all_us, 1.0),
    );
    println!(
        "  read  p50={:.2} ms  p95={:.2} ms",
        percentile(&read_us, 0.50),
        percentile(&read_us, 0.95),
    );
    println!(
        "  write p50={:.2} ms  p95={:.2} ms",
        percentile(&write_us, 0.50),
        percentile(&write_us, 0.95),
    );
    println!(
        "  in-process inspect (session lock+clone) p50={:.2} ms  p95={:.2} ms",
        percentile(&lock_us, 0.50),
        percentile(&lock_us, 0.95),
    );

    drop(live);
    let _ = drain.join();
    let _ = std::fs::remove_dir_all(&tmp_dir);
    Ok(())
}

#[cfg(not(unix))]
fn main() {
    println!("transport_bench requires Unix sockets");
}
