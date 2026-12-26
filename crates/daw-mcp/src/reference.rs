//! I3 & I4 · Reference audio alignment at matched levels (WAV & MP3, preview
//! copies only) plus `compare_to_reference` and `review_section`.

use crate::evidence::{EvidenceSource, ScopedEvidence};
use anyhow::{bail, ensure, Context, Result};
use daw_core::project::{format, Project};
use serde::Serialize;
use std::path::Path;

const SILENCE_RMS_DB: f32 = -80.0;
const CLIP_THRESHOLD: f32 = 0.999;

fn db(x: f32) -> f32 {
    if x <= 1e-9 {
        -120.0
    } else {
        20.0 * x.log10()
    }
}

/// Simple energy-flux audio onset detector returning onset times (seconds) in an
/// interleaved stereo signal. Strictly kept separate from written MIDI notes.
pub fn detect_measured_onsets_sec(interleaved: &[f32], sr: u32) -> Vec<f64> {
    let frames = interleaved.len() / 2;
    let hop = ((sr as usize) / 100).max(64); // 10 ms hop
    if frames < hop * 2 || sr == 0 {
        return Vec::new();
    }
    let mut energies = Vec::with_capacity(frames / hop);
    for chunk in interleaved.chunks_exact(hop * 2) {
        let mut sum = 0.0f64;
        for pair in chunk.as_chunks::<2>().0 {
            let m = 0.5 * (f64::from(pair[0]) + f64::from(pair[1]));
            sum += m * m;
        }
        energies.push((sum / hop as f64).sqrt());
    }
    let mean = energies.iter().sum::<f64>() / energies.len().max(1) as f64;
    if mean < 1e-4 {
        return Vec::new();
    }
    let min_gap_hops = 8usize; // 80 ms refractory window
    let mut onsets = Vec::new();
    let mut last_hop: Option<usize> = None;
    for i in 1..energies.len() {
        let flux = (energies[i] - energies[i - 1]).max(0.0);
        if flux > mean * 0.6
            && energies[i] > mean * 0.5
            && last_hop.is_none_or(|prev| i >= prev + min_gap_hops)
        {
            onsets.push((i * hop) as f64 / f64::from(sr));
            last_hop = Some(i);
        }
    }
    onsets
}

#[derive(Clone, Debug, Serialize)]
pub struct AlignedReferenceReport {
    pub reference_path: String,
    pub reference_sample_rate: u32,
    pub project_sample_rate: u32,
    pub reference_offset_sec: f64,
    pub project_range_bars: [u32; 2],
    pub project_offset_sec: f64,
    pub usable_overlap_sec: f64,
    pub applied_gain_db: f32,
    pub reference_rms_db: f32,
    pub project_rms_db: f32,
    pub reference_peak: f32,
    pub reference_silent: bool,
    pub reference_clipped: bool,
    pub short_reference: bool,
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference_preview_wav: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_preview_wav: Option<String>,
}

pub struct AlignedPreviewBuffers {
    pub report: AlignedReferenceReport,
    pub proj_overlap: Vec<f32>,
    pub ref_matched_overlap: Vec<f32>,
    pub sample_rate: u32,
}

fn write_stereo_wav(path: &Path, interleaved: &[f32], sr: u32) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: sr,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec)?;
    for &s in interleaved {
        w.write_sample(s)?;
    }
    w.finalize()?;
    Ok(())
}

/// I3 · Load a WAV or MP3 reference, resample & level-match a preview copy
/// against the project's `[start_bar, end_bar)` render without ever touching
/// the source reference file bytes or the project's export.
#[allow(clippy::too_many_arguments)]
pub fn align_reference_preview(
    project: &Project,
    sf2_path: &Path,
    base_dir: &Path,
    legacy_root: &Path,
    reference_path: &str,
    reference_offset_sec: f64,
    start_bar: u32,
    end_bar: u32,
    write_previews: bool,
) -> Result<AlignedPreviewBuffers> {
    project.validate()?;
    ensure!(start_bar < end_bar, "start_bar must be < end_bar");
    ensure!(
        reference_offset_sec.is_finite() && reference_offset_sec >= 0.0,
        "reference_offset_sec must be finite and >= 0"
    );

    let resolved_ref = format::resolve_asset_path(reference_path, base_dir, legacy_root);
    if !resolved_ref.is_file() {
        bail!(
            "reference audio not found (moved or missing): '{}' (checked {})",
            reference_path,
            resolved_ref.display()
        );
    }

    let runtime = format::resolve_assets(project, base_dir, legacy_root);
    let rendered = crate::render_cache::render_cached(&runtime, sf2_path, Some((start_bar, end_bar)))?;
    let (proj_samples, proj_sr) = (&rendered.0, rendered.1);
    let proj_frames = proj_samples.len() / 2;
    let proj_dur_sec = proj_frames as f64 / f64::from(proj_sr.max(1));
    let proj_offset_sec = daw_core::musical_time::tick_to_seconds(
        project.project.bpm,
        &project.tempo_changes,
        start_bar.saturating_mul(project.ticks_per_bar()),
    );

    // Read original WAV sample rate when available (MP3 falls back to decoded target rate).
    let ref_sr = hound::WavReader::open(&resolved_ref)
        .ok()
        .map(|r| r.spec().sample_rate)
        .unwrap_or(proj_sr);
    let (ref_left, ref_right) = daw_core::audio::load_sample_stereo(&resolved_ref, proj_sr)
        .with_context(|| format!("decode reference audio {}", resolved_ref.display()))?;
    let ref_res_total_frames = ref_left.len().min(ref_right.len());
    let mut ref_all_at_proj_sr = Vec::with_capacity(ref_res_total_frames * 2);
    for i in 0..ref_res_total_frames {
        ref_all_at_proj_sr.push(ref_left[i]);
        ref_all_at_proj_sr.push(ref_right[i]);
    }

    // Slice reference from reference_offset_sec (already resampled to proj_sr on preview copy).
    let ref_start_frame = (reference_offset_sec * f64::from(proj_sr)).round() as usize;
    let mut warnings = Vec::new();
    let ref_resampled: &[f32] = if ref_start_frame < ref_res_total_frames {
        &ref_all_at_proj_sr[ref_start_frame * 2..]
    } else {
        warnings.push(format!(
            "reference_offset_sec ({reference_offset_sec:.2}s) is past end of reference ({:.2}s)",
            ref_res_total_frames as f64 / f64::from(proj_sr.max(1))
        ));
        &[]
    };
    let ref_res_frames = ref_resampled.len() / 2;

    let overlap_frames = proj_frames.min(ref_res_frames);
    let usable_overlap_sec = overlap_frames as f64 / f64::from(proj_sr.max(1));
    let short_reference = ref_res_frames < proj_frames;
    if short_reference {
        warnings.push(format!(
            "reference excerpt ({:.2}s) is shorter than project passage ({proj_dur_sec:.2}s); comparing usable overlap ({usable_overlap_sec:.2}s)",
            ref_res_frames as f64 / f64::from(proj_sr.max(1))
        ));
    }

    let proj_overlap = proj_samples[..overlap_frames * 2].to_vec();
    let mut ref_overlap = ref_resampled[..overlap_frames * 2].to_vec();

    let proj_rms = daw_core::dsp::stereo_rms(&proj_overlap);
    let ref_rms = daw_core::dsp::stereo_rms(&ref_overlap);
    let proj_rms_db = db(proj_rms);
    let ref_rms_db = db(ref_rms);
    let ref_peak = ref_overlap
        .iter()
        .fold(0.0f32, |m, &s| m.max(s.abs()));
    let reference_silent = ref_rms_db <= SILENCE_RMS_DB;
    let reference_clipped = ref_peak >= CLIP_THRESHOLD;

    if reference_silent {
        warnings.push("reference overlap is silent (<= -80 dBFS); level matching skipped".into());
    }
    if reference_clipped {
        warnings.push(format!(
            "reference audio reaches clipping peak ({ref_peak:.3}); dynamics comparison may be limited by source clipping"
        ));
    }

    let applied_gain_db = if !reference_silent && proj_rms_db > SILENCE_RMS_DB {
        let raw_db = (proj_rms_db - ref_rms_db).clamp(-24.0, 24.0);
        // Prevent preview gain from pushing peak above 0.98.
        let max_safe_gain = if ref_peak > 1e-6 {
            0.98 / ref_peak
        } else {
            1.0
        };
        let gain = 10f32.powf(raw_db / 20.0).min(max_safe_gain);
        for s in &mut ref_overlap {
            *s *= gain;
        }
        20.0 * gain.log10()
    } else {
        0.0
    };

    let (reference_preview_wav, project_preview_wav) = if write_previews && overlap_frames > 0 {
        let dir = base_dir
            .join("renders")
            .join(format!("ref-align-{}", daw_io::session::operation_id()));
        std::fs::create_dir_all(&dir)?;
        let ref_p = dir.join("reference_matched.wav");
        let proj_p = dir.join("project_excerpt.wav");
        write_stereo_wav(&ref_p, &ref_overlap, proj_sr)?;
        write_stereo_wav(&proj_p, &proj_overlap, proj_sr)?;
        (
            Some(ref_p.display().to_string()),
            Some(proj_p.display().to_string()),
        )
    } else {
        (None, None)
    };

    Ok(AlignedPreviewBuffers {
        report: AlignedReferenceReport {
            reference_path: resolved_ref.display().to_string(),
            reference_sample_rate: ref_sr,
            project_sample_rate: proj_sr,
            reference_offset_sec,
            project_range_bars: [start_bar, end_bar],
            project_offset_sec: proj_offset_sec,
            usable_overlap_sec,
            applied_gain_db,
            reference_rms_db: ref_rms_db,
            project_rms_db: proj_rms_db,
            reference_peak: ref_peak,
            reference_silent,
            reference_clipped,
            short_reference,
            warnings,
            reference_preview_wav,
            project_preview_wav,
        },
        proj_overlap,
        ref_matched_overlap: ref_overlap,
        sample_rate: proj_sr,
    })
}

fn split_lr(interleaved: &[f32]) -> (Vec<f32>, Vec<f32>) {
    let n = interleaved.len() / 2;
    let mut l = Vec::with_capacity(n);
    let mut r = Vec::with_capacity(n);
    for pair in interleaved.as_chunks::<2>().0 {
        l.push(pair[0]);
        r.push(pair[1]);
    }
    (l, r)
}

#[derive(Clone, Debug, Serialize)]
pub struct BandDelta {
    pub band: &'static str,
    pub project_db: f32,
    pub reference_db: f32,
    pub delta_db: f32,
}

#[derive(Clone, Debug, Serialize)]
pub struct ReferenceComparisonReport {
    pub alignment: AlignedReferenceReport,
    pub dynamics: serde_json::Value,
    pub stereo_width: serde_json::Value,
    pub spectral_deltas: Vec<BandDelta>,
    pub rhythm: serde_json::Value,
    pub evidence: Vec<ScopedEvidence>,
    pub audition_question: String,
    pub automatic_edits: usize,
}

/// I4 · Compare the project passage `[start_bar, end_bar)` to a level-matched
/// reference preview, reporting dynamics, stereo width, spectral balance, and
/// measured audio onsets (strictly separate from written MIDI notes), with
/// playable positions in both sources, alignment limitations, and one
/// brief-specific audition question. Never applies automatic edits.
#[allow(clippy::too_many_arguments)]
pub fn compare_to_reference(
    project: &Project,
    sf2_path: &Path,
    base_dir: &Path,
    legacy_root: &Path,
    reference_path: &str,
    reference_offset_sec: f64,
    start_bar: u32,
    end_bar: u32,
    brief: Option<&str>,
    write_previews: bool,
) -> Result<ReferenceComparisonReport> {
    let aligned = align_reference_preview(
        project,
        sf2_path,
        base_dir,
        legacy_root,
        reference_path,
        reference_offset_sec,
        start_bar,
        end_bar,
        write_previews,
    )?;
    let sr = aligned.sample_rate;
    let (pl, pr) = split_lr(&aligned.proj_overlap);
    let (rl, rr) = split_lr(&aligned.ref_matched_overlap);

    let proj_bands = crate::analysis::spectral_stereo_bands(&pl, &pr, sr);
    let ref_bands = crate::analysis::spectral_stereo_bands(&rl, &rr, sr);
    let spectral_deltas: Vec<BandDelta> = proj_bands
        .iter()
        .zip(&ref_bands)
        .map(|((name, pd), (_, rd))| BandDelta {
            band: name,
            project_db: *pd,
            reference_db: *rd,
            delta_db: *pd - *rd,
        })
        .collect();

    let proj_peak = aligned.proj_overlap.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
    let ref_peak_matched = aligned.ref_matched_overlap.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
    let proj_rms = daw_core::dsp::stereo_rms(&aligned.proj_overlap);
    let ref_rms_matched = daw_core::dsp::stereo_rms(&aligned.ref_matched_overlap);
    let proj_crest_db = db(proj_peak) - db(proj_rms);
    let ref_crest_db = db(ref_peak_matched) - db(ref_rms_matched);

    let proj_corr = daw_core::dsp::stereo_correlation(&aligned.proj_overlap);
    let ref_corr = daw_core::dsp::stereo_correlation(&aligned.ref_matched_overlap);

    // Keep measured audio onsets strictly separate from written MIDI note counts!
    let proj_measured_onsets = detect_measured_onsets_sec(&aligned.proj_overlap, sr);
    let ref_measured_onsets = detect_measured_onsets_sec(&aligned.ref_matched_overlap, sr);
    let written_notes_in_range: usize = project
        .tracks
        .iter()
        .filter(|t| !t.muted)
        .map(|t| {
            let tpb = project.ticks_per_bar();
            let lo = start_bar * tpb;
            let hi = end_bar * tpb;
            daw_core::project::phrase::capture_track_scheduled_events(project, &t.id, hi)
                .into_iter()
                .filter(|ev| matches!(ev, daw_core::project::phrase::ScheduledEventTuple::NoteOn { tick, .. } if *tick >= lo && *tick < hi))
                .count()
        })
        .sum();

    let biggest_band = spectral_deltas
        .iter()
        .max_by(|a, b| a.delta_db.abs().total_cmp(&b.delta_db.abs()));

    let mut limitations = aligned.report.warnings.clone();
    if aligned.report.usable_overlap_sec < 2.0 {
        limitations.push(
            "Alignment uncertainty: usable overlap is under 2.0 s; verify offset by ear before judging groove or spectral tilt."
                .into(),
        );
    }
    limitations.push(
        "Measured audio onsets (energy-flux peaks) are reported separately from written/scheduled MIDI notes and may reflect reverb/attack envelopes."
            .into(),
    );

    let project_hash = format::project_revision(project)?;
    let band_obs = biggest_band
        .map(|b| {
            format!(
                "Largest spectral difference in {} band ({:+.1} dB: project {:.1} dB vs matched reference {:.1} dB)",
                b.band, b.delta_db, b.project_db, b.reference_db
            )
        })
        .unwrap_or_else(|| "No spectral bands measured".into());
    let evidence = vec![
        ScopedEvidence {
            source: EvidenceSource::Rendered,
            project_hash: project_hash.clone(),
            revision: None,
            range: [start_bar, end_bar],
            track_ids: project.tracks.iter().map(|t| t.id.clone()).collect(),
            observation: format!(
                "{band_obs}; crest factor project {proj_crest_db:.1} dB vs reference {ref_crest_db:.1} dB; stereo correlation {proj_corr:+.2} vs {ref_corr:+.2}."
            ),
            limitation: Some(limitations.join(" ")),
            audition_suggestion: Some(format!(
                "Audition project bars {}–{} ({:.2}s) beside reference @{:.2}s (matched {:+.1} dB).",
                start_bar + 1,
                end_bar,
                aligned.report.project_offset_sec,
                reference_offset_sec,
                aligned.report.applied_gain_db
            )),
        },
        ScopedEvidence {
            source: EvidenceSource::Written,
            project_hash,
            revision: None,
            range: [start_bar, end_bar],
            track_ids: project.tracks.iter().map(|t| t.id.clone()).collect(),
            observation: format!(
                "Scheduled written notes in bars {start_bar}..{end_bar}: {written_notes_in_range} (distinct from {} project / {} reference measured audio onsets).",
                proj_measured_onsets.len(),
                ref_measured_onsets.len()
            ),
            limitation: Some("Written note count does not capture audio clips, synth release tails, or reference arrangement.".into()),
            audition_suggestion: None,
        },
    ];

    let brief_focus = brief
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("overall tonal balance and punch");
    let audition_question = match biggest_band {
        Some(b) if b.delta_db.abs() >= 3.0 => format!(
            "For your goal ({brief_focus}), listen to bars {}–{} against the level-matched reference at {:.2}s: does the {:+.1} dB difference in the {} band fit the mood you want, or should we audition one targeted adjustment?",
            start_bar + 1,
            end_bar,
            reference_offset_sec,
            b.delta_db,
            b.band
        ),
        _ => format!(
            "For your goal ({brief_focus}), listen to bars {}–{} against the level-matched reference at {:.2}s: which feels closer to your intent in dynamics, width, and groove?",
            start_bar + 1,
            end_bar,
            reference_offset_sec
        ),
    };

    Ok(ReferenceComparisonReport {
        alignment: aligned.report,
        dynamics: serde_json::json!({
            "project_rms_db": db(proj_rms),
            "reference_matched_rms_db": db(ref_rms_matched),
            "project_peak_db": db(proj_peak),
            "reference_matched_peak_db": db(ref_peak_matched),
            "project_crest_db": proj_crest_db,
            "reference_crest_db": ref_crest_db,
        }),
        stereo_width: serde_json::json!({
            "project_correlation": proj_corr,
            "reference_correlation": ref_corr,
            "project_width_estimate": (1.0 - proj_corr.clamp(-1.0, 1.0)) * 0.5,
            "reference_width_estimate": (1.0 - ref_corr.clamp(-1.0, 1.0)) * 0.5,
        }),
        spectral_deltas,
        rhythm: serde_json::json!({
            "measured_audio_onsets": {
                "project_count": proj_measured_onsets.len(),
                "reference_count": ref_measured_onsets.len(),
                "project_positions_sec": proj_measured_onsets.into_iter().take(32).collect::<Vec<_>>(),
                "reference_positions_sec": ref_measured_onsets.into_iter().take(32).collect::<Vec<_>>(),
            },
            "written_scheduled_notes_count": written_notes_in_range,
        }),
        evidence,
        audition_question,
        automatic_edits: 0,
    })
}

/// I4 · Section review combining symbolic/scheduled context (sections, active
/// chord, melody evidence) and optional rendered mix evidence. When
/// `include_render` is false, performs a fast text-only review and explicitly
/// states that audio was not rendered. Never makes automatic edits.
#[allow(clippy::too_many_arguments)]
pub fn review_section(
    project: &Project,
    path: &Path,
    sf2_path: &Path,
    start_bar: u32,
    end_bar: u32,
    lead_track_id: Option<&str>,
    brief: Option<&str>,
    include_render: bool,
) -> Result<serde_json::Value> {
    project.validate()?;
    ensure!(start_bar < end_bar, "review_section requires start_bar < end_bar");
    let ctx = crate::context::build_context(
        project,
        path,
        None,
        &crate::context::ContextFilter {
            start_bar: Some(start_bar),
            end_bar: Some(end_bar),
            ..Default::default()
        },
    )
    .map_err(anyhow::Error::msg)?;

    let mut evidence: Vec<ScopedEvidence> = Vec::new();
    let project_hash = format::project_revision(project)?;
    let section_names: Vec<String> = ctx.sections.iter().map(|s| s.name.clone()).collect();
    let chord_label = ctx
        .active_chord_at_start
        .as_ref()
        .map(|c| c.symbol.as_str())
        .unwrap_or("none");
    evidence.push(ScopedEvidence {
        source: EvidenceSource::Written,
        project_hash: project_hash.clone(),
        revision: None,
        range: [start_bar, end_bar],
        track_ids: ctx.tracks.iter().map(|t| t.id.clone()).collect(),
        observation: format!(
            "Passage bars {start_bar}..{end_bar}: sections {:?}, active chord at start '{}', {} chord change(s), {} scoped comment(s).",
            section_names,
            chord_label,
            ctx.chords.len(),
            ctx.comments.len()
        ),
        limitation: if !include_render {
            Some("Text-only review (measurements/symbolic only — no audio rendered or heard).".into())
        } else {
            None
        },
        audition_suggestion: Some(format!("Audition bars {}–{} in full mix.", start_bar + 1, end_bar)),
    });

    if let Some(lid) = lead_track_id {
        if let Ok(mel) = crate::melody::melody_evidence(project, lid, Some(start_bar), Some(end_bar), None) {
            evidence.push(mel.evidence);
        }
    }
    if include_render {
        let mix_ev = crate::mix_analysis::mix_evidence(
            project,
            sf2_path,
            lead_track_id,
            Some(start_bar),
            Some(end_bar),
            None,
        )?;
        evidence.extend(mix_ev);
    }

    let brief_text = brief
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("clarity and musical flow");
    let audition_question = format!(
        "Listen to bars {}–{} focusing on {brief_text}: does this section feel balanced as written, or which single element would you like to audition in an A/B take?",
        start_bar + 1,
        end_bar
    );
    Ok(serde_json::json!({
        "mode": if include_render { "rendered_and_symbolic" } else { "text_only_measurements" },
        "audio_rendered": include_render,
        "range": [start_bar, end_bar],
        "sections": ctx.sections,
        "active_chord_at_start": ctx.active_chord_at_start,
        "chords": ctx.chords,
        "comments": ctx.comments,
        "evidence": evidence,
        "audition_question": audition_question,
        "listener_judgment": serde_json::Value::Null,
        "automatic_edits": 0,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use daw_core::project::{Instrument, Track, TrackType};

    fn write_sine_wav(path: &Path, sr: u32, freq: f32, amp: f32, secs: f32) {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: sr,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        let frames = (sr as f32 * secs) as usize;
        for i in 0..frames {
            let s = (2.0 * std::f32::consts::PI * freq * i as f32 / sr as f32).sin() * amp;
            w.write_sample(s).unwrap();
            w.write_sample(s).unwrap();
        }
        w.finalize().unwrap();
    }

    #[test]
    fn i3_i4_align_two_rates_silence_clipped_short_relocated_and_single_band_delta() {
        let dir = std::env::temp_dir().join(format!("daw_i3_i4_{}", daw_io::session::operation_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sf2 = dir.join("dummy.sf2");
        std::fs::write(&sf2, b"").unwrap();

        // Project: 44.1 kHz audio track with 200 Hz (bass) + 2500 Hz (high-mid) equal sine bed.
        let proj_wav = dir.join("proj.wav");
        {
            let spec = hound::WavSpec { channels: 2, sample_rate: 44100, bits_per_sample: 32, sample_format: hound::SampleFormat::Float };
            let mut w = hound::WavWriter::create(&proj_wav, spec).unwrap();
            for i in 0..(44100 * 4) {
                let t = i as f32 / 44100.0;
                let s = (2.0 * std::f32::consts::PI * 200.0 * t).sin() * 0.2
                    + (2.0 * std::f32::consts::PI * 2500.0 * t).sin() * 0.05;
                w.write_sample(s).unwrap();
                w.write_sample(s).unwrap();
            }
            w.finalize().unwrap();
        }
        let mut proj = Project::default_project();
        proj.project.bpm = 120.0;
        proj.patterns.clear();
        proj.arrangement.clear();
        proj.tracks = vec![Track {
            id: "bed".into(), name: "Bed".into(), track_type: TrackType::Audio,
            instrument: Instrument::AudioFile { path: "proj.wav".into() },
            volume: 1.0, pan: 0.0, muted: false, patterns: vec![], effects: Default::default(),
            comments: vec![], volume_automation: vec![], modulators: vec![], clap_fx: vec![],
            tuning_cents: 0.0, pitch_bend_range_semitones: 2, input: None, freeze: None, sidechain_source: None,
        }];

        // Reference at 48 kHz (different sample rate!) with MUCH louder 2500 Hz high-mid band!
        let ref_48k = dir.join("ref48k.wav");
        {
            let spec = hound::WavSpec { channels: 2, sample_rate: 48000, bits_per_sample: 32, sample_format: hound::SampleFormat::Float };
            let mut w = hound::WavWriter::create(&ref_48k, spec).unwrap();
            for i in 0..(48000 * 4) {
                let t = i as f32 / 48000.0;
                let s = (2.0 * std::f32::consts::PI * 200.0 * t).sin() * 0.05
                    + (2.0 * std::f32::consts::PI * 2500.0 * t).sin() * 0.35;
                w.write_sample(s).unwrap();
                w.write_sample(s).unwrap();
            }
            w.finalize().unwrap();
        }
        let ref_bytes_before = std::fs::read(&ref_48k).unwrap();

        let cmp = compare_to_reference(
            &proj, &sf2, &dir, &dir, "ref48k.wav", 0.25, 0, 2,
            Some("check high-mid clarity"), true,
        ).unwrap();
        assert_eq!(cmp.alignment.reference_sample_rate, 48000);
        assert_eq!(cmp.alignment.project_sample_rate, 44100);
        assert_eq!(cmp.automatic_edits, 0);
        assert!(cmp.audition_question.contains("check high-mid clarity"), "{}", cmp.audition_question);
        // Source reference bytes untouched!
        assert_eq!(std::fs::read(&ref_48k).unwrap(), ref_bytes_before);
        // High-mid band shows clear negative delta (project quieter than reference in high-mid).
        let hm = cmp.spectral_deltas.iter().find(|b| b.band == "high-mid").unwrap();
        assert!(hm.delta_db < -6.0, "expected strong high-mid delta: {:?}", cmp.spectral_deltas);

        // Silent reference flagged cleanly without NaN.
        let silent_wav = dir.join("silent.wav");
        write_sine_wav(&silent_wav, 44100, 440.0, 0.0, 2.0);
        let sil = align_reference_preview(&proj, &sf2, &dir, &dir, "silent.wav", 0.0, 0, 1, false).unwrap();
        assert!(sil.report.reference_silent && sil.report.applied_gain_db == 0.0);

        // Clipped short reference flagged cleanly.
        let clip_short = dir.join("clip_short.wav");
        write_sine_wav(&clip_short, 44100, 440.0, 1.0, 0.5);
        let cs = align_reference_preview(&proj, &sf2, &dir, &dir, "clip_short.wav", 0.0, 0, 2, false).unwrap();
        assert!(cs.report.reference_clipped && cs.report.short_reference);
        assert!(cs.report.usable_overlap_sec < 0.6);

        // Relocated/missing file errors clearly.
        assert!(align_reference_preview(&proj, &sf2, &dir, &dir, "relocated_gone.wav", 0.0, 0, 1, false).is_err());

        // Text-only review_section reports audio_rendered=false and makes 0 edits.
        let txt = review_section(&proj, &dir.join("song.daw.json"), &sf2, 0, 2, None, Some("pacing"), false).unwrap();
        assert_eq!(txt["audio_rendered"], false);
        assert_eq!(txt["automatic_edits"], 0);
        assert!(txt["listener_judgment"].is_null());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
