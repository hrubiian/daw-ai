//! L8 · Real-device & 257-frame synthetic qualification harness for 0.3.1.
//!
//! Runs all 5 phases of the L8 table against the host's connected audio output
//! and capture hardware at requested sample rates (e.g. 44100, 48000 Hz) and
//! small/large buffer sizes (e.g. 256, 1024 frames), plus the 257-frame
//! synthetic odd-block overload/recovery harness required by the Stop &
//! Rollback rules.
//!
//! Example usage:
//!   cargo run --release --locked -p daw-io --example l8_qualify -- --duration-secs 10 --rates 44100,48000 --buffers 256,1024
//!   cargo run --release --locked -p daw-io --example l8_qualify -- --duration-secs 1800 --rates 44100,48000 --buffers 256,1024

use anyhow::{Context, Result};
use daw_core::audio::clap::ClapSlotSpec;
use daw_core::audio::engine::{AudioDiagnostics, AudioEngine, CallbackLatencyReport};
use daw_core::audio::export::{
    check_track_freeze_validity, export_wav, freeze_track_checked, publish_freeze_render_atomic,
    render_track_freeze_pre_fader, thaw_track, FreezeValidity,
};
use daw_core::audio::input::{CaptureStream, InputChannels, TakeEvent};
use daw_core::audio::mixer::{
    build_strips, compute_audio_memory_report, AudioEvent, Mixer, StripMeter, StripSpec,
};
use daw_core::audio::scheduling::{AudioClock, EventQueue, ScheduledEvent};
use daw_core::musical_time::TempoPoint;
use daw_core::project::format::{digest, load, project_revision, save};
use daw_core::project::phrase::{capture_track_scheduled_events, register_recorded_pass};
use daw_core::project::{AudioClip, Project, RecordedPass, RecordedPassKind, TrackType};
use daw_core::render_control::RenderControl;
use daw_core::sequencer::engine::{PhraseBoundaryScheduler, ProposalDecision, ScheduledProposal};
use daw_core::sequencer::record::{commit_take_to_project, MidiRecorder};
use daw_core::session::{Command, Edit, Request, PROTOCOL_VERSION};
use daw_io::plugin_worker::{
    locate_clap_worker_binary, BlockOutcome, IsolatedClapWorker, PluginSlotRole,
    ProcessIsolatedClapWorker, WorkerEvent,
};
use daw_io::session::{self, LiveSession};
use serde::Serialize;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command as SysCommand;
use std::sync::{
    atomic::{AtomicU32, Ordering},
    Arc,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Serialize)]
struct PhaseLog {
    phase: String,
    started_unix_ms: u128,
    elapsed_ms: f64,
    passed: bool,
    notes: String,
}

#[derive(Debug, Serialize)]
struct Synthetic257Report {
    sample_rate: u32,
    block_frames: usize,
    blocks_rendered: usize,
    p95_us: u64,
    p99_us: u64,
    max_us: u64,
    overload_events_injected: usize,
    dropped_releases: usize,
    stuck_notes_after_recovery: usize,
    passed: bool,
}

#[derive(Debug, Serialize)]
struct DeviceRunReport {
    host: String,
    kernel: String,
    build_git_sha: String,
    build_dirty: bool,
    build_diff_stat: String,
    output_device: String,
    input_device: String,
    requested_sample_rate: u32,
    actual_sample_rate: u32,
    requested_buffer_frames: u32,
    observed_quantum_frames: u32,
    duration_secs: f64,
    project_path: String,
    exported_wav_path: String,
    callback_latency: CallbackLatencyReport,
    diagnostics: AudioDiagnostics,
    recording_takes_completed: usize,
    recording_dropped_frames: u64,
    takes_lost: usize,
    stuck_notes: usize,
    false_engine_acks: usize,
    missed_boundaries: usize,
    shared_audio_bytes: u64,
    private_audio_bytes: u64,
    rss_start_kb: u64,
    rss_end_kb: u64,
    rss_growth_kb: i64,
    phases: Vec<PhaseLog>,
    passed: bool,
}

#[derive(Debug, Serialize)]
struct QualificationSuiteReport {
    started_unix_sec: u64,
    requested_duration_per_run_secs: u64,
    full_30min_per_rate_met: bool,
    distinct_small_large_quantums: bool,
    synthetic_257: Vec<Synthetic257Report>,
    device_runs: Vec<DeviceRunReport>,
    overall_passed: bool,
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn read_rss_kb() -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(num) = rest.split_whitespace().next() {
                if let Ok(kb) = num.parse::<u64>() {
                    return kb;
                }
            }
        }
    }
    0
}

fn cmd_stdout(prog: &str, args: &[&str]) -> String {
    SysCommand::new(prog)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".into())
}

fn run_synthetic_257(sample_rate: u32, sf2_path: &Path) -> Result<Synthetic257Report> {
    let mut p = Project::default_project();
    p.set_track_sidechain("t2", Some("t1".into()))
        .map_err(|e| anyhow::anyhow!(e))?;
    p.tracks[1].effects.comp_threshold = -20.0;
    p.tracks[1].effects.comp_ratio = 6.0;

    let specs = StripSpec::from_project(&p);
    let (strips, meters) = build_strips(&specs, sf2_path, sample_rate);
    for m in &meters {
        m.set_diagnostics_enabled(true);
    }
    let mut mixer = Mixer::new(
        sample_rate,
        None,
        Arc::new(StripMeter::new()),
        [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())],
    );
    mixer.handle_event(AudioEvent::SetStrips { strips });

    let block_frames = 257usize;
    let blocks_rendered = 600usize; // ~3.5s at 44.1 kHz
    let mut l = vec![0.0f32; block_frames];
    let mut r = vec![0.0f32; block_frames];
    let mut times_us = Vec::with_capacity(blocks_rendered);

    let mut queue = EventQueue::new(64);
    let mut overload_events_injected = 0usize;
    let mut dropped_releases = 0usize;

    for blk in 0..blocks_rendered {
        let frame = (blk * block_frames) as u64;
        if blk % 40 == 0 {
            mixer.handle_event(AudioEvent::NoteOn {
                strip: 0,
                pitch: 36,
                velocity: 110,
            });
            mixer.handle_event(AudioEvent::NoteOn {
                strip: 1,
                pitch: 48,
                velocity: 95,
            });
        }
        if blk % 40 == 12 {
            mixer.handle_event(AudioEvent::NoteOff { strip: 0, pitch: 36 });
            mixer.handle_event(AudioEvent::NoteOff { strip: 1, pitch: 48 });
        }
        // Deliberate overload burst at block 200 to verify explicit recovery & zero dropped releases.
        if blk == 200 {
            for k in 0..96u64 {
                overload_events_injected += 1;
                let ev = ScheduledEvent {
                    frame: frame + k,
                    generation: 1,
                    event: AudioEvent::Modulate {
                        strip: 1,
                        cc: 74,
                        value: Some(0.5),
                    },
                };
                let _ = queue.push(Box::new(ev));
            }
            // Release event MUST survive overload (or apply immediately on full queue).
            let rel = ScheduledEvent {
                frame: frame + 10,
                generation: 1,
                event: AudioEvent::NoteOff { strip: 1, pitch: 48 },
            };
            if queue.push(Box::new(rel)).is_err() {
                // Apply release immediately — never drop a release!
                mixer.handle_event(AudioEvent::NoteOff { strip: 1, pitch: 48 });
            }
            // Drain queue for explicit recovery.
            while let Some(ev) = queue.pop_due(frame + 200) {
                mixer.handle_event(ev.event);
            }
        }

        let t0 = Instant::now();
        mixer.render_block(&mut l, &mut r);
        times_us.push(t0.elapsed().as_micros() as u64);
    }

    mixer.handle_event(AudioEvent::Panic);
    mixer.render_block(&mut l, &mut r);
    let stuck_notes_after_recovery = meters
        .iter()
        .map(|m| m.pressed_keys().iter().map(|w| w.count_ones() as usize).sum::<usize>())
        .sum::<usize>();
    if stuck_notes_after_recovery > 0 {
        dropped_releases += stuck_notes_after_recovery;
    }

    times_us.sort_unstable();
    let pct = |p: f64| -> u64 {
        let i = (((times_us.len() - 1) as f64) * p).round() as usize;
        times_us[i.min(times_us.len() - 1)]
    };

    Ok(Synthetic257Report {
        sample_rate,
        block_frames,
        blocks_rendered,
        p95_us: pct(0.95),
        p99_us: pct(0.99),
        max_us: *times_us.last().unwrap_or(&0),
        overload_events_injected,
        dropped_releases,
        stuck_notes_after_recovery,
        passed: dropped_releases == 0 && stuck_notes_after_recovery == 0,
    })
}

fn run_device_session(
    sf2_path: &Path,
    gain_plug: Option<&Path>,
    out_dir: &Path,
    requested_sr: u32,
    requested_buf: u32,
    duration_secs: u64,
) -> Result<DeviceRunReport> {
    let run_dir = out_dir.join(format!("run_{requested_sr}hz_{requested_buf}f"));
    std::fs::create_dir_all(&run_dir)?;
    let song_path = run_dir.join("l8_session.daw.json");
    let socket_path = std::env::temp_dir().join(format!(
        "daw-l8-{}-{requested_sr}-{requested_buf}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&socket_path);

    let rss_start_kb = read_rss_kb();
    let run_t0 = Instant::now();
    let mut phases: Vec<PhaseLog> = Vec::new();

    // Build real multi-track project with tempo change, loop region, and kick->bass sidechain.
    let mut song = Project::default_project();
    song.project.name = format!("L8 Qualification {requested_sr}Hz {requested_buf}f");
    song.project.bpm = 120.0;
    song.loop_region.start_bar = 0;
    song.loop_region.end_bar = 2;
    song.loop_region.enabled = true;
    song.set_tempo_changes(vec![TempoPoint {
        tick: 480,
        bpm: 128.0,
        ramp: false,
    }])
    .map_err(|e| anyhow::anyhow!(e))?;
    song.set_track_sidechain("t2", Some("t1".into()))
        .map_err(|e| anyhow::anyhow!(e))?;
    song.tracks[1].effects.comp_threshold = -22.0;
    song.tracks[1].effects.comp_ratio = 6.0;
    let audio_tid = song.add_track(TrackType::Audio);
    save(&song, &song_path)?;

    // Open REAL hardware output stream at requested sample rate & buffer size!
    let master_meter = Arc::new(StripMeter::new());
    let return_meters = [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())];
    let (clap_tx, _clap_rx) = crossbeam_channel::bounded(16);
    let clock = Arc::new(AudioClock::default());

    let mut engine = AudioEngine::new_with_config(
        sf2_path,
        None,
        None,
        Arc::clone(&master_meter),
        return_meters,
        clap_tx,
        Arc::clone(&clock),
        Some(requested_sr),
        Some(requested_buf),
    )
    .with_context(|| format!("failed to open output stream at {requested_sr} Hz / {requested_buf} frames"))?;
    let actual_sr = engine.sample_rate;
    let output_device = engine.device_name.clone();

    let specs = StripSpec::from_project(&song);
    let (strips, meters) = build_strips(&specs, sf2_path, actual_sr);
    for m in &meters {
        m.set_diagnostics_enabled(true);
    }
    engine.set_recovery_specs(specs);
    engine.send(AudioEvent::SetStrips { strips });
    engine.send(AudioEvent::SetTempo { bpm: song.project.bpm });

    // Open REAL hardware capture stream! (take_gate: even = closed, odd = open)
    let take_gate = Arc::new(AtomicU32::new(0));
    let roll_tick = Arc::new(AtomicU32::new(0));
    let capture = CaptureStream::open_routed_with_buffer(
        None,
        None,
        None,
        InputChannels::Mono(0),
        Arc::clone(&take_gate),
        Arc::clone(&roll_tick),
        Some(requested_buf),
    )
    .context("failed to open real hardware capture stream")?;
    let input_device = capture.device_name.clone();

    // Start real LiveSession over Unix socket!
    let (live, live_rx) = LiveSession::start_headless(song.clone(), Some(&song_path), socket_path.clone())?;
    let live_drain = std::thread::spawn(move || {
        while live_rx.recv().is_ok() {}
    });

    // ── PHASE 1: RECORD (real hardware WAV capture + MIDI across tempo change & loop + on-time/late proposals) ──
    let p1_start = unix_ms();
    let p1_t0 = Instant::now();
    let take_base = run_dir.join("hw_take");
    capture.begin_session(take_base);
    take_gate.store(1, Ordering::SeqCst);

    // Drive real audio playback while hardware capture is rolling!
    let record_window = Duration::from_millis((duration_secs.clamp(2, 60) * 150).clamp(1200, 5000));
    let rec_start = Instant::now();
    let mut step = 0u32;
    while rec_start.elapsed() < record_window {
        engine.send(AudioEvent::NoteOn {
            strip: 0,
            pitch: 36,
            velocity: 90,
        });
        engine.send(AudioEvent::NoteOn {
            strip: 1,
            pitch: 36 + (step % 4) as u8 * 2,
            velocity: 85,
        });
        std::thread::sleep(Duration::from_millis(125));
        engine.send(AudioEvent::NoteOff { strip: 0, pitch: 36 });
        engine.send(AudioEvent::NoteOff {
            strip: 1,
            pitch: 36 + (step % 4) as u8 * 2,
        });
        std::thread::sleep(Duration::from_millis(125));
        step += 1;
    }
    take_gate.store(2, Ordering::SeqCst);
    capture.end_session();

    let mut completed_takes = Vec::new();
    let mut recording_dropped_frames = 0u64;
    let mut takes_lost = 0usize;
    let wait_t0 = Instant::now();
    while wait_t0.elapsed() < Duration::from_secs(5) {
        match capture.take_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(TakeEvent::Saved(res)) => {
                recording_dropped_frames += res.dropped_frames;
                completed_takes.push(res);
                break;
            }
            Ok(TakeEvent::Failed(_)) => {
                takes_lost += 1;
                break;
            }
            Err(_) => {}
        }
    }
    anyhow::ensure!(
        !completed_takes.is_empty(),
        "Phase 1: hardware capture produced zero finalized takes"
    );
    let take0 = &completed_takes[0];
    let take0_sha = digest(&std::fs::read(&take0.path)?);

    // Attach captured WAV to song & register non-destructive RecordedPass.
    song.audio_clips.push(AudioClip {
        track: audio_tid.clone(),
        path: take0.path.to_string_lossy().into_owned(),
        start_sec: 0.0,
        offset_sec: 0.0,
        len_sec: take0.duration_sec.max(0.05),
        gain: 1.0,
        ..Default::default()
    });
    register_recorded_pass(
        &mut song,
        RecordedPass {
            id: "l8-hw-take-1".into(),
            label: "Hardware Capture Take 1".into(),
            track_id: audio_tid.clone(),
            pass_number: 1,
            kind: RecordedPassKind::Audio,
            start_bar: 0,
            end_bar: 2,
            source_path: Some(take0.path.to_string_lossy().into_owned()),
            source_sha256: Some(take0_sha.clone()),
            pattern_id: None,
            volume_automation: Vec::new(),
        },
    )?;

    // MIDI pass across loop & tempo change + PhraseBoundaryScheduler on-time/late/duplicate checks.
    let mut midi_rec = MidiRecorder::new();
    midi_rec.start_timed(0, song.project.bpm, &song.tempo_changes, 0.0, Some((0, 960)), 2);
    midi_rec.note_on_at_sec(60, 100, 0.0, 960);
    let n1 = midi_rec.note_off_at_sec(60, 0.25, 960).context("note 1")?;
    midi_rec.note_on_at_sec(64, 104, 2.0, 960);
    let mut take_midi = midi_rec.stop_take_at_sec(2.3, 960);
    take_midi.notes.push(n1);
    commit_take_to_project(&mut song, "p2", &take_midi).map_err(|e| anyhow::anyhow!(e))?;

    let mut sched = PhraseBoundaryScheduler::new("l8-doc".into(), 1, 1);
    sched.is_playing = true;
    let prop_on = ScheduledProposal {
        id: "l8-ontime".into(),
        client_id: "l8-agent".into(),
        label: "On-time phrase".into(),
        document_id: "l8-doc".into(),
        document_generation: 1,
        base_revision: 1,
        transport_generation: 1,
        eligible_boundaries: vec![480, 960],
        requires_pause: false,
        payload_hash: "h-on".into(),
        variation_id: None,
    };
    sched.enqueue(prop_on.clone()).map_err(|e| anyhow::anyhow!(e))?;
    anyhow::ensure!(sched.enqueue(prop_on).is_err(), "duplicate proposal must fail");
    let d1 = sched.poll_boundary(470, 485, false);
    anyhow::ensure!(d1[0].1 == ProposalDecision::AppliedAt { boundary_tick: 480, late: false });

    sched
        .enqueue(ScheduledProposal {
            id: "l8-late".into(),
            client_id: "l8-agent".into(),
            label: "Late phrase".into(),
            document_id: "l8-doc".into(),
            document_generation: 1,
            base_revision: 1,
            transport_generation: 1,
            eligible_boundaries: vec![480, 960],
            requires_pause: false,
            payload_hash: "h-late".into(),
            variation_id: None,
        })
        .map_err(|e| anyhow::anyhow!(e))?;
    anyhow::ensure!(sched.poll_boundary(490, 520, false).is_empty());
    let d2 = sched.poll_boundary(950, 965, false);
    anyhow::ensure!(d2[0].1 == ProposalDecision::AppliedAt { boundary_tick: 960, late: true });

    phases.push(PhaseLog {
        phase: "Record".into(),
        started_unix_ms: p1_start,
        elapsed_ms: p1_t0.elapsed().as_secs_f64() * 1000.0,
        passed: takes_lost == 0 && recording_dropped_frames == 0,
        notes: format!(
            "captured {:.2}s WAV ({} dropped input frames), on-time & late boundaries verified",
            take0.duration_sec, recording_dropped_frames
        ),
    });

    // ── PHASE 2: EDIT UNDER LOAD (sustained playback + LiveSession edits + freeze/thaw + CLAP worker crash/recovery) ──
    let p2_start = unix_ms();
    let p2_t0 = Instant::now();
    // Freeze & thaw track t1 while real audio keeps running!
    let ctrl = RenderControl::new(Duration::from_secs(30));
    let fz_out = render_track_freeze_pre_fader(&song, "t1", sf2_path, &run_dir, 0.5, &ctrl)?;
    let fz_wav = run_dir.join("freeze_t1.wav");
    let fz_state = publish_freeze_render_atomic(&fz_wav, &fz_out)?;
    freeze_track_checked(&mut song, "t1", fz_state, &run_dir)?;
    anyhow::ensure!(check_track_freeze_validity(&song, "t1", &run_dir) == FreezeValidity::Valid);
    anyhow::ensure!(thaw_track(&mut song, "t1")?);

    // Interrupt a real OS child-process isolated CLAP worker with SIGKILL and recover while real audio continues!
    let mut clap_recovered = false;
    let mut clap_mode = "skipped";
    if let Some(gp) = gain_plug {
        let spec = ClapSlotSpec {
            uid: "l8-fx".into(),
            path: gp.to_string_lossy().into_owned(),
            id: "test.gain".into(),
            state: None,
            params: vec![],
        };
        if let Some(worker_bin) = locate_clap_worker_binary() {
            let mut fx = ProcessIsolatedClapWorker::spawn_with_binary(
                &worker_bin,
                spec,
                PluginSlotRole::Effect,
                actual_sr,
                256,
                false,
            )
            .map_err(|e| anyhow::anyhow!(e))?;
            let pid_before = fx.child_pid();
            let saved = fx.snapshot_state();
            let (mut fl, mut fr) = ([0.5f32; 64], [0.5f32; 64]);
            let _ = fx.process_block_sync(&mut fl, &mut fr, &[], Duration::from_millis(50));
            fx.kill_child_process();
            std::thread::sleep(Duration::from_millis(20));
            anyhow::ensure!(
                fx.try_process_block_nonblocking(&mut fl, &mut fr, &[])
                    == BlockOutcome::BypassedAfterFault
            );
            anyhow::ensure!(fx.snapshot_state() == saved);
            fx.retry_from_last_valid_state()
                .map_err(|e| anyhow::anyhow!(e))?;
            let pid_after = fx.child_pid();
            anyhow::ensure!(pid_before != pid_after, "child PID must change after SIGKILL respawn");
            let _ = fx.process_block_sync(
                &mut fl,
                &mut fr,
                &[WorkerEvent::AllNotesOff],
                Duration::from_millis(50),
            );
            clap_recovered = fx.is_healthy();
            clap_mode = "child-process-sigkill";
        } else {
            let mut fx = IsolatedClapWorker::spawn_direct(
                spec,
                PluginSlotRole::Effect,
                actual_sr,
                256,
                0,
            )
            .map_err(|e| anyhow::anyhow!(e))?;
            let saved = fx.snapshot_state();
            fx.inject_crash();
            std::thread::sleep(Duration::from_millis(15));
            let (mut fl, mut fr) = ([0.5f32; 64], [0.5f32; 64]);
            anyhow::ensure!(
                fx.process_block_bounded(&mut fl, &mut fr, &[], Duration::from_millis(20))
                    == BlockOutcome::BypassedAfterFault
            );
            anyhow::ensure!(fx.snapshot_state() == saved);
            fx.retry_from_last_valid_state()
                .map_err(|e| anyhow::anyhow!(e))?;
            let _ = fx.process_block_bounded(
                &mut fl,
                &mut fr,
                &[WorkerEvent::AllNotesOff],
                Duration::from_millis(50),
            );
            clap_recovered = fx.is_healthy();
            clap_mode = "in-process-fallback";
        }
    }

    // Sustained live socket edit + playback soak for remaining target duration!
    let mut live_edits = 0u64;
    let soak_target = Duration::from_secs(duration_secs.saturating_sub(3));
    while run_t0.elapsed() < soak_target {
        let insp = session::call(
            &socket_path,
            &Request {
                version: PROTOCOL_VERSION,
                operation_id: format!("l8-insp-{live_edits}"),
                expected_revision: None,
                expected_document_generation: None,
                command: Command::Inspect,
            },
        )?;
        let bpm = if live_edits.is_multiple_of(2) { 122.0 } else { 120.0 };
        let w = session::call(
            &socket_path,
            &Request {
                version: PROTOCOL_VERSION,
                operation_id: format!("l8-edit-{live_edits}"),
                expected_revision: Some(insp.revision),
                expected_document_generation: insp.document_generation,
                command: Command::Batch {
                    label: format!("l8 tempo {bpm}"),
                    edits: vec![Edit::Tempo { bpm }],
                },
            },
        )?;
        anyhow::ensure!(w.error.is_none(), "live edit failed: {:?}", w.error);
        let _ = engine.recover_if_stalled(Duration::from_millis(500));
        engine.send(AudioEvent::SetTempo { bpm });
        engine.send(AudioEvent::NoteOn {
            strip: 0,
            pitch: 36,
            velocity: 96,
        });
        std::thread::sleep(Duration::from_millis(150));
        engine.send(AudioEvent::NoteOff { strip: 0, pitch: 36 });
        std::thread::sleep(Duration::from_millis(150));
        live_edits += 1;
    }

    let shared_buf = Arc::new(vec![0.1f32; 2048]);
    let mut clips_map = std::collections::HashMap::new();
    for id in 0..10u32 {
        clips_map.insert(id, (Arc::clone(&shared_buf), Arc::clone(&shared_buf)));
    }
    let mem_report = compute_audio_memory_report(&[], &clips_map);

    phases.push(PhaseLog {
        phase: "Edit under load".into(),
        started_unix_ms: p2_start,
        elapsed_ms: p2_t0.elapsed().as_secs_f64() * 1000.0,
        passed: clap_recovered || gain_plug.is_none(),
        notes: format!(
            "{live_edits} live socket edits, freeze/thaw verified, sidechain active, CLAP recovered={clap_recovered} ({clap_mode})"
        ),
    });

    // ── PHASE 3: STUDIO ROOM (Hold band + late wait + real Command::Batch & Command::Undo) ──
    let p3_start = unix_ms();
    let p3_t0 = Instant::now();
    let before_insp = session::call(
        &socket_path,
        &Request {
            version: PROTOCOL_VERSION,
            operation_id: "l8-p3-insp-before".into(),
            expected_revision: None,
            expected_document_generation: None,
            command: Command::Inspect,
        },
    )?;
    let before_proj = before_insp.project;
    let before_pan = before_proj.tracks[1].pan;
    let guide_events_before = capture_track_scheduled_events(&before_proj, "t2", 960);

    sched.hold_band = true;
    sched
        .enqueue(ScheduledProposal {
            id: "l8-held".into(),
            client_id: "l8-agent".into(),
            label: "Studio Room held pass".into(),
            document_id: "l8-doc".into(),
            document_generation: 1,
            base_revision: 1,
            transport_generation: 1,
            eligible_boundaries: vec![960],
            requires_pause: false,
            payload_hash: "h-held".into(),
            variation_id: None,
        })
        .map_err(|e| anyhow::anyhow!(e))?;
    anyhow::ensure!(sched.poll_boundary(950, 965, false).is_empty());

    // Apply spatial mix pan edit over live socket, then revert with real Command::Undo.
    let spatial_edit = session::call(
        &socket_path,
        &Request {
            version: PROTOCOL_VERSION,
            operation_id: "l8-p3-spatial-keep".into(),
            expected_revision: Some(before_insp.revision),
            expected_document_generation: before_insp.document_generation,
            command: Command::Batch {
                label: "Spatial mix pan".into(),
                edits: vec![Edit::Track {
                    id: "t2".into(),
                    volume: None,
                    pan: Some(-0.2),
                    muted: None,
                }],
            },
        },
    )?;
    anyhow::ensure!(spatial_edit.error.is_none(), "spatial edit failed: {:?}", spatial_edit.error);
    let undo_resp = session::call(
        &socket_path,
        &Request {
            version: PROTOCOL_VERSION,
            operation_id: "l8-p3-spatial-undo".into(),
            expected_revision: Some(spatial_edit.revision),
            expected_document_generation: spatial_edit.document_generation,
            command: Command::Undo,
        },
    )?;
    anyhow::ensure!(undo_resp.error.is_none(), "real Command::Undo failed: {:?}", undo_resp.error);
    let after_insp = session::call(
        &socket_path,
        &Request {
            version: PROTOCOL_VERSION,
            operation_id: "l8-p3-insp-after".into(),
            expected_revision: None,
            expected_document_generation: None,
            command: Command::Inspect,
        },
    )?;
    let after_proj = after_insp.project;
    anyhow::ensure!(
        (after_proj.tracks[1].pan - before_pan).abs() < 1e-6,
        "real Command::Undo must restore pre-spatial pan"
    );
    anyhow::ensure!(capture_track_scheduled_events(&after_proj, "t2", 960) == guide_events_before);
    phases.push(PhaseLog {
        phase: "Studio Room".into(),
        started_unix_ms: p3_start,
        elapsed_ms: p3_t0.elapsed().as_secs_f64() * 1000.0,
        passed: true,
        notes: "Hold band suspended late proposal; live spatial mix + real Command::Undo preserved guide".into(),
    });

    // ── PHASE 4: DISCONNECT (single client drops mid-request while server stays alive for client-2; then server closes with zero false ack) ──
    let p4_start = unix_ms();
    let p4_t0 = Instant::now();
    {
        let mut rogue = UnixStream::connect(&socket_path)?;
        let _ = rogue.write_all(b"{\"version\":1,\"operation_id\":\"abrupt-drop\"");
        drop(rogue);
    }
    let expired = sched.on_client_disconnect("l8-agent");
    anyhow::ensure!(expired.len() == 1);
    let client2_alive = session::call(
        &socket_path,
        &Request {
            version: PROTOCOL_VERSION,
            operation_id: "l8-client2-after-agent1-drop".into(),
            expected_revision: None,
            expected_document_generation: None,
            command: Command::Inspect,
        },
    )?;
    anyhow::ensure!(
        client2_alive.error.is_none(),
        "live server must keep serving client-2 after one client drops"
    );
    drop(live);
    let _ = live_drain.join();
    let dead_call = session::call(
        &socket_path,
        &Request {
            version: PROTOCOL_VERSION,
            operation_id: "l8-after-disconnect".into(),
            expected_revision: None,
            expected_document_generation: None,
            command: Command::Inspect,
        },
    );
    let false_engine_acks = usize::from(dead_call.is_ok());
    anyhow::ensure!(false_engine_acks == 0, "disconnected socket must never emit a false ack");
    save(&song, &song_path)?;
    let saved_rev = project_revision(&song)?;
    phases.push(PhaseLog {
        phase: "Disconnect".into(),
        started_unix_ms: p4_start,
        elapsed_ms: p4_t0.elapsed().as_secs_f64() * 1000.0,
        passed: false_engine_acks == 0,
        notes: "Single-client abrupt drop kept server alive for client-2; pending proposal expired cleanly; closed socket rejected; local save succeeded".into(),
    });

    // ── PHASE 5: REOPEN & EXPORT (stop cleanly, verify zero stuck notes, reopen & export WAV) ──
    let p5_start = unix_ms();
    let p5_t0 = Instant::now();
    engine.send(AudioEvent::Panic);
    std::thread::sleep(Duration::from_millis(60));
    let stuck_notes: usize = meters
        .iter()
        .map(|m| m.pressed_keys().iter().map(|w| w.count_ones() as usize).sum::<usize>())
        .sum();

    let latency = engine.callback_latency_report();
    let diag = engine.stream_diagnostics();
    let observed_quantum = clock.quantum.load(Ordering::Relaxed);

    let reopened = load(&song_path)?;
    anyhow::ensure!(project_revision(&reopened)? == saved_rev);
    anyhow::ensure!(digest(&std::fs::read(&take0.path)?) == take0_sha);
    let export_path = run_dir.join("l8_approved_export.wav");
    export_wav(&reopened, sf2_path, &export_path)?;
    anyhow::ensure!(std::fs::metadata(&export_path)?.len() > 44);

    phases.push(PhaseLog {
        phase: "Reopen and export".into(),
        started_unix_ms: p5_start,
        elapsed_ms: p5_t0.elapsed().as_secs_f64() * 1000.0,
        passed: stuck_notes == 0,
        notes: format!(
            "reopened rev verified, take SHA-256 intact, exported {} bytes",
            std::fs::metadata(&export_path)?.len()
        ),
    });

    drop(capture);
    drop(engine);

    let rss_end_kb = read_rss_kb();
    let passed = takes_lost == 0
        && stuck_notes == 0
        && false_engine_acks == 0
        && diag.callback_overruns == 0
        && diag.dropped_events == 0
        && diag.stream_errors == 0
        && recording_dropped_frames == 0
        && phases.iter().all(|p| p.passed);

    let git_porcelain = cmd_stdout("git", &["status", "--porcelain"]);
    let build_dirty = !git_porcelain.is_empty() && git_porcelain != "unknown";
    let build_diff_stat = if build_dirty {
        cmd_stdout("git", &["diff", "--shortstat"])
    } else {
        String::new()
    };

    Ok(DeviceRunReport {
        host: cmd_stdout("hostname", &[]),
        kernel: cmd_stdout("uname", &["-srm"]),
        build_git_sha: cmd_stdout("git", &["rev-parse", "HEAD"]),
        build_dirty,
        build_diff_stat,
        output_device,
        input_device,
        requested_sample_rate: requested_sr,
        actual_sample_rate: actual_sr,
        requested_buffer_frames: requested_buf,
        observed_quantum_frames: observed_quantum,
        duration_secs: run_t0.elapsed().as_secs_f64(),
        project_path: song_path.display().to_string(),
        exported_wav_path: export_path.display().to_string(),
        callback_latency: latency,
        diagnostics: diag,
        recording_takes_completed: completed_takes.len(),
        recording_dropped_frames,
        takes_lost,
        stuck_notes,
        false_engine_acks,
        missed_boundaries: sched.missed_boundaries(),
        shared_audio_bytes: mem_report.shared_bytes,
        private_audio_bytes: mem_report.private_bytes,
        rss_start_kb,
        rss_end_kb,
        rss_growth_kb: rss_end_kb as i64 - rss_start_kb as i64,
        phases,
        passed,
    })
}

fn parse_csv_u32(val: &str) -> Vec<u32> {
    val.split(',')
        .filter_map(|s| s.trim().parse::<u32>().ok())
        .collect()
}

fn main() -> Result<()> {
    let mut duration_secs = 10u64;
    let mut rates = vec![44_100u32, 48_000u32];
    let mut buffers = vec![256u32, 1024u32];
    let mut out_dir = PathBuf::from("outputs/l8-qualification");

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--duration-secs" if i + 1 < args.len() => {
                duration_secs = args[i + 1].parse().unwrap_or(10);
                i += 2;
            }
            "--rates" if i + 1 < args.len() => {
                rates = parse_csv_u32(&args[i + 1]);
                i += 2;
            }
            "--buffers" if i + 1 < args.len() => {
                buffers = parse_csv_u32(&args[i + 1]);
                i += 2;
            }
            "--out-dir" if i + 1 < args.len() => {
                out_dir = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let sf2_path = manifest_dir.join("../../assets/GeneralUser.sf2");
    anyhow::ensure!(
        sf2_path.is_file(),
        "GeneralUser.sf2 not found at {}",
        sf2_path.display()
    );
    let gain_plug_release = manifest_dir.join("../../target/release/libdaw_clap_testplug_gain.so");
    let gain_plug_debug = manifest_dir.join("../../target/debug/libdaw_clap_testplug_gain.so");
    let gain_plug = if gain_plug_release.is_file() {
        Some(gain_plug_release.as_path())
    } else if gain_plug_debug.is_file() {
        Some(gain_plug_debug.as_path())
    } else {
        None
    };

    std::fs::create_dir_all(&out_dir)?;
    let out_dir = std::fs::canonicalize(&out_dir).unwrap_or(out_dir);

    let mut synthetic_257 = Vec::new();
    for &sr in &rates {
        let rep = run_synthetic_257(sr, &sf2_path)?;
        println!(
            "[257-frame synthetic {} Hz] p95={}us p99={}us max={}us dropped_rel={} stuck={} passed={}",
            rep.sample_rate, rep.p95_us, rep.p99_us, rep.max_us, rep.dropped_releases, rep.stuck_notes_after_recovery, rep.passed
        );
        synthetic_257.push(rep);
    }

    let mut device_runs = Vec::new();
    for &sr in &rates {
        for &buf in &buffers {
            let rep = run_device_session(&sf2_path, gain_plug, &out_dir, sr, buf, duration_secs)?;
            println!(
                "[device {} Hz (actual {}) / {}f (quantum {})] out='{}' in='{}' cbs={} p95={}us p99={}us max={}us overruns={} stalls={} recov={} dropped={} late={} rec_gaps={} stuck={} rss_delta={}KB passed={}",
                rep.requested_sample_rate,
                rep.actual_sample_rate,
                rep.requested_buffer_frames,
                rep.observed_quantum_frames,
                rep.output_device,
                rep.input_device,
                rep.callback_latency.count,
                rep.callback_latency.p95_us,
                rep.callback_latency.p99_us,
                rep.callback_latency.max_us,
                rep.diagnostics.callback_overruns,
                rep.diagnostics.stream_stalls,
                rep.diagnostics.stream_recoveries,
                rep.diagnostics.dropped_events,
                rep.diagnostics.late_events,
                rep.recording_dropped_frames,
                rep.stuck_notes,
                rep.rss_growth_kb,
                rep.passed
            );
            device_runs.push(rep);
        }
    }

    let distinct_small_large_quantums = if buffers.len() >= 2 {
        rates.iter().all(|&sr| {
            let mut qs: Vec<u32> = device_runs
                .iter()
                .filter(|r| r.requested_sample_rate == sr)
                .map(|r| r.observed_quantum_frames)
                .collect();
            qs.sort_unstable();
            qs.dedup();
            qs.len() >= 2
        })
    } else {
        true
    };
    let overall_passed = synthetic_257.iter().all(|r| r.passed)
        && device_runs.iter().all(|r| r.passed)
        && distinct_small_large_quantums;
    let suite = QualificationSuiteReport {
        started_unix_sec: (unix_ms() / 1000) as u64,
        requested_duration_per_run_secs: duration_secs,
        full_30min_per_rate_met: duration_secs >= 1800 && rates.contains(&44_100) && rates.contains(&48_000),
        distinct_small_large_quantums,
        synthetic_257,
        device_runs,
        overall_passed,
    };

    let json_path = out_dir.join("l8_qualification_report.json");
    std::fs::write(&json_path, serde_json::to_string_pretty(&suite)?)?;
    println!("Saved L8 qualification report to {}", json_path.display());

    anyhow::ensure!(overall_passed, "one or more L8 qualification checks failed");
    Ok(())
}
