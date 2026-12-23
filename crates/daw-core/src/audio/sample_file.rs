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

/// Per-load / per-render deduplicating buffer map keyed by `(resolved_source, target_rate)`.
/// Repeated clips share immutable `Arc<Vec<f32>>` channel buffers while keeping
/// independent clip IDs, offsets, gains, and playback cursors.
#[derive(Default)]
pub struct ClipBufferMap {
    buffers: std::collections::HashMap<
        (std::path::PathBuf, u32),
        (std::sync::Arc<Vec<f32>>, std::sync::Arc<Vec<f32>>),
    >,
    decodes: usize,
}

impl ClipBufferMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn decode_count(&self) -> usize {
        self.decodes
    }

    pub fn load(
        &mut self,
        path: &Path,
        target_rate: u32,
    ) -> Result<(std::sync::Arc<Vec<f32>>, std::sync::Arc<Vec<f32>>)> {
        let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let key = (resolved, target_rate);
        if let Some((l, r)) = self.buffers.get(&key) {
            return Ok((std::sync::Arc::clone(l), std::sync::Arc::clone(r)));
        }
        let (l, r) = load_sample_stereo(path, target_rate)?;
        self.decodes += 1;
        let pair = (std::sync::Arc::new(l), std::sync::Arc::new(r));
        self.buffers.insert(
            key,
            (std::sync::Arc::clone(&pair.0), std::sync::Arc::clone(&pair.1)),
        );
        Ok(pair)
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn write_wav(path: &Path, sr: u32, frames: usize, amp: i16) {
        let mut w = hound::WavWriter::create(
            path,
            hound::WavSpec {
                channels: 2,
                sample_rate: sr,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .unwrap();
        for i in 0..frames {
            let v = if i % 2 == 0 { amp } else { -amp };
            w.write_sample(v).unwrap();
            w.write_sample(v / 2).unwrap();
        }
        w.finalize().unwrap();
    }

    #[test]
    fn clip_buffer_map_shares_100_copies_separates_rates_handles_missing_and_releases_on_drop() {
        let dir = std::env::temp_dir().join(format!("daw-e3-clips-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("clip.wav");
        write_wav(&wav, 44_100, 1024, 12000);

        let mut map = ClipBufferMap::new();
        let mut refs = Vec::new();
        for _ in 0..100 {
            refs.push(map.load(&wav, 44_100).unwrap());
        }
        assert_eq!(map.decode_count(), 1, "100 copies at one rate must decode once");
        for (l, r) in &refs[1..] {
            assert!(Arc::ptr_eq(&refs[0].0, l));
            assert!(Arc::ptr_eq(&refs[0].1, r));
        }

        // Different sample rate decodes independently.
        let (l48, r48) = map.load(&wav, 48_000).unwrap();
        assert_eq!(map.decode_count(), 2);
        assert!(!Arc::ptr_eq(&refs[0].0, &l48));
        assert!(l48.len() > refs[0].0.len());
        assert_eq!(l48.len(), r48.len());

        // Missing file returns Err without poisoning valid cache entries.
        assert!(map.load(&dir.join("missing.wav"), 44_100).is_err());
        let (again_l, _) = map.load(&wav, 44_100).unwrap();
        assert!(Arc::ptr_eq(&refs[0].0, &again_l));
        assert_eq!(map.decode_count(), 2);

        // Last-clip deletion releases buffers once the per-load map and clip handles drop.
        let weak_l = Arc::downgrade(&refs[0].0);
        drop(again_l);
        drop(refs);
        drop(map);
        assert!(weak_l.upgrade().is_none(), "shared clip PCM must free after last clip drops");

        // Overlapping clips in export share PCM yet preserve independent offsets, gains, and cursors.
        let mut p = crate::project::Project::default_project();
        p.patterns.clear();
        p.arrangement.clear();
        p.tracks.truncate(1);
        p.tracks[0].patterns.clear();
        p.tracks[0].track_type = crate::project::TrackType::Audio;
        p.tracks[0].instrument = crate::project::Instrument::AudioFile { path: String::new() };
        p.audio_clips = vec![
            crate::project::AudioClip {
                track: p.tracks[0].id.clone(),
                path: wav.display().to_string(),
                start_sec: 0.0,
                offset_sec: 0.0,
                len_sec: 0.02,
                gain: 0.5,
                ..Default::default()
            },
            crate::project::AudioClip {
                track: p.tracks[0].id.clone(),
                path: wav.display().to_string(),
                start_sec: 0.01,
                offset_sec: 0.005,
                len_sec: 0.02,
                gain: 0.25,
                ..Default::default()
            },
        ];
        let (pcm, _) = crate::audio::render_project_samples(&p, Path::new("/missing.sf2"), false).unwrap();
        assert!(pcm.iter().any(|x| x.abs() > 0.05), "overlapping shared clips render audio");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
