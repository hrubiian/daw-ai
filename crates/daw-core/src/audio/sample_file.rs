use super::engine::{load_wav_stereo, peak_buckets, resample_stereo, wav_duration_sec, wav_peaks};
use anyhow::{ensure, Context, Result};
use std::{fs::File, path::Path};
use symphonia::core::{
    audio::{Audio, GenericAudioBufferRef},
    formats::{probe::Hint, FormatOptions, TrackType},
    io::MediaSourceStream,
};

fn is_mp3(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp3"))
}

/// Decode a WAV or MP3 sample into stereo, resampling to the engine rate.
pub fn load_sample_stereo(path: &Path, target_rate: u32) -> Result<(Vec<f32>, Vec<f32>)> {
    if !is_mp3(path) {
        return load_wav_stereo(path, target_rate);
    }
    let mut left = Vec::new();
    let mut right = Vec::new();
    let (_, rate) = decode_mp3(path, |l, r| {
        left.extend_from_slice(l);
        right.extend_from_slice(r);
    })?;
    Ok(resample_stereo(left, right, rate, target_rate))
}

/// Duration at the file's native rate, excluding MP3 encoder delay and padding.
pub fn sample_duration_sec(path: &Path) -> Result<f64> {
    if !is_mp3(path) {
        return wav_duration_sec(path);
    }
    let (frames, rate) = decode_mp3(path, |_, _| {})?;
    Ok(frames as f64 / f64::from(rate))
}

/// Peak buckets and duration for an arrangement clip's source file.
pub fn sample_waveform(path: &Path, buckets: usize) -> Result<(Vec<f32>, f64)> {
    if !is_mp3(path) {
        return Ok((wav_peaks(path, buckets)?, wav_duration_sec(path)?));
    }
    let mut mono = Vec::new();
    let (frames, rate) = decode_mp3(path, |left, right| {
        mono.extend(left.iter().zip(right).map(|(l, r)| (l + r) * 0.5));
    })?;
    Ok((
        peak_buckets(frames, buckets, |i| mono[i]),
        frames as f64 / f64::from(rate),
    ))
}

fn decode_mp3(path: &Path, mut consume: impl FnMut(&[f32], &[f32])) -> Result<(usize, u32)> {
    let source = MediaSourceStream::new(Box::new(File::open(path)?), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("mp3");
    let mut format = symphonia::default::get_probe().probe(
        &hint,
        source,
        FormatOptions::default(),
        Default::default(),
    )?;
    let track = format
        .default_track(TrackType::Audio)
        .context("MP3 has no audio track")?;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .context("MP3 has no audio codec parameters")?;
    let mut decoder =
        symphonia::default::get_codecs().make_audio_decoder(params, &Default::default())?;

    let mut frames = 0;
    let mut rate = 0;
    while let Some(packet) = format.next_packet()? {
        // Skip a damaged frame, as players do; only I/O or format errors fail.
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(symphonia::core::errors::Error::DecodeError(_)) => continue,
            Err(error) => return Err(error.into()),
        };
        let GenericAudioBufferRef::F32(decoded) = decoded else {
            anyhow::bail!("unexpected MP3 sample format");
        };
        rate = decoded.spec().rate();
        let left = decoded.plane(0).context("MP3 has no audio channels")?;
        let right = decoded.plane(1).unwrap_or(left);
        frames += left.len();
        consume(left, right);
    }
    ensure!(frames > 0 && rate > 0, "MP3 has no playable samples");
    Ok((frames, rate))
}
