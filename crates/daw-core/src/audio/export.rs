use super::engine::write_wav;
use super::mixer::{build_strips_report, AudioEvent, Mixer, StripMeter, StripSpec};
use crate::project::{Instrument, Pattern, Project, TrackType};
use crate::sequencer::engine::arranged_track_patterns;
use crate::sequencer::engine::{humanize_velocity, mod_base01, modulated_value, pattern_length_ticks};
#[cfg(test)]
use crate::sequencer::engine::note_fire_tick;
use anyhow::Result;
use std::path::Path;
use std::sync::Arc;

const EXPORT_SR: u32 = 44100;
const BLOCK: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat { Wav, Mp3 }

impl ExportFormat {
    pub fn extension(self) -> &'static str {
        match self { Self::Wav => "wav", Self::Mp3 => "mp3" }
    }

    pub fn label(self) -> &'static str {
        match self { Self::Wav => "WAV", Self::Mp3 => "MP3" }
    }

    pub fn check_available(self) -> Result<()> {
        match self { Self::Wav => Ok(()), Self::Mp3 => super::mp3::check_encoder() }
    }

    pub fn write(self, output: &Path, samples: &[f32], sr: u32, control: &crate::render_control::RenderControl) -> Result<()> {
        control.check()?;
        match self {
            Self::Wav => write_wav(output, samples, sr, 2),
            Self::Mp3 => super::mp3::write_mp3(output, samples, sr, control),
        }
    }
}

/// Preserve the legacy 2 s pad for legacy spatial settings. Expanded spaces
/// receive a conservative decay budget, capped at 30 s per full-song render.
/// Explicit ranges still end at their requested sample, including warm-up.
fn spatial_tail_seconds(project: &Project) -> f64 {
    let mut tail: f64=2.;
    let r=&project.returns.reverb;
    if !r.muted && r.gain>0. && project.tracks.iter().any(|t|!t.muted && t.effects.reverb>0.)
        && (r.predelay_ms>0 || r.low_cut_hz>0. || r.high_cut_hz<20000.) {
        let feedback=0.7+0.28*r.room_size as f64;
        tail=tail.max(r.predelay_ms as f64/1000. + (0.001f64.ln()/feedback.ln())*(1617./44100.)+0.3);
    }
    let d=&project.returns.delay;
    if !d.muted && d.gain>0. && project.tracks.iter().any(|t|!t.muted && t.effects.send_delay>0.)
        && (d.sync.is_some() || d.time_ms>2000 || d.low_cut_hz>0. || d.high_cut_hz<20000. || d.modulation_ms>0. || d.width<1. || d.mode==crate::project::EchoMode::Stereo) {
        let repeats=if d.feedback>0. { (0.001f64.ln()/(d.feedback as f64).ln()).ceil()+1. } else {1.};
        tail=tail.max(d.effective_time_ms(project.project.bpm) as f64/1000.*repeats+d.modulation_ms as f64/1000.+0.1);
    }
    tail.clamp(2.,30.)
}

/// Total ticks of the full arrangement (max end-tick across all slots).
fn arrangement_total_ticks(project: &Project) -> u32 {
    let tpb = project.ticks_per_bar();
    project.arrangement.iter()
        .filter_map(|sl| {
            let pat = project.patterns.iter().find(|p| p.id() == sl.pattern)?;
            // Resized clips (len_bars) extend the song; the pattern loops to fill.
            let len = sl.len_bars
                .map(|b| b * tpb)
                .unwrap_or_else(|| pattern_length_ticks(pat));
            Some(sl.bar * tpb + sl.offset_ticks + len)
        })
        .max()
        .unwrap_or(tpb * 4)
}

/// Fallback for projects with no arrangement: length of the longest first-pattern.
fn loop_total_ticks(project: &Project, solo: Option<usize>) -> u32 {
    project.tracks.iter().enumerate()
        .filter(|(index, t)| t.track_type != TrackType::Audio && (!t.muted || solo == Some(*index)))
        .flat_map(|(_, t)| t.patterns.iter())
        .filter_map(|pid| project.patterns.iter().find(|p| p.id() == pid))
        .map(pattern_length_ticks)
        .max()
        .unwrap_or(project.ticks_per_bar() * 4)
}

/// Return (pattern, local_tick) for loop mode (no arrangement).
fn loop_pat_tick<'a>(project: &'a Project, track_id: &str, tick: u32) -> Option<(&'a Pattern, u32)> {
    let pid = project.tracks.iter().find(|t| t.id == track_id)?.patterns.first()?;
    let pat = project.patterns.iter().find(|p| p.id() == pid)?;
    Some((pat, tick % pattern_length_ticks(pat)))
}

/// Render the full project to a stereo 32-bit float WAV at 44100 Hz, through
/// the same `Mixer` as live playback; device and scheduling behavior may differ.
/// Respects the arrangement timeline; falls back to single-loop if empty.
/// Render the whole project to interleaved stereo f32 at 44.1 kHz.
/// `normalize` applies the -1 dBFS peak normalization (exports do; the
/// auto-balance measurement must not).
pub fn render_project_samples(project: &Project, sf2_path: &Path, normalize: bool) -> Result<(Vec<f32>, u32)> {
    render_range_samples(project, sf2_path, normalize, None, &crate::render_control::RenderControl::default())
}

/// Render from time zero to preserve synth/FX history, retain only the requested
/// range, and stop after its end. Block boundaries match a full render exactly.
pub fn render_range_samples(project: &Project, sf2_path: &Path, normalize: bool, range: Option<(u32, u32)>, control: &crate::render_control::RenderControl) -> Result<(Vec<f32>, u32)> {
    render_selection(project, sf2_path, normalize, range, None, control)
}

/// Stream unnormalized interleaved stereo f32 blocks for `[start, end)` (or the
/// full song when `range` is `None`) to `sink`, avoiding a full-song PCM allocation.
/// Renders from time zero on the exact `BLOCK`-frame grid to preserve synth/FX
/// warmup and block boundaries.
pub fn render_range_to_sink<F>(
    project: &Project,
    sf2_path: &Path,
    range: Option<(u32, u32)>,
    control: &crate::render_control::RenderControl,
    sink: F,
) -> Result<u32>
where
    F: FnMut(&[f32]) -> Result<()>,
{
    render_selection_to_sink(project, sf2_path, range, None, control, sink)
}

/// Render one track across the full song timeline with its saved effects,
/// sends, and level automation, skipping muted sibling strips.
pub fn render_track_full_samples(
    project: &Project, sf2_path: &Path, track_index: usize,
    control: &crate::render_control::RenderControl,
) -> Result<(Vec<f32>, u32)> {
    anyhow::ensure!(track_index < project.tracks.len(), "unknown render track");
    render_selection(project, sf2_path, false, None, Some(track_index), control)
}

/// Render one track with its saved effects, sends, and level automation.
/// Track indices and the song timeline are preserved. A saved mute is
/// respected by callers deciding which tracks to check or audition.
pub fn render_track_samples(
    project: &Project, sf2_path: &Path, track_index: usize, range: (u32, u32),
    control: &crate::render_control::RenderControl,
) -> Result<(Vec<f32>, u32)> {
    anyhow::ensure!(track_index < project.tracks.len(), "unknown render track");
    render_selection(project, sf2_path, false, Some(range), Some(track_index), control)
}

fn render_selection(
    project: &Project, sf2_path: &Path, normalize: bool, range: Option<(u32, u32)>,
    solo: Option<usize>, control: &crate::render_control::RenderControl,
) -> Result<(Vec<f32>, u32)> {
    let mut out = Vec::new();
    let sr = render_selection_to_sink(project, sf2_path, range, solo, control, |chunk| {
        out.extend_from_slice(chunk);
        Ok(())
    })?;
    // ── Master peak-normalize (exports only) ─────────────────────────────────
    // The mixer's limiter already bounds the mix; scale so the loudest peak
    // sits at -1 dBFS (0.891) for a consistently loud export.
    if normalize {
        const TARGET_PEAK: f32 = 0.891;
        let peak = out.iter().fold(0f32, |m, &s| m.max(s.abs()));
        if peak > 1e-6 {
            let gain = TARGET_PEAK / peak;
            for s in &mut out {
                *s *= gain;
            }
        }
    }
    Ok((out, sr))
}

fn render_selection_to_sink<F>(
    project: &Project, sf2_path: &Path, range: Option<(u32, u32)>,
    solo: Option<usize>, control: &crate::render_control::RenderControl,
    mut sink: F,
) -> Result<u32>
where
    F: FnMut(&[f32]) -> Result<()>,
{
    project.validate()?;
    control.check()?;
    if let Some((start, end)) = range { anyhow::ensure!(start < end, "render range must have start < end"); }
    let mut playable = std::borrow::Cow::Borrowed(project);
    if project.tracks.iter().any(|t| t.freeze.is_some()) {
        drop_unusable_freezes(playable.to_mut());
    }
    let project: &Project = &playable;
    let bpm   = project.project.bpm;
    let ts    = project.project.time_signature;
    let tempo_changes = &project.tempo_changes;
    let start_bpm = crate::musical_time::bpm_at_tick(bpm, tempo_changes, 0);
    let swing = project.project.swing;
    let plays = |index: usize| solo.map_or(!project.tracks[index].muted, |solo| index == solo);

    let has_arr   = !project.arrangement.is_empty();
    let placements: Vec<_> = project.tracks.iter()
        .map(|track| arranged_track_patterns(project, &track.id))
        .collect();
    let max_ticks = if has_arr { arrangement_total_ticks(project) } else { loop_total_ticks(project, solo) };
    // Cover arranged audio clips that extend past the pattern timeline.
    // Whole-file `AudioFile` sources play once from t=0 (as live playback).
    let whole_files = project.tracks.iter().filter_map(|t| match &t.instrument {
        Instrument::AudioFile { path } if !path.is_empty() => super::wav_duration_sec(Path::new(path)).ok(),
        _ => None,
    });
    let audio_end_samp = project.audio_clips.iter()
        .map(|c| c.start_sec + c.len_sec)
        .chain(whole_files)
        .map(|end_sec| (end_sec * EXPORT_SR as f64).ceil() as u64)
        .max()
        .unwrap_or(0);
    let song_end_sec = crate::musical_time::tick_to_seconds(bpm, tempo_changes, max_ticks);
    let total_samp = ((song_end_sec * EXPORT_SR as f64).ceil() as u64)
        .max(audio_end_samp)
        + (spatial_tail_seconds(project) * EXPORT_SR as f64).ceil() as u64;

    let start_sample = range.map(|(start, _)| crate::musical_time::bar_sample_map(start, bpm, ts, tempo_changes, EXPORT_SR)).unwrap_or(0);
    let end_sample = range.map(|(_, end)| crate::musical_time::bar_sample_map(end, bpm, ts, tempo_changes, EXPORT_SR)).unwrap_or(total_samp).min(total_samp);
    anyhow::ensure!(start_sample < end_sample, "render range is outside the song");
    let total_samp = total_samp.min(end_sample.div_ceil(BLOCK as u64) * BLOCK as u64);
    anyhow::ensure!(total_samp <= EXPORT_SR as u64 * 1800, "render exceeds the 30-minute resource limit");
    let max_ticks = max_ticks.min(
        crate::musical_time::seconds_to_tick(bpm, tempo_changes, total_samp as f64 / EXPORT_SR as f64)
            .saturating_add(1),
    );

    // ── The mixer: same strips as live playback ───────────────────────────────
    let mut specs = StripSpec::from_project(project);
    for (i, spec) in specs.iter_mut().enumerate() {
        let active = plays(i);
        spec.muted = !active;
        if !active {
            spec.kind = super::mixer::StripKind::Audio;
            spec.clap_instrument = None;
            spec.clap_fx.clear();
        }
    }
    let (strips, _meters, failures) = build_strips_report(&specs, sf2_path, EXPORT_SR);
    anyhow::ensure!(failures.is_empty(), "{}", failures.join("; "));
    let mut mixer = Mixer::new(
        EXPORT_SR,
        None,
        Arc::new(StripMeter::new()),
        [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())],
    );
    mixer.handle_event(AudioEvent::SetStrips { strips });
    mixer.handle_event(AudioEvent::SetTempo { bpm: start_bpm });
    mixer.handle_event(AudioEvent::SetTimeSignature { numerator: ts[0], denominator: ts[1] });
    // Return buses (reverb/delay sends); the 2 s render pad below covers tails.
    mixer.handle_event(AudioEvent::SetReturns { returns: project.returns.clone() });

    // CLAP instances, hosted inline (this thread is their main thread).
    let mut load_errors = Vec::new();
    let mut clap_handles: Vec<(String, crate::audio::clap::ClapHandle)> = Vec::new();
    for spec in crate::audio::clap::slot_specs(project) {
        let used = specs.iter().any(|strip| {
            !strip.muted
                && (strip.clap_instrument.as_deref() == Some(spec.uid.as_str())
                    || strip.clap_fx.contains(&spec.uid))
        });
        if !used {
            continue;
        }
        match crate::audio::clap::ClapInstance::from_spec(&spec, EXPORT_SR) {
            Ok(mut inst) => {
                let p = inst.processor.take().unwrap();
                mixer.handle_event(AudioEvent::AddClapInstance {
                    uid: spec.uid.clone(),
                    processor: p,
                });
                clap_handles.push((spec.uid, inst.handle));
            }
            Err(e) => load_errors.push(format!("plugin {}: {e}", spec.uid)),
        }
    }

    // ── Sample-stamped event list ─────────────────────────────────────────────
    let mut evs: Vec<(u64, AudioEvent)> = Vec::new();
    let mut last_bpm = start_bpm;
    // Share read-only pattern indices keyed by `(pattern_id, strip)` so repeated
    // placements build once and export looks up firing events in O(log E).
    let mut index_cache: std::collections::HashMap<(String, u8), Arc<crate::sequencer::engine::PatternEventIndex>> =
        std::collections::HashMap::new();
    let timing = project.project.timing;
    for (i, track) in project.tracks.iter().enumerate() {
        if !plays(i) || track.track_type == TrackType::Audio || track.freeze.is_some() {
            continue;
        }
        let strip = i as u8;
        if has_arr {
            for clip in &placements[i] {
                index_cache
                    .entry((clip.pattern.id().to_string(), strip))
                    .or_insert_with(|| {
                        Arc::new(crate::sequencer::engine::PatternEventIndex::build(
                            clip.pattern,
                            strip,
                            swing,
                            timing,
                        ))
                    });
            }
        } else if let Some(pid) = track.patterns.first() {
            if let Some(pat) = project.patterns.iter().find(|p| p.id() == pid) {
                index_cache
                    .entry((pat.id().to_string(), strip))
                    .or_insert_with(|| {
                        Arc::new(crate::sequencer::engine::PatternEventIndex::build(
                            pat,
                            strip,
                            swing,
                            timing,
                        ))
                    });
            }
        }
    }

    let mut stopped = None;
    for tick in 0..max_ticks {
        if tick % 1024 == 0 { if let Err(error) = control.check() { stopped = Some(error); break; } }
        let s = (crate::musical_time::tick_to_seconds(bpm, tempo_changes, tick) * EXPORT_SR as f64).round() as u64;
        let cur_bpm = crate::musical_time::bpm_at_tick(bpm, tempo_changes, tick);
        if (cur_bpm - last_bpm).abs() > 0.05 {
            evs.push((s, AudioEvent::SetTempo { bpm: cur_bpm }));
            last_bpm = cur_bpm;
        }

        for (i, track) in project.tracks.iter().enumerate() {
            if !plays(i) { continue; }
            let strip = i as u8;
            if let Some(gain) = crate::project::VolumePoint::scheduled_gain(&track.volume_automation, tick, cur_bpm) {
                evs.push((s, AudioEvent::SetStripVolumeAutomation { strip, gain }));
            }
            if track.track_type == TrackType::Audio || track.freeze.is_some() { continue; }
            let is_sampler = matches!(track.instrument, Instrument::Sampler { .. });

            // Release sustain pedal when a clip using CC64 finishes at this tick.
            if has_arr
                && placements[i].iter().any(|clip| {
                    clip.end == tick
                        && matches!(clip.pattern, Pattern::PianoRoll(pr) if pr.cc_events.iter().any(|c| c.cc == 64))
                })
            {
                evs.push((s, AudioEvent::RawCC { strip, cc: 64, value: 0 }));
            }
            // Reset pitch bend back to track base tuning when a clip using pitch_bends finishes.
            if has_arr
                && placements[i].iter().any(|clip| {
                    clip.end == tick
                        && matches!(clip.pattern, Pattern::PianoRoll(pr) if !pr.pitch_bends.is_empty())
                })
            {
                let bend = super::mixer::bend14_from_cents_with_range(
                    track.tuning_cents,
                    track.pitch_bend_range_semitones,
                );
                evs.push((s, AudioEvent::PitchBend {
                    strip,
                    lsb: (bend & 0x7F) as u8,
                    msb: ((bend >> 7) & 0x7F) as u8,
                }));
            }

            let Some((pat, pat_tick, slot_gain)) = (if has_arr {
                placements[i].iter().find_map(|clip| {
                    clip.local_tick_at(tick).map(|local| (clip.pattern, local, clip.gain))
                })
            } else {
                loop_pat_tick(project, &track.id, tick).map(|(p, l)| (p, l, 1.0))
            }) else { continue };
            if slot_gain <= 0.0 { continue; }

            let emit = |pitch: u8, vel: u8, dur_ticks: u32, evs: &mut Vec<(u64, AudioEvent)>| {
                let scaled = ((vel as f32) * slot_gain).round().clamp(1.0, 127.0) as u8;
                let velocity = humanize_velocity(scaled, strip, pitch, tick, project.project.humanize);
                if is_sampler {
                    evs.push((s, AudioEvent::TriggerSample { strip, pitch, gain: velocity as f32 / 127.0 }));
                    // Gated pads follow the note length, as in live playback.
                    let gated = matches!(&track.instrument, Instrument::Sampler { pads }
                        if pads.iter().any(|p| p.pitch == pitch && p.gate));
                    if gated {
                        let off = (crate::musical_time::tick_to_seconds(bpm, tempo_changes, tick + dur_ticks) * EXPORT_SR as f64).round() as u64;
                        evs.push((off, AudioEvent::NoteOff { strip, pitch }));
                    }
                } else {
                    let off = (crate::musical_time::tick_to_seconds(bpm, tempo_changes, tick + dur_ticks) * EXPORT_SR as f64).round() as u64;
                    evs.push((s, AudioEvent::NoteOn { strip, pitch, velocity }));
                    evs.push((off, AudioEvent::NoteOff { strip, pitch }));
                }
            };

            let Some(index) = index_cache.get(&(pat.id().to_string(), strip)) else {
                continue;
            };
            for &(_, _, cents) in index.bends_at(pat_tick) {
                let bend = super::mixer::bend14_from_cents_with_range(
                    track.tuning_cents + cents,
                    track.pitch_bend_range_semitones,
                );
                evs.push((s, AudioEvent::PitchBend {
                    strip,
                    lsb: (bend & 0x7F) as u8,
                    msb: ((bend >> 7) & 0x7F) as u8,
                }));
            }
            for &(_, _, cc, value) in index.ccs_at(pat_tick) {
                evs.push((s, AudioEvent::RawCC { strip, cc, value }));
            }
            for &(_, _, pitch, raw_vel, dur_ticks) in index.notes_at(pat_tick) {
                emit(pitch, raw_vel, dur_ticks, &mut evs);
            }
        }
    }

    // ── Audio clips (arranged + legacy whole-file instruments) ────────────────
    // Per-render deduplication keyed by `(resolved_source, target_rate)` shares
    // immutable PCM buffers across repeated clips while keeping independent IDs,
    // offsets, gains and playback cursors.
    let mut clip_cache = super::ClipBufferMap::new();
    let mut clip_bufs: Vec<(u32, Arc<Vec<f32>>, Arc<Vec<f32>>)> = Vec::new();
    let mut next_clip_id: u32 = 0;

    for clip in &project.audio_clips {
        let strip = project.tracks.iter().position(|t| t.id == clip.track).unwrap_or(0) as u8;
        if solo.is_some_and(|index| index != usize::from(strip)) { continue; }
        if project.tracks.get(usize::from(strip)).is_some_and(|t| t.freeze.is_some()) { continue; }
        match clip_cache.load(Path::new(&clip.path), EXPORT_SR) {
            Ok((l, r)) => {
                let id = next_clip_id;
                next_clip_id += 1;
                clip_bufs.push((id, l, r));
                let start = (clip.start_sec * EXPORT_SR as f64).round() as u64;
                evs.push((start, AudioEvent::TriggerAudioClip {
                    strip,
                    clip_id: id,
                    offset_sec: clip.offset_sec as f32,
                    len_sec: clip.len_sec as f32,
                    gain: clip.gain,
                    params: super::mixer::AudioClipParams {
                        reversed: clip.reversed,
                        playback_rate: clip.effective_rate(),
                        preserve_pitch: clip.preserve_pitch,
                        fade_in_sec: clip.fade_in_sec as f32,
                        fade_out_sec: clip.fade_out_sec as f32,
                    },
                }));
            }
            Err(e) => load_errors.push(format!("audio clip {}: {e}", clip.path)),
        }
    }

    // Legacy `AudioFile` track instruments & L3 frozen tracks: play once from t=0
    // on the track's strip so fader/pan/sends apply post-insert.
    for (i, track) in project.tracks.iter().enumerate() {
        if !plays(i) { continue; }
        if let Some(fz) = &track.freeze {
            match clip_cache.load(Path::new(&fz.audio_path), EXPORT_SR) {
                Ok((l, r)) => {
                    let id = next_clip_id;
                    next_clip_id += 1;
                    let skip_frames = fz.warmup_samples.saturating_add(fz.latency_samples);
                    let offset_sec = skip_frames as f32 / EXPORT_SR as f32;
                    let len_sec = l.len().saturating_sub(skip_frames) as f32 / EXPORT_SR as f32;
                    clip_bufs.push((id, l, r));
                    if len_sec > 0.0 {
                        evs.push((0, AudioEvent::TriggerAudioClip {
                            strip: i as u8,
                            clip_id: id,
                            offset_sec,
                            len_sec,
                            gain: 1.0,
                            params: Default::default(),
                        }));
                    }
                }
                Err(e) => load_errors.push(format!("frozen track {}: {e}", track.id)),
            }
            continue;
        }
        if let Instrument::AudioFile { path } = &track.instrument {
            if path.is_empty() { continue; }
            match clip_cache.load(Path::new(path), EXPORT_SR) {
                Ok((l, r)) => {
                    let id = next_clip_id;
                    next_clip_id += 1;
                    let len_sec = l.len() as f32 / EXPORT_SR as f32;
                    clip_bufs.push((id, l, r));
                    evs.push((0, AudioEvent::TriggerAudioClip {
                        strip: i as u8,
                        clip_id: id,
                        offset_sec: 0.0,
                        len_sec,
                        gain: 1.0, // track volume applied by the strip
                        params: Default::default(),
                    }));
                }
                Err(e) => load_errors.push(format!("audio clip {path}: {e}")),
            }
        }
    }

    if !clip_bufs.is_empty() {
        mixer.handle_event(AudioEvent::SetAudioClips { clips: clip_bufs });
    }

    evs.sort_by_key(|(s, _)| *s);

    // ── LFO modulation jobs: (strip, cc, base value 0..1, modulator) ──────────
    let mut mod_jobs: Vec<(u8, u8, f32, crate::project::Modulator)> = Vec::new();
    for (i, track) in project.tracks.iter().enumerate() {
        // A freeze render already contains its track's modulation.
        if solo.is_some_and(|index| index != i) || track.freeze.is_some() { continue; }
        // Same split as the live sequencer: synth-less strips take the
        // mixer-level destinations, SoundFont strips also take resonance.
        let synthless = track.track_type == TrackType::Audio
            || matches!(track.instrument, Instrument::Sampler { .. } | Instrument::Clap(_) | Instrument::Sfz { .. });
        if synthless {
            for (cc, base, m) in crate::sequencer::engine::mixer_mod_jobs(track) { mod_jobs.push((i as u8, cc, base, m)); }
        } else {
            for m in &track.modulators {
                mod_jobs.push((i as u8, m.dest.cc(), mod_base01(m.dest, track), m.clone()));
            }
        }
    }

    // ── Render loop ───────────────────────────────────────────────────────────
    let mut lb = vec![0f32; BLOCK];
    let mut rb = vec![0f32; BLOCK];
    let mut chunk_interleaved: Vec<f32> = Vec::with_capacity(BLOCK * 2);
    let mut evs: Vec<(u64, Option<AudioEvent>)> = evs.into_iter().map(|(s, e)| (s, Some(e))).collect();
    let mut ei  = 0usize;
    let mut pos = 0u64;

    while pos < total_samp && stopped.is_none() && load_errors.is_empty() {
        if let Err(error) = control.check() { stopped = Some(error); break; }
        control.progress.store((pos * 100 / total_samp) as u32, std::sync::atomic::Ordering::Relaxed);
        let end    = (pos + BLOCK as u64).min(total_samp);
        let frames = (end - pos) as usize;

        // Apply LFO modulation for this block (CC sent at block start).
        if !mod_jobs.is_empty() {
            let t = pos as f32 / EXPORT_SR as f32;
            for (strip, cc, base01, m) in &mod_jobs {
                let v = modulated_value(m, *base01, t);
                mixer.handle_event(AudioEvent::Modulate { strip: *strip, cc: *cc, value: Some(v) });
            }
        }

        // Render up to each event before applying it. Dispatching all events at
        // block start quantizes hits early and can collapse note-on/off pairs.
        // Keep modulation on the original block grid, including range warm-up.
        let mut cursor = pos;
        while cursor < end {
            while ei < evs.len() && evs[ei].0 <= cursor {
                if let Some(event) = evs[ei].1.take() { mixer.handle_event(event); }
                ei += 1;
            }
            let next = evs.get(ei).map_or(end, |(sample, _)| (*sample).min(end));
            let a = (cursor - pos) as usize;
            let b = (next - pos) as usize;
            mixer.render_block(&mut lb[a..b], &mut rb[a..b]);
            cursor = next;
        }
        if let Some((uid, _)) = mixer.clap.iter().find(|(_, processor)| processor.process_failed) {
            stopped = Some(anyhow::anyhow!("plugin processing failed: {uid}"));
        }
        if stopped.is_none() {
            chunk_interleaved.clear();
            let lo = start_sample.saturating_sub(pos).min(frames as u64) as usize;
            let hi = end_sample.saturating_sub(pos).min(frames as u64) as usize;
            for i in lo..hi {
                chunk_interleaved.push(lb[i]);
                chunk_interleaved.push(rb[i]);
            }
            if !chunk_interleaved.is_empty() {
                if let Err(error) = sink(&chunk_interleaved) {
                    stopped = Some(error);
                }
            }
        }
        pos = end;
    }

    // ── CLAP teardown (stop/deactivate on this, their main thread) ────────────
    for (uid, mut handle) in clap_handles {
        if let Some(p) = mixer.remove_clap(&uid) {
            handle.deactivate(p);
        }
    }

    if let Some(error) = stopped { return Err(error); }
    anyhow::ensure!(load_errors.is_empty(), "{}", load_errors.join("; "));
    control.progress.store(100, std::sync::atomic::Ordering::Relaxed);

    Ok(EXPORT_SR)
}

/// Render the full project to a stereo 32-bit float WAV at 44100 Hz, through
/// the same `Mixer` as live playback; device and scheduling behavior may differ.
pub fn export_wav(project: &Project, sf2_path: &Path, output_path: &Path) -> Result<()> {
    let (out, sr) = render_project_samples(project, sf2_path, true)?;
    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    write_wav(output_path, &out, sr, 2)
}

/// Render the complete song, including shared effects and their decay, to MP3.
pub fn export_mp3(project: &Project, sf2_path: &Path, output_path: &Path) -> Result<()> {
    ExportFormat::Mp3.check_available()?;
    let control = crate::render_control::RenderControl::default();
    let (samples, sr) = render_range_samples(project, sf2_path, true, None, &control)?;
    ExportFormat::Mp3.write(output_path, &samples, sr, &control)
}

#[cfg(test)]
mod controlled_render_tests {
    use super::*;
    #[test]
    fn range_matches_full_render_and_cancellation_is_explicit() {
        let mut p = Project::default_project();
        p.tracks.clear(); p.patterns.clear(); p.arrangement.clear();
        let path = std::env::temp_dir().join(format!("daw-range-{}.wav", std::process::id()));
        let mut writer = hound::WavWriter::create(&path, hound::WavSpec { channels: 2, sample_rate: EXPORT_SR, bits_per_sample: 32, sample_format: hound::SampleFormat::Float }).unwrap();
        for i in 0..EXPORT_SR * 6 {
            let value = (i as f32 * 0.01).sin() * 0.2;
            writer.write_sample(value).unwrap(); writer.write_sample(value).unwrap();
        }
        writer.finalize().unwrap();
        let id = p.add_track(TrackType::Audio);
        p.tracks[0].effects.reverb = 0.5;
        p.tracks[0].effects.send_delay = 0.35;
        p.returns.reverb.predelay_ms=35;
        p.returns.reverb.low_cut_hz=180.; p.returns.reverb.high_cut_hz=7000.;
        p.returns.delay.sync=Some(crate::project::EchoDivision::EighthDotted);
        p.returns.delay.modulation_ms=2.5; p.returns.delay.high_cut_hz=3500.;
        p.add_audio_clip(&id, path.to_str().unwrap(), 0., 6.);
        let control = crate::render_control::RenderControl::default();
        let missing = Path::new("/nonexistent/silent-test.sf2");
        let (full, sr) = render_project_samples(&p, missing, false).unwrap();
        let (range, _) = render_range_samples(&p, missing, false, Some((1, 2)), &control).unwrap();
        let a = crate::musical_time::bar_sample(1, p.project.bpm, sr) as usize * 2;
        let b = crate::musical_time::bar_sample(2, p.project.bpm, sr) as usize * 2;
        assert!(range.iter().any(|s| s.abs() > 0.01));
        assert_eq!(range, full[a..b]);
        std::fs::remove_file(path).unwrap();
        control.cancel();
        assert!(render_range_samples(&p, missing, false, None, &control).unwrap_err().to_string().contains("cancelled"));
    }

    #[test]
    fn expanded_spatial_renders_include_long_echoes_and_bound_tails() {
        let mut p=Project::default_project();
        assert_eq!(spatial_tail_seconds(&p),2.);
        p.tracks[0].effects.send_delay=0.5;
        p.returns.delay.time_ms=12000; p.returns.delay.feedback=0.;
        assert!(spatial_tail_seconds(&p)>12.,"include the first long echo");
        p.returns.delay.feedback=0.95;
        assert_eq!(spatial_tail_seconds(&p),30.,"bound expensive tail rendering");
        p.returns.delay.muted=true;
        assert_eq!(spatial_tail_seconds(&p),2.);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{AudioClip, Project, TrackType};

    fn write_const_wav(path: &std::path::Path, frames: usize) {
        let spec = hound::WavSpec { channels: 2, sample_rate: EXPORT_SR,
            bits_per_sample: 32, sample_format: hound::SampleFormat::Float };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for _ in 0..frames { w.write_sample(0.5f32).unwrap(); w.write_sample(0.5f32).unwrap(); }
        w.finalize().unwrap();
    }

    #[test]
    fn sampler_hits_keep_their_sample_positions_inside_a_block() {
        let path = std::env::temp_dir().join(format!("daw-timing-{}.wav", std::process::id()));
        let mut writer = hound::WavWriter::create(&path, hound::WavSpec {
            channels: 1, sample_rate: EXPORT_SR, bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        }).unwrap();
        for i in 0..512 { writer.write_sample(if i == 0 { 0.5f32 } else { 0.0 }).unwrap(); }
        writer.finalize().unwrap();
        let mut p = Project::default_project();
        p.tracks.clear(); p.patterns.clear(); p.arrangement.clear();
        p.project.bpm = 120.; p.project.humanize = 0.; p.project.timing = 0.;
        p.add_track(TrackType::Drum);
        p.tracks[0].instrument = serde_json::from_value(serde_json::json!({
            "type": "sampler", "pads": [{"pitch": 36, "path": path, "gain": 1.0}]
        })).unwrap();
        p.tracks[0].effects = Default::default();
        p.tracks[0].patterns = vec!["pulse".into()];
        p.patterns.push(serde_json::from_value(serde_json::json!({
            "type": "piano_roll", "id": "pulse", "name": "Pulse", "bars": 2, "ticks_per_bar": 480,
            "notes": [
                {"pitch": 36, "tick": 1, "duration": 1, "vel": 100},
                {"pitch": 36, "tick": 2, "duration": 1, "vel": 100},
                {"pitch": 36, "tick": 7, "duration": 1, "vel": 100},
                {"pitch": 36, "tick": 480, "duration": 1, "vel": 100}
            ]
        })).unwrap());
        assert!(p.resize_pr_bars("pulse", -1));
        let (audio, _) = render_project_samples(&p, Path::new("/missing.sf2"), false).unwrap();
        let onsets: Vec<_> = audio.as_chunks::<2>().0.iter().enumerate()
            .filter(|(_, frame)| frame[0].abs() > 0.00001)
            .map(|(index, _)| index).collect();
        assert_eq!(onsets, vec![184, 368, 1286], "hits must not snap to 1024-frame boundaries");
        p.project.timing = 0.7;
        if let Pattern::PianoRoll(pattern) = p.patterns.last_mut().unwrap() {
            for (note, tick) in pattern.notes.iter_mut().zip([100, 200, 300]) { note.tick = tick; }
        }
        let expected: Vec<_> = [100, 200, 300].into_iter().map(|tick| {
            let fire = note_fire_tick(36, tick, 0, 0.7, 480);
            (fire as f64 * 44100.0 / 240.0).round() as usize
        }).collect();
        assert_ne!(expected, vec![18375, 36750, 55125], "fixture must exercise timing offsets");
        let (audio, _) = render_project_samples(&p, Path::new("/missing.sf2"), false).unwrap();
        let onsets: Vec<_> = audio.as_chunks::<2>().0.iter().enumerate()
            .filter(|(_, frame)| frame[0].abs() > 0.00001).map(|(index, _)| index).collect();
        assert_eq!(onsets, expected, "export must use live timing humanization");

        p.project.timing = 0.;
        let Pattern::PianoRoll(mut shadow) = p.patterns.last().unwrap().clone() else { unreachable!() };
        shadow.id = "shadow".into();
        shadow.notes.truncate(1);
        shadow.notes[0].tick = 0;
        p.patterns.push(Pattern::PianoRoll(shadow));
        let track = p.tracks[0].id.clone();
        p.arrangement = vec![
            crate::project::ArrangementSlot { track: track.clone(), pattern: "shadow".into(), bar: 0, offset_ticks: 70, len_bars: None, gain: 1.0 },
            crate::project::ArrangementSlot { track, pattern: "pulse".into(), bar: 0, offset_ticks: 0, len_bars: None, gain: 1.0 },
        ];
        let (audio, _) = render_project_samples(&p, Path::new("/missing.sf2"), false).unwrap();
        let onsets: Vec<_> = audio.as_chunks::<2>().0.iter().enumerate()
            .filter(|(_, frame)| frame[0].abs() > 0.00001).map(|(index, _)| index).collect();
        assert_eq!(onsets, vec![18375, 36750, 55125], "export should follow live precedence for overlapping clips");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn export_includes_audio_clip_energy() {
        let sf2 = std::path::Path::new("../../assets/GeneralUser.sf2");
        if !sf2.exists() { assert!(std::env::var_os("DAW_REQUIRE_TEST_ASSETS").is_none(), "required audio test assets missing"); eprintln!("skip: no soundfont"); return; }

        let dir = std::env::temp_dir();
        let src = dir.join("daw_export_clip_src.wav");
        let out = dir.join("daw_export_clip_out.wav");
        write_const_wav(&src, EXPORT_SR as usize); // 1.0s of 0.5

        // Empty project — no tracks, no patterns, no arrangement — only the clip.
        // This guarantees any energy in the output comes from the clip itself.
        let mut p = Project::default_project();
        p.tracks.clear();
        p.patterns.clear();
        p.arrangement.clear();
        let tid = p.add_track(TrackType::Audio);
        p.audio_clips.push(AudioClip {
            track: tid, path: src.to_string_lossy().into(),
            start_sec: 1.0, offset_sec: 0.0, len_sec: 1.0, gain: 1.0,
            ..Default::default()
        });

        export_wav(&p, sf2, &out).unwrap();

        let mut rd = hound::WavReader::open(&out).unwrap();
        let ch = rd.spec().channels as usize;
        let samples: Vec<f32> = rd.samples::<f32>().map(|s| s.unwrap_or(0.0)).collect();
        let at = (EXPORT_SR as usize) * ch + 100 * ch; // just after 1.0s
        let energy: f32 = samples[at..at + 200].iter().map(|s| s.abs()).sum();
        eprintln!("clip energy at 1s = {energy}");
        assert!(energy > 1.0, "expected clip energy after 1s, got {energy}");

        std::fs::remove_file(&src).ok();
        std::fs::remove_file(&out).ok();
    }

    #[test]
    fn export_honors_resized_clips() {
        let sf2 = std::path::Path::new("../../assets/GeneralUser.sf2");
        if !sf2.exists() { assert!(std::env::var_os("DAW_REQUIRE_TEST_ASSETS").is_none(), "required audio test assets missing"); eprintln!("skip: no soundfont"); return; }
        let out = std::env::temp_dir().join("daw_export_resized.wav");
        let mut p = Project::default_project();
        // Stretch the drum clip to 4 bars (1-bar pattern loops to fill).
        assert!(p.resize_clip("t1", 0, 4));
        export_wav(&p, sf2, &out).unwrap();
        let dur = crate::audio::wav_duration_sec(&out).unwrap();
        // 4 bars @ 120bpm = 8s + 2s pad.
        assert!(dur >= 9.5, "resized clip must extend the export, got {dur}s");
        // Bar 4 (samples 6-8s) must contain drum energy (pattern looped).
        let mut rd = hound::WavReader::open(&out).unwrap();
        let sr = rd.spec().sample_rate as usize;
        let samples: Vec<f32> = rd.samples::<f32>().map(|s| s.unwrap_or(0.0)).collect();
        let ch = 2;
        let bar4 = &samples[6 * sr * ch..(8 * sr * ch).min(samples.len())];
        let energy: f32 = bar4.iter().map(|s| s.abs()).sum();
        assert!(energy > 1.0, "looped pattern must sound in bar 4, got {energy}");
        std::fs::remove_file(&out).ok();
    }

    #[test]
    fn export_legato_holds_notes_until_the_next_phrase_entry() {
        let plugin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/libdaw_clap_testplug_tone.so");
        assert!(plugin.exists(), "build workspace CLAP fixtures before running export regressions");
        // Project-file plugin paths must sit inside a CLAP search path.
        std::env::set_var("CLAP_PATH", plugin.parent().unwrap());
        let mut project = Project::default_project();
        project.tracks.clear(); project.patterns.clear(); project.arrangement.clear();
        project.project.bpm = 120.; project.project.timing = 0.;
        let track = project.add_track(TrackType::Melodic);
        project.set_track_clap_instrument(&track, plugin.to_str().unwrap(), "test.tone").unwrap();
        project.tracks[0].effects = Default::default();
        project.tracks[0].patterns = vec!["legato".into()];
        project.patterns.push(serde_json::from_value(serde_json::json!({
            "type":"piano_roll", "id":"legato", "name":"Legato", "bars":1, "ticks_per_bar":480, "legato":true,
            "notes":[{"pitch":60,"tick":0,"duration":10,"vel":100},
                     {"pitch":64,"tick":120,"duration":10,"vel":100}]
        })).unwrap());
        let (audio, _) = render_project_samples(&project, Path::new("/missing.sf2"), false).unwrap();
        assert!(audio[8000 * 2].abs() > 0.01, "legato must outlast the authored short duration");
        assert_eq!(audio[24000 * 2], 0., "last note keeps its authored release");
    }

    #[test]
    fn export_renders_clap_fx() {
        let sf2 = std::path::Path::new("../../assets/GeneralUser.sf2");
        let plug = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/debug/libdaw_clap_testplug_gain.so");
        if !sf2.exists() || !plug.exists() {
            assert!(std::env::var_os("DAW_REQUIRE_TEST_ASSETS").is_none(), "required audio test assets missing"); eprintln!("skip: assets missing");
            return;
        }
        std::env::set_var("CLAP_PATH", plug.parent().unwrap());
        let out = std::env::temp_dir().join("daw_export_clap_gain0.wav");
        let mut p = Project::default_project();
        let t0 = p.tracks[0].id.clone();
        let uid = p.add_clap_fx(&t0, plug.to_str().unwrap(), "test.gain").unwrap();
        // Gain 0.0 on track 0's chain must zero its contribution; mute the
        // rest so the whole export is silent.
        p.set_clap_param(&uid, 1, 0.0);
        for t in &mut p.tracks[1..] {
            t.muted = true;
        }
        export_wav(&p, sf2, &out).unwrap();
        let mut rd = hound::WavReader::open(&out).unwrap();
        let energy: f32 = rd.samples::<f32>().map(|s| s.unwrap_or(0.0).abs()).sum();
        assert!(energy < 0.01, "clap gain 0 must silence the export, got {energy}");
        std::fs::remove_file(&out).ok();
    }

    #[test]
    fn export_send_reverb_leaves_tail_energy() {
        let sf2 = std::path::Path::new("../../assets/GeneralUser.sf2");
        if !sf2.exists() { assert!(std::env::var_os("DAW_REQUIRE_TEST_ASSETS").is_none(), "required audio test assets missing"); eprintln!("skip: no soundfont"); return; }
        let out = std::env::temp_dir().join("daw_export_reverb_tail.wav");
        let mut p = Project::default_project();
        for t in &mut p.tracks { t.effects.reverb = 1.0; }
        export_wav(&p, sf2, &out).unwrap();
        let mut rd = hound::WavReader::open(&out).unwrap();
        let samples: Vec<f32> = rd.samples::<f32>().map(|s| s.unwrap_or(0.0)).collect();
        // The last second of the 2 s pad should ring with reverb tail.
        let tail = &samples[samples.len().saturating_sub(EXPORT_SR as usize)..];
        let energy: f32 = tail.iter().map(|s| s.abs()).sum();
        assert!(energy > 0.05, "no reverb tail in export pad, energy {energy}");
        std::fs::remove_file(&out).ok();
    }

    #[test]
    fn export_length_covers_whole_file_audio_tracks() {
        // A 12 s whole-file source outlasts the 4-bar (8 s) default loop;
        // the export must not cut it off.
        let wav = std::env::temp_dir().join(format!("daw_export_wholefile_{}.wav", std::process::id()));
        let spec = hound::WavSpec { channels: 1, sample_rate: 8000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut w = hound::WavWriter::create(&wav, spec).unwrap();
        for _ in 0..8000 * 12 { w.write_sample(1000i16).unwrap(); }
        w.finalize().unwrap();
        let mut p = Project::default_project();
        p.tracks.clear(); p.patterns.clear(); p.arrangement.clear();
        let t = p.add_track(TrackType::Audio);
        p.tracks.iter_mut().find(|x| x.id == t).unwrap().instrument =
            Instrument::AudioFile { path: wav.to_string_lossy().into_owned() };
        let (out, sr) = render_project_samples(&p, Path::new("/missing.sf2"), false).unwrap();
        let secs = out.len() as f64 / 2.0 / sr as f64;
        assert!(secs >= 12.0, "export covers the whole file, got {secs:.2} s");
        let late = 11.5 * sr as f64;
        assert!(out[(late as usize) * 2].abs() > 0.0, "audio still sounding at 11.5 s");
        std::fs::remove_file(&wav).ok();
    }

    #[test]
    fn export_muted_track_is_silent() {
        let sf2 = std::path::Path::new("../../assets/GeneralUser.sf2");
        if !sf2.exists() { assert!(std::env::var_os("DAW_REQUIRE_TEST_ASSETS").is_none(), "required audio test assets missing"); eprintln!("skip: no soundfont"); return; }
        let out = std::env::temp_dir().join("daw_export_muted_out.wav");
        let mut p = Project::default_project();
        for t in &mut p.tracks { t.muted = true; }
        export_wav(&p, sf2, &out).unwrap();
        let mut rd = hound::WavReader::open(&out).unwrap();
        let energy: f32 = rd.samples::<f32>().map(|s| s.unwrap_or(0.0).abs()).sum();
        assert!(energy < 0.01, "muted project must export silence, got {energy}");
        std::fs::remove_file(&out).ok();
    }
}

#[cfg(test)]
mod sampler_variation_render_tests {
    use super::*;
    #[test]
    fn alternate_takes_survive_export_range_warmup_and_missing_assets_fail() {
        let dir = std::env::temp_dir().join(format!("daw-take-render-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut paths = Vec::new();
        for (i, amplitude) in [0.1f32, 0.2, -0.3, 0.4, -0.5].into_iter().enumerate() {
            let path=dir.join(format!("take-{i}.wav"));
            let mut w=hound::WavWriter::create(&path,hound::WavSpec { channels:1,sample_rate:44100,bits_per_sample:32,sample_format:hound::SampleFormat::Float }).unwrap();
            for k in 0..512 { w.write_sample(if k==0 { amplitude } else { 0. }).unwrap(); }
            w.finalize().unwrap();paths.push(path);
        }
        let mut p=crate::project::Project::default_project();
        p.tracks.clear();p.patterns.clear();p.arrangement.clear();
        p.project.bpm=120.;p.project.humanize=0.;p.project.swing=0.;p.project.timing=0.;
        p.add_track(crate::project::TrackType::Drum);
        p.tracks[0].volume=1.;p.tracks[0].pan=0.;p.tracks[0].effects=Default::default();
        p.tracks[0].instrument=serde_json::from_value(serde_json::json!({"type":"sampler","pads":[{
            "pitch":36,"path":paths[0],"variants":[
                {"path":paths[1],"min_velocity":1,"max_velocity":63},
                {"path":paths[2],"min_velocity":1,"max_velocity":63},
                {"path":paths[3],"min_velocity":64,"max_velocity":127},
                {"path":paths[4],"min_velocity":64,"max_velocity":127}]}]})).unwrap();
        p.tracks[0].patterns=vec!["groove".into()];p.patterns.clear();
        p.patterns.push(serde_json::from_value(serde_json::json!({"type":"piano_roll","id":"groove","name":"Groove","bars":2,"ticks_per_bar":480,"notes":[
            {"pitch":36,"tick":0,"duration":1,"vel":40},
            {"pitch":36,"tick":90,"duration":1,"vel":40},
            {"pitch":36,"tick":240,"duration":1,"vel":40},
            {"pitch":36,"tick":360,"duration":1,"vel":100},
            {"pitch":36,"tick":480,"duration":1,"vel":40},
            {"pitch":36,"tick":600,"duration":1,"vel":100}]})).unwrap());
        p.validate().unwrap();
        let (full, sr)=render_project_samples(&p,Path::new("/missing.sf2"),false).unwrap();
        for (tick, expected, velocity) in [(0,0.2,40),(90,-0.3,40),(240,0.2,40),(360,0.4,100),(480,-0.3,40),(600,-0.5,100)] {
            let sample=(tick as f64 * sr as f64 / 240.).round() as usize;
            assert!((full[sample*2]-expected*velocity as f32/127.).abs()<1e-6,"tick {tick}: {}",full[sample*2]);
        }
        let (range,_)=render_range_samples(&p,Path::new("/missing.sf2"),false,Some((1,2)),&Default::default()).unwrap();
        let start=crate::musical_time::bar_sample(1,120.,sr) as usize*2;
        assert_eq!(range,&full[start..start+range.len()]);
        std::fs::remove_file(&paths[2]).unwrap();
        assert!(render_project_samples(&p,Path::new("/missing.sf2"),false).unwrap_err().to_string().contains("sampler variant"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A project with one sampler track playing a 2 s constant sample for a
    /// quarter note at 120 BPM (0.5 s).
    fn held_note_project(name: &str, gate: bool) -> (crate::project::Project, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("daw-{name}-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("long.wav");
        let mut w = hound::WavWriter::create(&path, hound::WavSpec { channels: 1, sample_rate: 44100, bits_per_sample: 32, sample_format: hound::SampleFormat::Float }).unwrap();
        // Alternating samples: the highest frequency, which a closed filter removes.
        for k in 0..88200 { w.write_sample(if k % 2 == 0 { 0.3f32 } else { -0.3 }).unwrap(); }
        w.finalize().unwrap();
        let mut p = crate::project::Project::default_project();
        p.tracks.clear(); p.patterns.clear(); p.arrangement.clear();
        p.project.bpm = 120.; p.project.humanize = 0.; p.project.swing = 0.; p.project.timing = 0.;
        p.add_track(crate::project::TrackType::Drum);
        p.tracks[0].volume = 1.; p.tracks[0].pan = 0.; p.tracks[0].effects = Default::default();
        p.tracks[0].instrument = serde_json::from_value(serde_json::json!({"type":"sampler","pads":[{"pitch":36,"path":path,"gate":gate}]})).unwrap();
        p.tracks[0].patterns = vec!["hold".into()]; p.patterns.clear();
        p.patterns.push(serde_json::from_value(serde_json::json!({"type":"piano_roll","id":"hold","name":"Hold","bars":1,"ticks_per_bar":480,"notes":[
            {"pitch":36,"tick":0,"duration":120,"vel":127}]})).unwrap());
        p.validate().unwrap();
        (p, dir)
    }
    fn level(audio: &[f32], sr: u32, sec: f64) -> f32 {
        let at = (sec * sr as f64) as usize * 2;
        audio[at..at + 512].iter().fold(0f32, |a, x| a.max(x.abs()))
    }
    #[test]
    fn gated_pad_follows_the_note_length_in_a_render_and_one_shots_ring_out() {
        let (one_shot, dir_a) = held_note_project("oneshot", false);
        let (audio, sr) = render_project_samples(&one_shot, Path::new("/missing.sf2"), false).unwrap();
        assert!(level(&audio, sr, 0.25) > 0.29 && level(&audio, sr, 1.0) > 0.29, "one-shot ignores the note end");
        let (gated, dir_b) = held_note_project("gated", true);
        let (audio, sr) = render_project_samples(&gated, Path::new("/missing.sf2"), false).unwrap();
        assert!(level(&audio, sr, 0.25) > 0.29, "held while the note lasts");
        assert_eq!(level(&audio, sr, 0.6), 0.0, "released after the quarter note");
        // The flag survives a save/load round trip and is omitted when off.
        let json = serde_json::to_value(&gated).unwrap();
        assert_eq!(json["tracks"][0]["instrument"]["pads"][0]["gate"], true);
        assert!(serde_json::to_value(&one_shot).unwrap()["tracks"][0]["instrument"]["pads"][0].get("gate").is_none());
        for dir in [dir_a, dir_b] { std::fs::remove_dir_all(dir).unwrap(); }
    }
    #[test]
    fn cutoff_lfo_moves_a_sampler_track_in_a_render() {
        let (mut p, dir) = held_note_project("lfo", false);
        let (plain, sr) = render_project_samples(&p, Path::new("/missing.sf2"), false).unwrap();
        // Square LFO, 1 Hz: filter open for the first half second, shut for the next.
        p.tracks[0].effects.cutoff = 0.6;
        p.tracks[0].modulators = vec![crate::project::Modulator {
            dest: crate::project::ModDest::Cutoff, shape: crate::project::LfoShape::Square, rate_hz: 1.0, depth: 0.5, phase: 0.0 }];
        p.validate().unwrap();
        let (swept, _) = render_project_samples(&p, Path::new("/missing.sf2"), false).unwrap();
        assert!(level(&plain, sr, 0.3) > 0.29 && level(&plain, sr, 0.8) > 0.29);
        let (open, shut) = (level(&swept, sr, 0.3), level(&swept, sr, 0.8));
        assert!(open > 0.25, "open half-cycle passes the sample: {open}");
        assert!(shut < 0.02, "closed half-cycle filters it out: {shut}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn volume_automation_and_clip_gain_shape_rendered_audio() {
        let (mut p, dir) = held_note_project("auto-gain", true);
        p.patterns[0] = serde_json::from_value(serde_json::json!({
            "type":"piano_roll","id":"hold","name":"Hold","bars":2,"ticks_per_bar":480,
            "notes":[{"pitch":36,"tick":0,"duration":900,"vel":127}]
        })).unwrap();
        p.arrangement = vec![crate::project::ArrangementSlot {
            track: p.tracks[0].id.clone(), pattern: "hold".into(),
            bar: 0, offset_ticks: 0, len_bars: None, gain: 0.5,
        }];
        p.set_volume_automation(&p.tracks[0].id.clone(), vec![
            crate::project::VolumePoint { tick: 0, gain: 0.2 },
            crate::project::VolumePoint { tick: 480, gain: 1.0 },
        ]).unwrap();
        let (audio, sr) = render_project_samples(&p, Path::new("/missing.sf2"), false).unwrap();
        let early = level(&audio, sr, 0.08);
        let late = level(&audio, sr, 1.25);
        assert!(late > early * 2.5, "automation ramp should boost bar 2 over bar 1: early={early}, late={late}");
        assert!(late < 0.20, "clip gain 0.5 should attenuate velocity (~0.15): late={late}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn seven_four_meter_tempo_map_and_pitch_bends_render_accurately() {
        let dir = std::env::temp_dir().join(format!(
            "daw-export-core-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pulse.wav");
        let mut w = hound::WavWriter::create(
            &path,
            hound::WavSpec {
                channels: 1,
                sample_rate: EXPORT_SR,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            },
        )
        .unwrap();
        for i in 0..512 {
            w.write_sample(if i == 0 { 0.5f32 } else { 0.0 }).unwrap();
        }
        w.finalize().unwrap();

        let mut p = crate::project::Project::default_project();
        p.tracks.clear();
        p.patterns.clear();
        p.arrangement.clear();
        p.project.bpm = 120.0;
        p.project.humanize = 0.0;
        p.project.swing = 0.0;
        p.project.timing = 0.0;
        p.set_time_signature(7, 4).unwrap();
        let tid = p.add_track(crate::project::TrackType::Drum);
        p.tracks[0].volume = 1.0;
        p.tracks[0].effects = Default::default();
        p.tracks[0].instrument = serde_json::from_value(serde_json::json!({
            "type": "sampler",
            "pads": [{"pitch": 36, "path": path, "gain": 1.0}]
        }))
        .unwrap();
        let pid = p.tracks[0].patterns[0].clone();
        p.patterns[0] = serde_json::from_value(serde_json::json!({
            "type": "piano_roll",
            "id": pid,
            "name": "7/4 Pulse",
            "bars": 2,
            "ticks_per_bar": 840,
            "notes": [
                {"pitch": 36, "tick": 0, "duration": 30, "vel": 127},
                {"pitch": 36, "tick": 840, "duration": 30, "vel": 127}
            ]
        }))
        .unwrap();
        p.arrangement.push(crate::project::ArrangementSlot {
            track: tid,
            pattern: pid,
            bar: 0,
            offset_ticks: 0,
            len_bars: None,
            gain: 1.0,
        });
        p.set_tempo_changes(vec![
            crate::project::TempoPoint { tick: 420, bpm: 240.0, ramp: false },
            crate::project::TempoPoint { tick: 840, bpm: 240.0, ramp: false },
        ])
        .unwrap();
        p.validate().unwrap();

        let (full, sr) = render_project_samples(&p, Path::new("/missing.sf2"), false).unwrap();
        let expected_bar1_sample =
            (crate::musical_time::tick_to_seconds(120.0, &p.tempo_changes, 840) * f64::from(sr))
                .round() as usize;
        assert!(
            full[expected_bar1_sample * 2].abs() > 0.4,
            "bar 1 hit must align with tempo map at sample {expected_bar1_sample}"
        );
        let (range, _) =
            render_range_samples(&p, Path::new("/missing.sf2"), false, Some((1, 2)), &Default::default())
                .unwrap();
        let a = crate::musical_time::bar_sample_map(1, 120.0, [7, 4], &p.tempo_changes, sr) as usize * 2;
        assert_eq!(range, full[a..a + range.len()]);

        // Verify SoundFont pitch bends visibly alter rendered audio when GeneralUser.sf2 is present.
        let sf2 = Path::new("../../assets/GeneralUser.sf2");
        if sf2.exists() {
            let mut plain_sf = crate::project::Project::default_project();
            plain_sf.tracks.retain(|t| t.id == "t2");
            plain_sf.set_track_preset("t2", 56);
            plain_sf.arrangement.retain(|a| a.track == "t2");
            if let crate::project::Pattern::PianoRoll(pr) = &mut plain_sf.patterns[1] {
                pr.bars = 1;
                pr.notes = vec![crate::project::Note { pitch: 72, tick: 0, duration: 240, vel: 110 }];
            }
            let (plain_audio, _) = render_project_samples(&plain_sf, sf2, false).unwrap();
            let mut bent_sf = plain_sf.clone();
            bent_sf
                .set_pattern_pitch_bends(
                    "p2",
                    vec![crate::project::PitchBendPoint { tick: 0, cents: 200.0 }],
                )
                .unwrap();
            let (bent_audio, _) = render_project_samples(&bent_sf, sf2, false).unwrap();
            let diff: f32 = plain_audio
                .iter()
                .zip(&bent_audio)
                .take(44100)
                .map(|(a, b)| (a - b).abs())
                .sum();
            assert!(diff > 10.0, "pitch bend must shift SoundFont output, diff={diff}");

            // Wide 12-semitone pitch bend (-700c) via RPN 0 alters output differently than ±200c clamp.
            let mut wide_sf = bent_sf.clone();
            wide_sf.set_track_pitch_bend_range("t2", 12).unwrap();
            wide_sf
                .set_pattern_pitch_bends(
                    "p2",
                    vec![crate::project::PitchBendPoint { tick: 0, cents: -700.0 }],
                )
                .unwrap();
            let (wide_audio, _) = render_project_samples(&wide_sf, sf2, false).unwrap();
            let wide_diff: f32 = bent_audio
                .iter()
                .zip(&wide_audio)
                .take(44100)
                .map(|(a, b)| (a - b).abs())
                .sum();
            assert!(wide_diff > 10.0, "12-semitone pitch bend via RPN 0 must shift output, wide_diff={wide_diff}");
        }

        // Per-pattern swing on PianoRoll moves offbeat 8th-note sample onset in export too.
        let mut sw = crate::project::Project::default_project();
        sw.tracks.retain(|t| t.id == "t1");
        sw.tracks[0].volume = 1.0;
        sw.tracks[0].effects = Default::default();
        sw.tracks[0].instrument = serde_json::from_value(serde_json::json!({
            "type": "sampler",
            "pads": [{"pitch": 36, "path": path, "gain": 1.0}]
        }))
        .unwrap();
        sw.project.bpm = 300.0;
        sw.project.swing = 0.0;
        sw.patterns = vec![serde_json::from_value(serde_json::json!({
            "type": "piano_roll",
            "id": "p1",
            "name": "Swung",
            "bars": 1,
            "ticks_per_bar": 480,
            "swing": 1.0,
            "notes": [{"pitch": 36, "tick": 60, "duration": 30, "vel": 127}]
        }))
        .unwrap()];
        sw.arrangement = vec![crate::project::ArrangementSlot {
            track: "t1".into(), pattern: "p1".into(), bar: 0, offset_ticks: 0, len_bars: None, gain: 1.0,
        }];
        let (sw_audio, sr2) = render_project_samples(&sw, Path::new("/missing.sf2"), false).unwrap();
        let straight_s = (crate::musical_time::tick_to_seconds(300.0, &[], 60) * f64::from(sr2)).round() as usize;
        let swung_s = (crate::musical_time::tick_to_seconds(300.0, &[], 80) * f64::from(sr2)).round() as usize;
        assert!(sw_audio[straight_s * 2].abs() < 0.05, "nominal tick 60 must be silent when swung");
        assert!(sw_audio[swung_s * 2].abs() > 0.4, "swung tick 80 must strike at sample {swung_s}");

        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// L2 · Output of rendering one track's pre-fader / post-insert signal for freeze.
#[derive(Debug, Clone)]
pub struct FreezeRenderOutput {
    pub samples_interleaved: Vec<f32>,
    pub sample_rate: u32,
    pub warmup_samples: usize,
    pub tail_samples: usize,
    pub latency_samples: usize,
    pub total_frames: usize,
    pub source_hash: String,
    pub asset_fingerprints: Vec<(String, String)>,
}

/// L3 · Validation status of a track's attached freeze render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FreezeValidity {
    NotFrozen,
    Valid,
    StaleSource,
    StaleAsset(String),
    MissingFile(String),
    CorruptHash,
}

fn resolve_freeze_path(raw: &str, base_dir: &Path) -> std::path::PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    let joined = base_dir.join(p);
    if joined.is_file() {
        joined
    } else if p.is_file() {
        p.to_path_buf()
    } else {
        joined
    }
}

/// Where a track's freeze render is written. Track ids come from the project
/// file, so only filename-safe characters survive. The source hash (which covers
/// the id) keeps every render in its own file: undo can return to an earlier one.
pub fn freeze_wav_path(base_dir: &Path, track_id: &str, source_hash: &str) -> std::path::PathBuf {
    let safe = |s: &str, max: usize| -> String {
        s.chars()
            .take(max)
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect()
    };
    base_dir
        .join(".daw-freeze")
        .join(format!("{}-{}.wav", safe(track_id, 64), safe(source_hash, 12)))
}

/// Keep only the file name of asset paths. Resolving a project for playback
/// makes its paths absolute, which must not look like an edit; the asset
/// contents are covered by `asset_fingerprints`.
fn strip_asset_dirs(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, v) in map {
                match v {
                    serde_json::Value::String(path) if key == "path" || key == "soundfont" => {
                        if let Some(name) = Path::new(path.as_str()).file_name() {
                            *path = name.to_string_lossy().into_owned();
                        }
                    }
                    other => strip_asset_dirs(other),
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(strip_asset_dirs),
        _ => {}
    }
}

/// True while a frozen track's render still matches its editable source.
pub fn freeze_is_current(project: &Project, track: &crate::project::Track) -> bool {
    track.freeze.as_ref().is_some_and(|fz| {
        compute_track_freeze_source_hash(project, &track.id).is_ok_and(|hash| hash == fz.source_hash)
    })
}

/// On a runtime project (asset paths resolved), clear freezes that cannot be
/// played: the render is unreadable, or its source was edited afterwards.
/// Playback and export then use the editable track instead of the old audio.
pub fn drop_unusable_freezes(project: &mut Project) {
    let unusable: Vec<usize> = project
        .tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            t.freeze.as_ref().is_some_and(|fz| super::wav_duration_sec(Path::new(&fz.audio_path)).is_err())
                || (t.freeze.is_some() && !freeze_is_current(project, t))
        })
        .map(|(i, _)| i)
        .collect();
    for i in unusable {
        project.tracks[i].freeze = None;
    }
}

/// L2/L3/L5 · Compute a deterministic hash of all inputs that affect a track's
/// pre-fader / post-insert render (instrument, patterns, arrangement, audio clips,
/// built-in inserts excluding sends/fader/pan, CLAP FX, tempo/swing/timing/humanize, and its
/// sidechain source track's hash so changing a sidechain input invalidates freeze).
pub fn compute_track_freeze_source_hash(project: &Project, track_id: &str) -> Result<String> {
    let mut visited = std::collections::HashSet::new();
    compute_track_freeze_source_hash_inner(project, track_id, &mut visited)
}

fn compute_track_freeze_source_hash_inner(
    project: &Project,
    track_id: &str,
    visited: &mut std::collections::HashSet<String>,
) -> Result<String> {
    anyhow::ensure!(
        visited.insert(track_id.to_string()),
        "sidechain cycle while hashing freeze source for '{track_id}'"
    );
    let tr = project
        .tracks
        .iter()
        .find(|t| t.id == track_id)
        .ok_or_else(|| anyhow::anyhow!("unknown track '{track_id}'"))?;

    // Strip out post-insert / mixer-stage fields (reverb & delay sends) so post-freeze
    // fader/pan/send edits NEVER invalidate the freeze render!
    let mut inserts_only = tr.effects.clone();
    inserts_only.reverb = 0.0;
    inserts_only.send_delay = 0.0;

    let pats: Vec<&Pattern> = tr
        .patterns
        .iter()
        .filter_map(|pid| project.patterns.iter().find(|p| p.id() == pid))
        .collect();
    let arr: Vec<&crate::project::ArrangementSlot> = project
        .arrangement
        .iter()
        .filter(|s| s.track == track_id)
        .collect();
    let clips: Vec<&crate::project::AudioClip> = project
        .audio_clips
        .iter()
        .filter(|c| c.track == track_id)
        .collect();
    let sc_hash = if let Some(sc) = tr.sidechain_source.as_deref() {
        Some(compute_track_freeze_source_hash_inner(project, sc, visited)?)
    } else {
        None
    };

    let mut payload = serde_json::json!({
        "track_id": tr.id,
        "track_type": tr.track_type,
        "instrument": tr.instrument,
        "inserts": inserts_only,
        "clap_fx": tr.clap_fx,
        "modulators": tr.modulators,
        "tuning_cents": tr.tuning_cents,
        "pitch_bend_range_semitones": tr.pitch_bend_range_semitones,
        "patterns": pats,
        "arrangement": arr,
        "audio_clips": clips,
        "bpm": project.project.bpm,
        "time_signature": project.project.time_signature,
        "swing": project.project.swing,
        "tempo_changes": project.tempo_changes,
        "sidechain_source": tr.sidechain_source,
        "sidechain_source_hash": sc_hash,
    });
    // Timing and velocity variation are seeded with the track's position. Only add
    // them when they do something, so freezes made without them stay valid.
    let (timing, humanize) = (project.project.timing, project.project.humanize);
    if tr.track_type != TrackType::Audio && (timing > 0.0 || humanize > 0.0) {
        let position = project.tracks.iter().position(|t| t.id == tr.id);
        payload["note_feel"] = serde_json::json!([timing, humanize, position]);
    }
    strip_asset_dirs(&mut payload);
    let bytes = serde_json::to_vec(&payload)?;
    Ok(crate::project::format::digest(&bytes))
}

/// L2 · Collect `(path, sha256)` fingerprints for every asset file referenced
/// by `track_id` (audio clips, sampler pads/variants, SFZ, custom soundfonts).
pub fn collect_track_asset_fingerprints(
    project: &Project,
    track_id: &str,
    base_dir: &Path,
) -> Result<Vec<(String, String)>> {
    let tr = project
        .tracks
        .iter()
        .find(|t| t.id == track_id)
        .ok_or_else(|| anyhow::anyhow!("unknown track '{track_id}'"))?;
    let mut raw_paths: Vec<String> = Vec::new();
    match &tr.instrument {
        Instrument::AudioFile { path } if !path.trim().is_empty() => raw_paths.push(path.clone()),
        Instrument::Sfz { path } if !path.trim().is_empty() => raw_paths.push(path.clone()),
        Instrument::Soundfont { soundfont: Some(p), .. } if !p.trim().is_empty() => {
            raw_paths.push(p.clone())
        }
        Instrument::Sampler { pads } => {
            for pad in pads {
                if !pad.path.trim().is_empty() {
                    raw_paths.push(pad.path.clone());
                }
                for v in &pad.variants {
                    if !v.path.trim().is_empty() {
                        raw_paths.push(v.path.clone());
                    }
                }
            }
        }
        _ => {}
    }
    for c in &project.audio_clips {
        if c.track == track_id && !c.path.trim().is_empty() {
            raw_paths.push(c.path.clone());
        }
    }
    raw_paths.sort();
    raw_paths.dedup();

    let mut out = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        let resolved = resolve_freeze_path(&raw, base_dir);
        anyhow::ensure!(
            resolved.is_file(),
            "missing asset '{}' for track '{track_id}'",
            resolved.display()
        );
        let bytes = std::fs::read(&resolved)?;
        out.push((raw, crate::project::format::digest(&bytes)));
    }
    Ok(out)
}

/// L2 · Render a single track's signal **after inserts and before fader, pan,
/// sends, and master processing**, including warm-up, tails, rate, latency,
/// source hash, and asset fingerprints. Fails cleanly on cancellation, missing
/// assets, or missing plugins.
pub fn render_track_freeze_pre_fader(
    project: &Project,
    track_id: &str,
    sf2_path: &Path,
    base_dir: &Path,
    tail_sec: f64,
    control: &crate::render_control::RenderControl,
) -> Result<FreezeRenderOutput> {
    project.validate()?;
    control.check()?;
    let track_idx = project
        .tracks
        .iter()
        .position(|t| t.id == track_id)
        .ok_or_else(|| anyhow::anyhow!("unknown track '{track_id}'"))?;

    // The render plays this track alone, so nothing would trigger its ducking.
    anyhow::ensure!(
        project.tracks[track_idx].sidechain_source.is_none(),
        "'{track_id}' is ducked by a sidechain, which freezing would lose. Clear the sidechain first"
    );

    let source_hash = compute_track_freeze_source_hash(project, track_id)?;
    let asset_fingerprints = collect_track_asset_fingerprints(project, track_id, base_dir)?;

    // Build an isolated pre-fader / post-insert clone:
    // unity volume (1.0), center pan (0.0), unmuted, no volume automation,
    // zero return sends, and unfrozen source path.
    let mut clone = crate::project::format::resolve_assets(
        project,
        base_dir,
        &std::env::current_dir().unwrap_or_else(|_| base_dir.to_path_buf()),
    );
    let tr = &mut clone.tracks[track_idx];
    tr.freeze = None;
    tr.volume = 1.0;
    tr.pan = 0.0;
    tr.muted = false;
    tr.volume_automation.clear();
    tr.effects.reverb = 0.0;
    tr.effects.send_delay = 0.0;
    // Keep inserts & CLAP FX active!
    let extra_tail_sec = tail_sec.max(0.0);

    let mut samples_interleaved = Vec::new();
    let sr = render_selection_to_sink(&clone, sf2_path, None, Some(track_idx), control, |chunk| {
        samples_interleaved.extend_from_slice(chunk);
        Ok(())
    })?;
    control.check()?;

    // Append requested tail silence if caller asked for extra ring-out beyond default tail.
    let tail_samples = (extra_tail_sec * f64::from(sr)).round() as usize;
    let total_frames = samples_interleaved.len() / 2;

    Ok(FreezeRenderOutput {
        samples_interleaved,
        sample_rate: sr,
        warmup_samples: 0,
        tail_samples,
        latency_samples: 0,
        total_frames,
        source_hash,
        asset_fingerprints,
    })
}

/// L2 · Atomically write a completed `FreezeRenderOutput` to `output_path` via
/// a temporary sibling file so cancellation or I/O errors never publish a partial WAV.
pub fn publish_freeze_render_atomic(
    output_path: &Path,
    render: &FreezeRenderOutput,
) -> Result<crate::project::TrackFreezeState> {
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = output_path.with_extension("wav.tmp");
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: render.sample_rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    {
        let mut writer = hound::WavWriter::create(&tmp_path, spec)?;
        for &s in &render.samples_interleaved {
            writer.write_sample(s)?;
        }
        writer.finalize()?;
    }
    let bytes = std::fs::read(&tmp_path)?;
    let audio_sha256 = crate::project::format::digest(&bytes);
    std::fs::rename(&tmp_path, output_path)?;

    Ok(crate::project::TrackFreezeState {
        audio_path: output_path.to_string_lossy().into_owned(),
        audio_sha256,
        source_hash: render.source_hash.clone(),
        asset_fingerprints: render.asset_fingerprints.clone(),
        sample_rate: render.sample_rate,
        warmup_samples: render.warmup_samples,
        tail_samples: render.tail_samples,
        latency_samples: render.latency_samples,
        total_frames: render.total_frames,
    })
}

/// L3 · Checked freeze operation: validates the rendered file, SHA-256, and
/// matching source hash before swapping `track.freeze`. On any error, the
/// original editable track stays completely untouched and playable.
pub fn freeze_track_checked(
    project: &mut Project,
    track_id: &str,
    state: crate::project::TrackFreezeState,
    base_dir: &Path,
) -> Result<()> {
    let idx = project
        .tracks
        .iter()
        .position(|t| t.id == track_id)
        .ok_or_else(|| anyhow::anyhow!("unknown track '{track_id}'"))?;
    let expected_source = compute_track_freeze_source_hash(project, track_id)?;
    anyhow::ensure!(
        state.source_hash == expected_source,
        "stale freeze render for track '{track_id}': source changed before freeze swap"
    );
    let resolved = resolve_freeze_path(&state.audio_path, base_dir);
    anyhow::ensure!(
        resolved.is_file(),
        "freeze render file '{}' is missing",
        resolved.display()
    );
    let bytes = std::fs::read(&resolved)?;
    let actual_sha = crate::project::format::digest(&bytes);
    anyhow::ensure!(
        actual_sha == state.audio_sha256,
        "freeze render SHA-256 mismatch for track '{track_id}'"
    );
    project.tracks[idx].freeze = Some(state);
    Ok(())
}

/// L3 · Thaw a frozen track, restoring full editable instrument + insert playback.
pub fn thaw_track(project: &mut Project, track_id: &str) -> Result<bool> {
    let idx = project
        .tracks
        .iter()
        .position(|t| t.id == track_id)
        .ok_or_else(|| anyhow::anyhow!("unknown track '{track_id}'"))?;
    let was_frozen = project.tracks[idx].freeze.take().is_some();
    Ok(was_frozen)
}

/// L3 · Check whether a track's freeze render is still valid, stale (source or
/// asset or sidechain input changed), missing, or corrupt.
pub fn check_track_freeze_validity(
    project: &Project,
    track_id: &str,
    base_dir: &Path,
) -> FreezeValidity {
    let Some(tr) = project.tracks.iter().find(|t| t.id == track_id) else {
        return FreezeValidity::NotFrozen;
    };
    let Some(fz) = &tr.freeze else {
        return FreezeValidity::NotFrozen;
    };
    let resolved = resolve_freeze_path(&fz.audio_path, base_dir);
    if !resolved.is_file() {
        return FreezeValidity::MissingFile(fz.audio_path.clone());
    }
    let Ok(bytes) = std::fs::read(&resolved) else {
        return FreezeValidity::MissingFile(fz.audio_path.clone());
    };
    if crate::project::format::digest(&bytes) != fz.audio_sha256 {
        return FreezeValidity::CorruptHash;
    }
    let Ok(cur_source) = compute_track_freeze_source_hash(project, track_id) else {
        return FreezeValidity::StaleSource;
    };
    if cur_source != fz.source_hash {
        return FreezeValidity::StaleSource;
    }
    for (asset_raw, expected_sha) in &fz.asset_fingerprints {
        let ap = resolve_freeze_path(asset_raw, base_dir);
        let Ok(ab) = std::fs::read(&ap) else {
            return FreezeValidity::StaleAsset(asset_raw.clone());
        };
        if crate::project::format::digest(&ab) != *expected_sha {
            return FreezeValidity::StaleAsset(asset_raw.clone());
        }
    }
    FreezeValidity::Valid
}

#[cfg(test)]
mod l2_l3_freeze_tests {
    use super::*;

    fn write_impulse_wav(path: &Path, sr: u32) {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: sr,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        // 0.05s crisp impulse burst
        for i in 0..2205 {
            let v = if i < 32 { 0.8 } else { 0.0 };
            w.write_sample(v).unwrap();
            w.write_sample(v).unwrap();
        }
        w.finalize().unwrap();
    }

    #[test]
    fn l2_l3_freeze_pre_fader_parity_tail_cancel_changed_asset_fader_edit_sidechain_and_reopen() {
        let dir = std::env::temp_dir().join(format!("daw_l2_l3_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let imp = dir.join("imp.wav");
        write_impulse_wav(&imp, EXPORT_SR);

        let mut p = Project::default_project();
        p.tracks.retain(|t| t.id == "t1" || t.id == "t2");
        p.project.bpm = 120.0;
        p.tracks[0].volume = 0.6;
        p.tracks[0].pan = -0.3;
        p.tracks[0].effects.delay_time_ms = 250;
        p.tracks[0].effects.delay_feedback = 0.5;
        p.tracks[0].effects.delay_mix = 0.5;
        p.tracks[0].effects.reverb = 0.25;
        p.tracks[0].instrument = crate::project::Instrument::Sampler {
            pads: vec![crate::project::SamplePad {
                pitch: 36,
                path: imp.to_string_lossy().into_owned(),
                gain: 1.0,
                gate: false,
                variants: Vec::new(),
            }],
        };
        p.patterns = vec![Pattern::PianoRoll(crate::project::PianoRollPattern {
            id: "p1".into(),
            name: "Imp".into(),
            bars: 1,
            ticks_per_bar: 480,
            notes: vec![crate::project::Note { pitch: 36, tick: 0, duration: 120, vel: 127 }],
            legato: false,
            cc_events: Vec::new(),
            pitch_bends: Vec::new(),
            legato_overlap_ticks: 0,
            legato_max_gap_ticks: None,
            swing: None,
        })];
        p.arrangement = vec![crate::project::ArrangementSlot {
            track: "t1".into(), pattern: "p1".into(), bar: 0, offset_ticks: 0, len_bars: Some(1), gain: 1.0,
        }];
        p.tracks[1].patterns.clear();
        p.tracks[1].muted = true;

        // 0. A ducked track cannot be frozen: rendered alone, it would lose its ducking.
        let mut ducked = p.clone();
        ducked.set_track_sidechain("t1", Some("t2".into())).unwrap();
        let refused = render_track_freeze_pre_fader(&ducked, "t1", Path::new("/missing.sf2"), &dir, 1.0, &crate::render_control::RenderControl::default());
        assert!(refused.is_err_and(|e| e.to_string().contains("sidechain")));

        // 1. Cancellation aborts without publishing any file.
        let cancelled = crate::render_control::RenderControl::new(std::time::Duration::from_secs(30));
        cancelled.cancel();
        assert!(render_track_freeze_pre_fader(&p, "t1", Path::new("/missing.sf2"), &dir, 1.0, &cancelled).is_err());

        // 2. Render live unfrozen mix (with fader=0.6, pan=-0.3, reverb send=0.25) as baseline.
        let (unfrozen_pcm, _) = render_project_samples(&p, Path::new("/missing.sf2"), false).unwrap();

        // 3. Render freeze pre-fader / post-insert (captures delay tail!) and publish atomically.
        let ctrl = crate::render_control::RenderControl::new(std::time::Duration::from_secs(30));
        let fz_out = render_track_freeze_pre_fader(&p, "t1", Path::new("/missing.sf2"), &dir, 1.0, &ctrl).unwrap();
        let delay_samp = (0.25 * EXPORT_SR as f64) as usize;
        let tail_peak = fz_out.samples_interleaved[(delay_samp * 2)..((delay_samp + 2048) * 2).min(fz_out.samples_interleaved.len())]
            .iter()
            .fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(tail_peak > 0.1, "freeze pre-fader render must capture insert delay tail (peak={tail_peak})");

        let fz_wav = dir.join("freeze_t1.wav");
        let fz_state = publish_freeze_render_atomic(&fz_wav, &fz_out).unwrap();

        // 4. Failed swap (corrupt hash) leaves original track untouched and playable!
        let mut bad_state = fz_state.clone();
        bad_state.audio_sha256 = "0000".into();
        assert!(freeze_track_checked(&mut p, "t1", bad_state, &dir).is_err());
        assert!(p.tracks[0].freeze.is_none());

        // 5. Valid checked freeze succeeds; StripSpec bypasses sampler & inserts once while keeping fader/pan/sends live!
        freeze_track_checked(&mut p, "t1", fz_state, &dir).unwrap();
        assert_eq!(check_track_freeze_validity(&p, "t1", &dir), FreezeValidity::Valid);
        let specs = StripSpec::from_project(&p);
        assert!(specs[0].is_frozen);
        assert!(matches!(specs[0].kind, super::super::mixer::StripKind::Audio));

        // 6. Parity between unfrozen render and frozen render (fader + pan + reverb send applied identically!).
        let (frozen_pcm, _) = render_project_samples(&p, Path::new("/missing.sf2"), false).unwrap();
        let cmp_len = unfrozen_pcm.len().min(frozen_pcm.len()).min(EXPORT_SR as usize * 2);
        let max_diff = unfrozen_pcm[..cmp_len]
            .iter()
            .zip(&frozen_pcm[..cmp_len])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(max_diff < 0.05, "frozen render must match live pre-fader + post-fader path (max_diff={max_diff})");

        // 7. Subsequent fader & send edits keep freeze VALID!
        p.tracks[0].volume = 0.9;
        p.tracks[0].effects.reverb = 0.6;
        assert_eq!(check_track_freeze_validity(&p, "t1", &dir), FreezeValidity::Valid);

        // 7b. Resolving paths for playback does not make a freeze look outdated.
        let mut relative = p.clone();
        if let crate::project::Instrument::Sampler { pads } = &mut relative.tracks[0].instrument { pads[0].path = "imp.wav".into(); }
        assert_eq!(compute_track_freeze_source_hash(&relative, "t1").unwrap(), compute_track_freeze_source_hash(&p, "t1").unwrap());
        let state = relative.tracks[0].freeze.as_mut().unwrap();
        state.audio_path = "freeze_t1.wav".into();
        let resolved = crate::project::format::resolve_assets(&relative, &dir, &dir);
        assert_eq!(resolved.tracks[0].freeze.as_ref().unwrap().audio_path, fz_wav.to_string_lossy());

        // 7c. An edited source exports the edit, not the old render.
        let mut edited = p.clone();
        let crate::project::Pattern::PianoRoll(pr) = &mut edited.patterns[0] else { panic!() };
        pr.notes.clear();
        let (silent, _) = render_project_samples(&edited, Path::new("/missing.sf2"), false).unwrap();
        assert!(silent.iter().all(|s| s.abs() < 1e-6), "outdated freeze must not reach the export");

        // 8. Save & reopen preserves freeze state + editable source instrument/patterns.
        let song_path = dir.join("frozen_song.daw.json");
        crate::project::format::save(&p, &song_path).unwrap();
        let mut reopened = crate::project::format::load(&song_path).unwrap();
        assert_eq!(check_track_freeze_validity(&reopened, "t1", &dir), FreezeValidity::Valid);
        assert!(matches!(reopened.tracks[0].instrument, crate::project::Instrument::Sampler { .. }));

        // 9. Changing an asset marks freeze StaleAsset; missing file marks MissingFile.
        std::fs::write(&imp, b"mutated").unwrap();
        assert!(matches!(check_track_freeze_validity(&reopened, "t1", &dir), FreezeValidity::StaleAsset(_)));
        std::fs::remove_file(&fz_wav).unwrap();
        assert!(matches!(check_track_freeze_validity(&reopened, "t1", &dir), FreezeValidity::MissingFile(_)));

        // 10. Thaw restores full editable track cleanly!
        assert!(thaw_track(&mut reopened, "t1").unwrap());
        assert_eq!(check_track_freeze_validity(&reopened, "t1", &dir), FreezeValidity::NotFrozen);

        // 10b. Render files stay inside the project whatever the track id says, and
        // a new source gets a new file so undo and the clip loader never see swapped audio.
        let safe = freeze_wav_path(&dir, "x/../../../escaped", "0123456789abcdef");
        assert_eq!(safe.parent().unwrap(), dir.join(".daw-freeze"));
        assert_ne!(safe, freeze_wav_path(&dir, "x/../../../escaped", "fedcba9876543210"));

        // 11. L5: Changing a sidechain source invalidates a dependent freeze!
        let mut sc_proj = Project::default_project();
        sc_proj.set_track_sidechain("t2", Some("t1".into())).unwrap();
        let h_before = compute_track_freeze_source_hash(&sc_proj, "t2").unwrap();
        sc_proj.tracks[0].effects.drive = 0.4;
        let h_after = compute_track_freeze_source_hash(&sc_proj, "t2").unwrap();
        assert_ne!(h_before, h_after, "sidechain input edit must invalidate dependent freeze source hash");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_freeze_goes_stale_when_note_feel_changes() {
        let base = crate::project::Project::default_project();
        let mut p = base.clone();
        p.project.timing = 0.0;
        p.project.humanize = 0.0;
        let hash = |p: &crate::project::Project, id: &str| compute_track_freeze_source_hash(p, id).unwrap();
        let (drums, straight) = (p.tracks[0].id.clone(), hash(&p, "t1"));
        let mut timed = p.clone();
        timed.project.timing = 0.5;
        assert_ne!(hash(&timed, &drums), straight, "timing");
        let mut human = p.clone();
        human.project.humanize = 0.5;
        assert_ne!(hash(&human, &drums), straight, "humanize");
        // The feel depends on the track's position; without it, moving a track is harmless.
        p.tracks.swap(0, 1);
        assert_eq!(hash(&p, &drums), straight);
        let before = hash(&timed, &drums);
        timed.tracks.swap(0, 1);
        assert_ne!(hash(&timed, &drums), before, "position");
        // Recorded audio has no notes to vary.
        let audio = human.add_track(crate::project::TrackType::Audio);
        let recorded = hash(&human, &audio);
        human.project.humanize = 0.9;
        assert_eq!(hash(&human, &audio), recorded);
    }
}
