//! Dedicated test binary with a thread-local counting allocator enabled ONLY
//! around the warmed callback-equivalent audio path.
//!
//! Counts host allocations and frees without any formatting inside the measured
//! region, across 128, 257, and 1024 frame blocks and across SFZ, Sampler,
//! AudioClips, and SoundFont backends.

use daw_core::audio::{
    engine::{apply_callback_event, render_scheduled_block},
    mixer::{AudioEvent, Mixer, SamplerPadAudio, Strip, StripMeter},
    scheduling::{EventQueue, ScheduledEvent},
    sfz::{SfzInstrument, SfzSynth},
};
use ringbuf::{traits::{Consumer, Split}, HeapRb};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;

struct CountingAlloc;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
    static FREES: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        COUNTING.with(|c| {
            if c.get() {
                ALLOCS.with(|a| a.set(a.get() + 1));
            }
        });
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        COUNTING.with(|c| {
            if c.get() {
                FREES.with(|f| f.set(f.get() + 1));
            }
        });
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        COUNTING.with(|c| {
            if c.get() {
                ALLOCS.with(|a| a.set(a.get() + 1));
                FREES.with(|f| f.set(f.get() + 1));
            }
        });
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    ALLOCS.with(|a| a.set(0));
    FREES.with(|fr| fr.set(0));
    COUNTING.with(|c| c.set(true));
    let out = f();
    COUNTING.with(|c| c.set(false));
    let allocs = ALLOCS.with(|a| a.get());
    let frees = FREES.with(|fr| fr.get());
    (out, allocs, frees)
}

fn write_test_wav(path: &std::path::Path, sr: u32, frames: usize) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut w = hound::WavWriter::create(
        path,
        hound::WavSpec {
            channels: 2,
            sample_rate: sr,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        },
    )
    .unwrap();
    for i in 0..frames {
        let s = (std::f32::consts::TAU * 440.0 * i as f32 / sr as f32).sin() * 0.25;
        w.write_sample(s).unwrap();
        w.write_sample(s).unwrap();
    }
    w.finalize().unwrap();
}

fn build_sfz_mixer(sfz_dir: &std::path::Path) -> Mixer {
    let sr = 44_100u32;
    write_test_wav(&sfz_dir.join("note.wav"), sr, 4096);
    let sfz_path = sfz_dir.join("test.sfz");
    std::fs::write(
        &sfz_path,
        "<region>\nsample=note.wav\nlokey=0\nhikey=127\ngroup=1\nampeg_release=0.1\n\
         <region>\nsample=note.wav\nkey=64\noff_by=1\noff_mode=fast\n",
    )
    .unwrap();
    let inst = Arc::new(SfzInstrument::load(&sfz_path, sr).unwrap());
    let mut mixer = Mixer::new(
        sr,
        None,
        Arc::new(StripMeter::new()),
        [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())],
    );
    let mut strip = Strip::new(sr);
    strip.sfz = Some(SfzSynth::new(inst, sr));
    mixer.strips.push(strip);
    mixer
}

#[test]
fn sfz_callback_path_has_zero_host_allocations_and_frees() {
    let dir = std::env::temp_dir().join(format!(
        "daw-cb-alloc-sfz-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let mut mixer = build_sfz_mixer(&dir);
    let mut queue = EventQueue::new(4096);
    let (mut retire_tx, mut retire_rx) = HeapRb::new(4096).split();
    let (clap_tx, _clap_rx) = crossbeam_channel::unbounded();
    let mut lb = vec![0.0f32; 1024];
    let mut rb = vec![0.0f32; 1024];

    // Warm up mixer scratch/state outside measurement.
    mixer.render_block(&mut lb[..256], &mut rb[..256]);

    for block_size in [128usize, 257, 1024] {
        // Pre-populate scheduled events outside the callback measurement
        // (matching the sequencer/relay pushing into the ring off-thread).
        let mut frame = 0u64;
        for step in 0..8u64 {
            let pitch = 60 + (step % 5) as u8;
            queue
                .push(Box::new(ScheduledEvent {
                    frame,
                    generation: 1,
                    event: AudioEvent::NoteOn { strip: 0, pitch, velocity: 100 },
                }))
                .unwrap();
            queue
                .push(Box::new(ScheduledEvent {
                    frame: frame + 10,
                    generation: 1,
                    event: AudioEvent::RawCC { strip: 0, cc: 64, value: 127 },
                }))
                .unwrap();
            queue
                .push(Box::new(ScheduledEvent {
                    frame: frame + 40,
                    generation: 1,
                    event: AudioEvent::NoteOff { strip: 0, pitch },
                }))
                .unwrap();
            queue
                .push(Box::new(ScheduledEvent {
                    frame: frame + 60,
                    generation: 1,
                    event: AudioEvent::RawCC { strip: 0, cc: 64, value: 0 },
                }))
                .unwrap();
            frame += block_size as u64;
        }
        // Also queue a stale-generation event (seek), a panic, and queue pressure.
        queue
            .push(Box::new(ScheduledEvent {
                frame: 5,
                generation: 0,
                event: AudioEvent::NoteOn { strip: 0, pitch: 72, velocity: 90 },
            }))
            .unwrap();
        queue
            .push(Box::new(ScheduledEvent {
                frame: frame - 10,
                generation: 1,
                event: AudioEvent::Panic,
            }))
            .unwrap();

        let (_, allocs, frees) = measure_allocs(|| {
            let mut pos = 0u64;
            for _ in 0..10 {
                render_scheduled_block(
                    &mut mixer,
                    &mut queue,
                    pos,
                    1,
                    &mut lb[..block_size],
                    &mut rb[..block_size],
                    &mut retire_tx,
                    &clap_tx,
                );
                pos += block_size as u64;
            }
        });

        // Drain retirement ring off-thread (outside measurement).
        while retire_rx.try_pop().is_some() {}

        eprintln!("[F1] SFZ block={block_size}: allocs={allocs}, frees={frees}");
        assert_eq!(
            (allocs, frees),
            (0, 0),
            "SFZ callback path must perform zero host allocations/frees at {block_size} frames"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn report_callback_allocations_across_sampler_clips_and_replacement() {
    let sr = 44_100u32;
    let mut mixer = Mixer::new(
        sr,
        None,
        Arc::new(StripMeter::new()),
        [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())],
    );
    let mut strip = Strip::new(sr);
    let tone: Arc<Vec<f32>> = Arc::new((0..4096).map(|i| (i as f32 * 0.05).sin() * 0.25).collect());
    strip.pads.insert(36, SamplerPadAudio::new(Arc::clone(&tone), Arc::clone(&tone), 1.0));
    mixer.strips.push(strip);
    let mut clip_map = std::collections::HashMap::new();
    clip_map.insert(1u32, (Arc::clone(&tone), Arc::clone(&tone)));
    mixer.handle_event(AudioEvent::PreparedAudioClips { clips: clip_map });

    let mut queue = EventQueue::new(4096);
    let (mut retire_tx, mut retire_rx) = HeapRb::new(4096).split();
    let (clap_tx, _clap_rx) = crossbeam_channel::unbounded();
    let mut lb = vec![0.0f32; 1024];
    let mut rb = vec![0.0f32; 1024];
    mixer.render_block(&mut lb[..256], &mut rb[..256]);

    // Sampler + AudioClip trigger/end + replacement + panic across 128/257/1024.
    for block_size in [128usize, 257, 1024] {
        queue
            .push(Box::new(ScheduledEvent {
                frame: 0,
                generation: 1,
                event: AudioEvent::TriggerSample { strip: 0, pitch: 36, gain: 0.8 },
            }))
            .unwrap();
        queue
            .push(Box::new(ScheduledEvent {
                frame: 32,
                generation: 1,
                event: AudioEvent::TriggerAudioClip {
                    strip: 0,
                    clip_id: 1,
                    offset_sec: 0.0,
                    len_sec: 0.02,
                    gain: 0.7,
                    params: Default::default(),
                },
            }))
            .unwrap();
        // Replace audio_clips with an EMPTY map while the clip voice is active,
        // then render until the clip voice finishes! Its final Arc<Vec<f32>>
        // reference must be handed off to retire_tx (0 allocs AND 0 frees on RT).
        let replacement = AudioEvent::PreparedAudioClips {
            clips: std::collections::HashMap::new(),
        };
        let mut restore = std::collections::HashMap::new();
        restore.insert(1u32, (Arc::clone(&tone), Arc::clone(&tone)));

        let (_, sampler_allocs, sampler_frees) = measure_allocs(|| {
            let mut pos = 0u64;
            for step in 0..10 {
                render_scheduled_block(
                    &mut mixer,
                    &mut queue,
                    pos,
                    1,
                    &mut lb[..block_size],
                    &mut rb[..block_size],
                    &mut retire_tx,
                    &clap_tx,
                );
                if step == 1 {
                    apply_callback_event(
                        AudioEvent::PreparedAudioClips { clips: std::collections::HashMap::new() },
                        &mut mixer,
                        &mut retire_tx,
                        &clap_tx,
                    );
                }
                pos += block_size as u64;
            }
        });
        drop(replacement);
        mixer.handle_event(AudioEvent::PreparedAudioClips { clips: restore });
        while retire_rx.try_pop().is_some() {}
        eprintln!(
            "[F1/F2] Sampler+Clip+Swap block={block_size}: allocs={sampler_allocs}, frees={sampler_frees}"
        );
        assert_eq!(
            (sampler_allocs, sampler_frees),
            (0, 0),
            "Sampler+Clip+Swap callback path must perform zero allocations/frees at {block_size} frames"
        );
    }

    // Optional SoundFont backend report when GeneralUser.sf2 is present locally.
    let sf2 = std::path::Path::new("../../assets/GeneralUser.sf2");
    if sf2.exists() {
        let spec = daw_core::audio::mixer::StripSpec {
            audio_track: None,
            kind: daw_core::audio::mixer::StripKind::Melodic { font: None, bank: 0, preset: 0 },
            gain: 0.8,
            pan: 0.0,
            muted: false,
            effects: Default::default(),
            clap_instrument: None,
            clap_fx: Vec::new(),
            tuning_cents: 0.0,
            pitch_bend_range_semitones: 2,
            clip_voice_capacity: daw_core::audio::mixer::DEFAULT_CLIP_VOICE_CAPACITY,
            is_frozen: false,
            sidechain_source: None,
            is_sidechain_source: false,
        };
        let (strips, meters) = daw_core::audio::mixer::build_strips(&[spec], sf2, sr);
        for m in &meters {
            m.set_diagnostics_enabled(true);
        }
        let mut sf2_mixer = Mixer::new(
            sr,
            None,
            Arc::new(StripMeter::new()),
            [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())],
        );
        sf2_mixer.strips = strips;
        sf2_mixer.render_block(&mut lb[..256], &mut rb[..256]);
        let (_, sf2_allocs, sf2_frees) = measure_allocs(|| {
            sf2_mixer.handle_event(AudioEvent::NoteOn { strip: 0, pitch: 60, velocity: 100 });
            sf2_mixer.render_block(&mut lb[..256], &mut rb[..256]);
            sf2_mixer.handle_event(AudioEvent::NoteOff { strip: 0, pitch: 60 });
            sf2_mixer.render_block(&mut lb[..256], &mut rb[..256]);
        });
        eprintln!("[F1] SoundFont block=256: allocs={sf2_allocs}, frees={sf2_frees}");
    }
}
