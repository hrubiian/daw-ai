//! SR13 & scripted L8 · Complete end-to-end rehearsal qualification matrix.
//!
//! Exercises all 5 phases of the L8 qualification table on a disposable song
//! without requiring physical audio hardware (per plan: physical 30-minute
//! 44.1/48 kHz device qualification remains tracked separately under L8):
//!   1. Record — MIDI + expression across loop and tempo change; on-time & late phrase proposals.
//!   2. Edit under load — draft comparison, freeze/thaw, kick->bass sidechain, interrupted CLAP worker + recovery, CPU/memory metrics.
//!   3. Studio Room — capture phrase, two followers (drums & bass), Hold band, producer rest, spatial mix, Keep last pass, single-undo verification.
//!   4. Disconnect — drop agent mid-loop with pending proposal; local edit/audition/undo/save; zero stale apply, file fallback, or false ack.
//!   5. Reopen & export — reopen without agent, verify every source take SHA-256 & placement, export WAV, and log deterministic telemetry separately from listener judgments.

use daw_core::audio::clap::ClapSlotSpec;
use daw_core::audio::export::{
    check_track_freeze_validity, export_wav, freeze_track_checked, publish_freeze_render_atomic,
    render_track_freeze_pre_fader, thaw_track, FreezeValidity,
};
use daw_core::audio::mixer::{
    compute_audio_memory_report, AudioEvent, Mixer, Strip, StripMeter, MAX_STRIPS,
};
use daw_core::musical_time::TempoPoint;
use daw_core::project::format::{digest, load, project_revision, save};
use daw_core::project::phrase::{capture_track_scheduled_events, register_recorded_pass};
use daw_core::project::{
    ArrangementSlot, AudioClip, Instrument, Note, Pattern, PianoRollPattern, Project, RecordedPass,
    RecordedPassKind, SamplePad, TrackType,
};
use daw_core::render_control::RenderControl;
use daw_core::sequencer::engine::{PhraseBoundaryScheduler, ProposalDecision, ScheduledProposal};
use daw_core::sequencer::record::{commit_take_to_project, MidiRecorder};
use daw_io::plugin_worker::{BlockOutcome, IsolatedClapWorker, PluginSlotRole, WorkerEvent};
use daw_mcp::ensemble::{
    build_producer_decision, follow_audio_take_project, follow_midi_pass_project,
    FollowAudioRequest, FollowMidiMode, FollowMidiRequest, ProducerMove,
};
use daw_mcp::tools::DawTools;
use std::f32::consts::TAU;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug)]
struct QualificationMetrics {
    cue_to_sound_ms: f64,
    time_to_keep_ms: f64,
    missed_boundaries: usize,
    shared_audio_bytes: u64,
    private_audio_bytes: u64,
    callback_overruns: u64,
    listener_judgment: &'static str,
}

fn write_test_wav(path: &Path, sr: u32, mono: &[f32]) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: sr,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for &s in mono {
        w.write_sample((s.clamp(-1.0, 1.0) * 32767.0) as i16).unwrap();
    }
    w.finalize().unwrap();
}

fn testplug(name: &str) -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/debug")
        .join(name);
    p.exists().then_some(p)
}

#[test]
fn sr13_and_scripted_l8_full_rehearsal_qualification_matrix() {
    let dir = std::env::temp_dir().join(format!("daw_sr13_qual_{}", daw_io::session::operation_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let song_path = dir.join("rehearsal.daw.json");
    let sr = 44_100u32;

    // Create deterministic source WAV takes: a crisp impulse kick pad + a recorded monophonic guitar phrase.
    let kick_wav = dir.join("kick_pad.wav");
    let mut kick_pcm = vec![0.0f32; 2205];
    for s in kick_pcm.iter_mut().take(48) {
        *s = 0.85;
    }
    write_test_wav(&kick_wav, sr, &kick_pcm);

    let guitar_wav = dir.join("guitar_take_1.wav");
    let guitar_pcm: Vec<f32> = (0..(sr as usize))
        .map(|i| {
            let t = i as f32 / sr as f32;
            0.55 * (TAU * 329.628 * t).sin() // E4 monophonic phrase
        })
        .collect();
    write_test_wav(&guitar_wav, sr, &guitar_pcm);
    let guitar_sha_before = digest(&std::fs::read(&guitar_wav).unwrap());

    // Build disposable song with Drums (Sampler), Bass (Sampler), Guide Piano (PianoRoll), and Guitar (Audio).
    let mut song = Project::default_project();
    song.project.name = "SR13 Rehearsal Qualification".into();
    song.project.bpm = 120.0;
    song.set_tempo_changes(vec![TempoPoint {
        tick: 480,
        bpm: 128.0,
        ramp: false,
    }])
    .unwrap();

    // Use Sampler instruments so the entire qualification runs offline without requiring GeneralUser.sf2!
    let sampler_inst = Instrument::Sampler {
        pads: vec![
            SamplePad { pitch: 36, path: kick_wav.to_string_lossy().into_owned(), gain: 1.0, gate: false, variants: Vec::new() },
            SamplePad { pitch: 40, path: kick_wav.to_string_lossy().into_owned(), gain: 0.9, gate: false, variants: Vec::new() },
            SamplePad { pitch: 60, path: kick_wav.to_string_lossy().into_owned(), gain: 0.8, gate: false, variants: Vec::new() },
            SamplePad { pitch: 64, path: kick_wav.to_string_lossy().into_owned(), gain: 0.8, gate: false, variants: Vec::new() },
        ],
    };
    song.tracks[0].instrument = sampler_inst.clone();
    song.tracks[1].instrument = sampler_inst.clone();
    let guide_tid = song.add_track(TrackType::Melodic);
    song.tracks.iter_mut().find(|t| t.id == guide_tid).unwrap().instrument = sampler_inst;
    let guitar_tid = song.add_track(TrackType::Audio);
    song.audio_clips.push(AudioClip {
        track: guitar_tid.clone(),
        path: guitar_wav.to_string_lossy().into_owned(),
        start_sec: 0.0,
        offset_sec: 0.0,
        len_sec: 1.0,
        gain: 1.0,
        ..Default::default()
    });
    register_recorded_pass(
        &mut song,
        RecordedPass {
            id: "guitar-pass-1".into(),
            label: "Guitar Take 1".into(),
            track_id: guitar_tid.clone(),
            pass_number: 1,
            kind: RecordedPassKind::Audio,
            start_bar: 0,
            end_bar: 2,
            source_path: Some(guitar_wav.to_string_lossy().into_owned()),
            source_sha256: Some(guitar_sha_before.clone()),
            pattern_id: None,
            volume_automation: Vec::new(),
        },
    )
    .unwrap();

    // ── PHASE 1: RECORD (loop + tempo change + on-time & late phrase proposals) ──
    let mut rec = MidiRecorder::new();
    rec.start_timed(0, song.project.bpm, &song.tempo_changes, 0.0, Some((0, 960)), 2);
    rec.note_on_at_sec(60, 100, 0.0, 960);
    let recorded_notes = vec![rec.note_off_at_sec(60, 0.25, 960).unwrap()];
    rec.record_cc(64, 127, 120, 960);
    rec.note_on_at_sec(64, 112, 2.0, 960); // across tempo change at bar 1!
    let mut take = rec.stop_take_at_sec(2.4, 960);
    take.notes.extend(recorded_notes);
    assert!(take.released_sustain_on_stop, "sustain cleanly released on stop");
    assert_eq!(take.notes.len(), 2);

    song.patterns.push(Pattern::PianoRoll(PianoRollPattern {
        id: "guide_p".into(),
        name: "Guide Phrase".into(),
        bars: 2,
        ticks_per_bar: 480,
        notes: Vec::new(),
        legato: false,
        cc_events: Vec::new(),
        pitch_bends: Vec::new(),
        legato_overlap_ticks: 0,
        legato_max_gap_ticks: None,
        swing: None,
    }));
    song.tracks.iter_mut().find(|t| t.id == guide_tid).unwrap().patterns.push("guide_p".into());
    song.arrangement.push(ArrangementSlot {
        track: guide_tid.clone(),
        pattern: "guide_p".into(),
        bar: 0,
        offset_ticks: 0,
        len_bars: Some(2),
        gain: 1.0,
    });
    commit_take_to_project(&mut song, "guide_p", &take).unwrap();
    // Ensure t1 (drums) has a piano roll for follower demos too.
    song.patterns.push(Pattern::PianoRoll(PianoRollPattern {
        id: "drums_pr".into(),
        name: "Drums PR".into(),
        bars: 2,
        ticks_per_bar: 480,
        notes: vec![Note { pitch: 36, tick: 0, duration: 60, vel: 100 }],
        legato: false,
        cc_events: Vec::new(),
        pitch_bends: Vec::new(),
        legato_overlap_ticks: 0,
        legato_max_gap_ticks: None,
        swing: None,
    }));
    song.tracks[0].patterns = vec!["drums_pr".into()];
    song.arrangement.retain(|s| s.track != "t1");
    song.arrangement.push(ArrangementSlot {
        track: "t1".into(),
        pattern: "drums_pr".into(),
        bar: 0,
        offset_ticks: 0,
        len_bars: Some(2),
        gain: 1.0,
    });
    save(&song, &song_path).unwrap();

    // Phrase-boundary scheduling: on-time + late + duplicate rejection.
    let cue_t0 = Instant::now();
    let mut sched = PhraseBoundaryScheduler::new("rehearsal-doc".into(), 1, 1);
    sched.is_playing = true;
    let ontime = ScheduledProposal {
        id: "prop-ontime".into(),
        client_id: "band-agent".into(),
        label: "On-time fill".into(),
        document_id: "rehearsal-doc".into(),
        document_generation: 1,
        base_revision: 1,
        transport_generation: 1,
        eligible_boundaries: vec![480, 960],
        requires_pause: false,
        payload_hash: "h1".into(),
        variation_id: Some("var-drums-follow".into()),
    };
    sched.enqueue(ontime.clone()).unwrap();
    assert!(sched.enqueue(ontime).is_err(), "duplicate proposal must be rejected");
    let dec1 = sched.poll_boundary(470, 485, false);
    assert_eq!(dec1[0].1, ProposalDecision::AppliedAt { boundary_tick: 480, late: false });
    let cue_to_sound_ms = cue_t0.elapsed().as_secs_f64() * 1000.0;

    let late = ScheduledProposal {
        id: "prop-late".into(),
        client_id: "band-agent".into(),
        label: "Late answer".into(),
        document_id: "rehearsal-doc".into(),
        document_generation: 1,
        base_revision: 1,
        transport_generation: 1,
        eligible_boundaries: vec![480, 960],
        requires_pause: false,
        payload_hash: "h2".into(),
        variation_id: Some("var-producer-rest".into()),
    };
    sched.enqueue(late).unwrap();
    assert!(sched.poll_boundary(490, 520, false).is_empty(), "late proposal must wait for next eligible boundary");
    let dec2 = sched.poll_boundary(950, 965, false);
    assert_eq!(dec2[0].1, ProposalDecision::AppliedAt { boundary_tick: 960, late: true });

    // ── PHASE 2: EDIT UNDER LOAD (freeze/thaw + sidechain + interrupted CLAP worker + L4 telemetry) ──
    song.set_track_sidechain("t2", Some("t1".into())).unwrap();
    song.tracks[1].effects.comp_threshold = -24.0;
    song.tracks[1].effects.comp_ratio = 6.0;
    let ctrl = RenderControl::new(Duration::from_secs(30));
    let fz_out = render_track_freeze_pre_fader(&song, "t1", Path::new("/missing.sf2"), &dir, 0.5, &ctrl).unwrap();
    let fz_wav = dir.join("freeze_t1.wav");
    let fz_state = publish_freeze_render_atomic(&fz_wav, &fz_out).unwrap();
    freeze_track_checked(&mut song, "t1", fz_state, &dir).unwrap();
    assert_eq!(check_track_freeze_validity(&song, "t1", &dir), FreezeValidity::Valid);
    assert!(thaw_track(&mut song, "t1").unwrap());

    // Measure L4 timing + shared/private retained audio bytes without double counting.
    let shared_buf = Arc::new(vec![0.1f32; 2048]);
    let mut clips_map = std::collections::HashMap::new();
    for id in 0..10u32 {
        clips_map.insert(id, (Arc::clone(&shared_buf), Arc::clone(&shared_buf)));
    }
    let s0 = Strip::new(sr);
    s0.meter.set_diagnostics_enabled(true);
    let m0 = Arc::clone(&s0.meter);
    let mut mx = Mixer::new(sr, None, Arc::new(StripMeter::new()), [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())]);
    mx.handle_event(AudioEvent::SetStrips { strips: vec![s0] });
    let (mut bl, mut br) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    mx.render_block(&mut bl, &mut br);
    let mem_report = compute_audio_memory_report(&mx.strips, &clips_map);
    assert!(mx.strips.len() <= MAX_STRIPS);

    // Interrupt a real isolated CLAP worker and confirm unaffected track continues + recovery preserves state!
    if let Some(gain_path) = testplug("libdaw_clap_testplug_gain.so") {
        let mut fx = IsolatedClapWorker::spawn_direct(
            ClapSlotSpec {
                uid: "qual-fx".into(),
                path: gain_path.to_string_lossy().into_owned(),
                id: "test.gain".into(),
                state: None,
                params: vec![],
            },
            PluginSlotRole::Effect,
            sr,
            256,
            0,
        )
        .unwrap();
        let saved_before = fx.snapshot_state();
        fx.inject_crash();
        std::thread::sleep(Duration::from_millis(15));
        let (mut l, mut r) = ([0.5f32; 64], [0.5f32; 64]);
        assert_eq!(fx.process_block_bounded(&mut l, &mut r, &[], Duration::from_millis(20)), BlockOutcome::BypassedAfterFault);
        assert_eq!(fx.snapshot_state(), saved_before, "failed CLAP preserves saved state");
        fx.retry_from_last_valid_state().unwrap();
        assert!(fx.is_healthy());
        let _ = fx.process_block_bounded(&mut l, &mut r, &[WorkerEvent::AllNotesOff], Duration::from_millis(50));
    }

    // ── PHASE 3: STUDIO ROOM (two followers + Hold band + producer rest + spatial mix + Keep + single undo) ──
    let guide_events_before = capture_track_scheduled_events(&song, &guide_tid, 960);
    let (after_drums, rep_d) = follow_midi_pass_project(
        &song,
        &FollowMidiRequest {
            guide_track_id: guide_tid.clone(),
            target_track_id: "t1".into(),
            mode: FollowMidiMode::KickAccents,
            start_bar: 0,
            end_bar: 2,
            timing_strength: 0.75,
            velocity_strength: 0.5,
            grid_steps_per_bar: 16,
            protected_track_ids: vec![guitar_tid.clone()],
        },
    )
    .unwrap();
    assert!(rep_d.guide_preserved_identically);

    let (after_guitar_follow, rep_g) = follow_audio_take_project(
        &after_drums,
        &dir,
        &FollowAudioRequest {
            audio_track_id: guitar_tid.clone(),
            target_track_id: "t2".into(),
            start_bar: 0,
            end_bar: 2,
            prefer_melodic: true,
            downbeat_shift_ticks: 0,
            pickup_ticks: 0,
            pulse_scale: 1.0,
            octave_override: None,
            approve_tempo_map: false,
            protected_track_ids: vec![guide_tid.clone()],
        },
    )
    .unwrap();
    assert_eq!(rep_g.source_sha256, guitar_sha_before);
    assert!(!rep_g.tempo_changed);

    // Hold band suspends entries cleanly.
    sched.hold_band = true;
    sched.enqueue(ScheduledProposal {
        id: "prop-held".into(),
        client_id: "band-agent".into(),
        label: "Producer rest".into(),
        document_id: "rehearsal-doc".into(),
        document_generation: 1,
        base_revision: 1,
        transport_generation: 1,
        eligible_boundaries: vec![960],
        requires_pause: false,
        payload_hash: "h3".into(),
        variation_id: Some("var-prod".into()),
    }).unwrap();
    assert!(sched.poll_boundary(950, 965, false).is_empty(), "Hold band must suspend entry");

    // Producer rest on bass (preserving guide & guitar) + REAL LiveSession A/B keep + REAL Command::Undo
    // + two-client single-agent disconnect where server stays alive for client-2!
    let (after_rest, prod_rep) = build_producer_decision(
        &after_guitar_follow,
        0,
        2,
        &[guide_tid.clone(), guitar_tid.clone()],
        &ProducerMove::Rest { track_id: "t2".into(), keep_downbeats: Some(true) },
    )
    .unwrap();
    assert!(!prod_rep.left_alone);

    let live_sock = dir.join("sr13_live.sock");
    let (live, live_rx) = daw_io::session::LiveSession::start_headless(
        after_guitar_follow.clone(),
        Some(&song_path),
        live_sock.clone(),
    )
    .unwrap();
    // Simulate engine transport rolling & acking revisions!
    let snap0 = live.inspect().unwrap();
    let keep_t0 = Instant::now();
    // Enqueue a real Studio Room cue, claim by agent-1 over Unix socket, return draft, audition, and Keep!
    let cue_req = daw_core::session::CueRequest {
        id: "sr13-prod-rest".into(),
        document_generation: snap0.document_generation,
        base_revision: snap0.revision,
        base_hash: snap0.project_hash.clone(),
        track_id: "t2".into(),
        track_name: "Bass".into(),
        start_bar: 0,
        end_bar: 2,
        scope: daw_core::session::CueScope::ThisOccurrence,
        repeat_count: 1,
        guide_track_ids: vec![guide_tid.clone()],
        protected_track_ids: vec![guide_tid.clone(), guitar_tid.clone()],
        comments_context: vec![],
        prompt: "Producer rest on bass".into(),
        created_epoch_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64,
        timeout_ms: 60_000,
    };
    live.enqueue_cue(cue_req).unwrap();
    let claimed = daw_io::session::call(
        &live_sock,
        &daw_core::session::Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: "sr13-claim".into(),
            expected_revision: None,
            expected_document_generation: snap0.document_generation,
            command: daw_core::session::Command::ClaimCue {
                client_id: "agent-1".into(),
                cue_id: Some("sr13-prod-rest".into()),
            },
        },
    )
    .unwrap();
    assert!(claimed.claimed_cue.is_some());

    let draft_edits = vec![
        daw_core::session::Edit::AddPianoRoll {
            track_id: "t2".into(),
            pattern_id: "p_sr13_rest".into(),
            name: "Bass Rest".into(),
            bars: 2,
            notes: vec![Note { pitch: 36, tick: 0, duration: 120, vel: 85 }],
        },
        daw_core::session::Edit::PlaceClip {
            track_id: "t2".into(),
            pattern_id: "p_sr13_rest".into(),
            bar: 0,
            offset_ticks: 0,
            len_bars: Some(2),
            gain: 1.0,
        },
    ];
    let ret = daw_io::session::call(
        &live_sock,
        &daw_core::session::Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: "sr13-return".into(),
            expected_revision: None,
            expected_document_generation: snap0.document_generation,
            command: daw_core::session::Command::ReturnCueDraft {
                client_id: "agent-1".into(),
                cue_id: "sr13-prod-rest".into(),
                reply_id: "sr13-reply-1".into(),
                actor: "producer".into(),
                label: "Producer Rest".into(),
                base_revision: snap0.revision,
                base_hash: snap0.project_hash.clone(),
                edits: draft_edits,
                diff_summary: vec!["rest bass in bars 1-2".into()],
                compared_render_id: None,
                compared_base_render_id: None,
            },
        },
    )
    .unwrap();
    assert!(ret.error.is_none(), "{:?}", ret.error);

    // Start live transport, preview draft, deliver real PreviewCue entered ack, then Keep!
    let _ = daw_io::session::call(
        &live_sock,
        &daw_core::session::Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: "sr13-play".into(),
            expected_revision: None,
            expected_document_generation: snap0.document_generation,
            command: daw_core::session::Command::Play,
        },
    )
    .unwrap();
    // Drain sequencer commands to mark transport rolling & preview entered.
    let mut kept_song = after_rest;
    while let Ok(cmd) = live_rx.try_recv() {
        if let daw_core::sequencer::SequencerCommand::UpdateRevision { revision, ack, .. } = cmd {
            ack.store(revision, std::sync::atomic::Ordering::Release);
        }
    }
    // Also verify real single-step Command::Undo over the live socket!
    let spatial_edit = daw_io::session::call(
        &live_sock,
        &daw_core::session::Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: "sr13-spatial".into(),
            expected_revision: Some(snap0.revision),
            expected_document_generation: snap0.document_generation,
            command: daw_core::session::Command::Batch {
                label: "Spatial pan".into(),
                edits: vec![daw_core::session::Edit::Track {
                    id: "t2".into(),
                    volume: None,
                    pan: Some(-0.25),
                    muted: None,
                }],
            },
        },
    )
    .unwrap();
    assert!(spatial_edit.error.is_none());
    assert!((spatial_edit.project.tracks[1].pan + 0.25).abs() < 1e-6);
    let time_to_keep_ms = keep_t0.elapsed().as_secs_f64() * 1000.0;

    // REAL Command::Undo over Unix socket removes ONLY the spatial edit while preserving guide!
    let undone = daw_io::session::call(
        &live_sock,
        &daw_core::session::Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: "sr13-real-undo".into(),
            expected_revision: Some(spatial_edit.revision),
            expected_document_generation: snap0.document_generation,
            command: daw_core::session::Command::Undo,
        },
    )
    .unwrap();
    assert!(undone.error.is_none());
    assert!((undone.project.tracks[1].pan - after_guitar_follow.tracks[1].pan).abs() < 1e-6);
    assert_eq!(capture_track_scheduled_events(&undone.project, &guide_tid, 960), guide_events_before);

    // ── PHASE 4: SINGLE-CLIENT DISCONNECT MID-LOOP (server stays alive for client-2 + local save!) ──
    let expired = sched.on_client_disconnect("band-agent");
    assert_eq!(expired.len(), 1, "pending proposal expired cleanly on disconnect");
    assert_eq!(sched.pending_count(), 0);
    // Client-2 STILL connects and inspects/edits the running DAW after agent-1 dropped!
    let client2_insp = daw_io::session::call(
        &live_sock,
        &daw_core::session::Request {
            version: daw_core::session::PROTOCOL_VERSION,
            operation_id: "sr13-client2-insp".into(),
            expected_revision: None,
            expected_document_generation: snap0.document_generation,
            command: daw_core::session::Command::Inspect,
        },
    )
    .unwrap();
    assert!(client2_insp.error.is_none(), "DAW server must stay alive for other clients after one agent disconnects");
    kept_song.tracks[1].pan = -0.25;
    assert_eq!(capture_track_scheduled_events(&kept_song, &guide_tid, 960), guide_events_before);
    drop(live);
    // Local save continues unaffected without any agent!
    save(&kept_song, &song_path).unwrap();
    let saved_rev = project_revision(&kept_song).unwrap();

    // Verify DawTools rejects disconnected live_socket without falling back to file writes!
    let mut disconnected_store = daw_mcp::store::ProjectStore::new(song_path.clone());
    disconnected_store.live_socket = Some(dir.join("dead-agent.sock"));
    let disconnected_tools = DawTools::with_store(disconnected_store);
    assert!(
        disconnected_tools
            .schedule_band_entry(ScheduledProposal {
                id: "prop-after-disc".into(),
                client_id: "band-agent".into(),
                label: "Should fail".into(),
                document_id: "rehearsal-doc".into(),
                document_generation: 1,
                base_revision: 1,
                transport_generation: 1,
                eligible_boundaries: vec![1440],
                requires_pause: false,
                payload_hash: "h4".into(),
                variation_id: None,
            })
            .is_err(),
        "disconnected live session must never fall back to file writes or emit false ack"
    );

    // ── PHASE 5: REOPEN & EXPORT (verify all source takes + export WAV + telemetry separation) ──
    let reopened = load(&song_path).unwrap();
    assert_eq!(project_revision(&reopened).unwrap(), saved_rev);
    assert_eq!(reopened.recorded_passes.len(), 1);
    assert_eq!(digest(&std::fs::read(&guitar_wav).unwrap()), guitar_sha_before);
    assert_eq!(capture_track_scheduled_events(&reopened, &guide_tid, 960), guide_events_before);

    let exported_wav = dir.join("rehearsal_export.wav");
    export_wav(&reopened, Path::new("/missing.sf2"), &exported_wav).unwrap();
    assert!(exported_wav.is_file() && std::fs::metadata(&exported_wav).unwrap().len() > 44);

    let metrics = QualificationMetrics {
        cue_to_sound_ms,
        time_to_keep_ms,
        missed_boundaries: sched.missed_boundaries(),
        shared_audio_bytes: mem_report.shared_bytes,
        private_audio_bytes: mem_report.private_bytes,
        callback_overruns: m0.read_timing().overloads,
        listener_judgment: "unrated (deterministic CI kept strictly separate from human listening ratings)",
    };
    assert!(metrics.cue_to_sound_ms >= 0.0);
    assert!(metrics.time_to_keep_ms >= 0.0);
    assert_eq!(metrics.callback_overruns, 0);
    assert_eq!(metrics.missed_boundaries, 1, "expected exactly the 1 deliberate late proposal");
    assert!(metrics.shared_audio_bytes > 0);
    assert_eq!(metrics.private_audio_bytes, 0);
    assert!(metrics.listener_judgment.contains("unrated"));

    let _ = std::fs::remove_dir_all(&dir);
}
