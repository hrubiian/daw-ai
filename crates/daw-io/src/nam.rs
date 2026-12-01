use anyhow::{Context, Result};
use daw_core::audio::{
    amp::{AmpSettings, Cabinet, GuitarRig},
    nam::NamModel,
};
use std::{io::Read, path::Path};

pub fn read_capture(path: &Path) -> Result<Vec<u8>> {
    anyhow::ensure!(
        NamModel::AVAILABLE,
        "this build has no NAM support; rebuild with --features nam"
    );
    const MAX_CAPTURE_BYTES: u64 = 64 * 1024 * 1024;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_CAPTURE_BYTES + 1).read_to_end(&mut bytes))
        .with_context(|| format!("read NAM capture {}", path.display()))?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_CAPTURE_BYTES,
        "NAM capture exceeds 64 MiB"
    );
    Ok(bytes)
}

/// Print a dry mono WAV to a new file, preserving length and sample rate.
pub fn reamp_wav(
    input: &Path,
    output: &Path,
    capture: &Path,
    cabinet: Option<&str>,
) -> Result<u64> {
    anyhow::ensure!(
        !output.exists(),
        "output already exists: {}",
        output.display()
    );
    let mut source = hound::WavReader::open(input)
        .with_context(|| format!("open dry WAV {}", input.display()))?;
    let spec = source.spec();
    anyhow::ensure!(
        spec.channels == 1 && source.duration() > 0,
        "reamping needs a nonempty mono WAV"
    );
    let data = read_capture(capture)?;
    let model = NamModel::load(&data, spec.sample_rate)
        .with_context(|| format!("load NAM capture {}", capture.display()))?;
    let delay = model.latency_frames() as usize;
    let mut rig = GuitarRig::new(spec.sample_rate);
    rig.set_nam(model);
    let cabinet = if let Some(path) = cabinet {
        rig.set_ir(&crate::cabinet::load_ir(path, spec.sample_rate)?);
        Cabinet::Ir
    } else {
        Cabinet::Off
    };
    rig.set(AmpSettings {
        amp_on: true,
        gate: 0.0,
        level: 0.5,
        cabinet,
        ..AmpSettings::default()
    });

    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    let mut writer = hound::WavWriter::new(
        temporary.as_file_mut(),
        hound::WavSpec {
            channels: 1,
            sample_rate: spec.sample_rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        },
    )?;
    let mut samples: Box<dyn Iterator<Item = hound::Result<f32>>> = match spec.sample_format {
        hound::SampleFormat::Float => Box::new(source.samples::<f32>()),
        hound::SampleFormat::Int => {
            let scale = (1_u64 << (spec.bits_per_sample.clamp(1, 32) - 1)) as f32;
            Box::new(
                source
                    .samples::<i32>()
                    .map(move |s| s.map(|v| v as f32 / scale)),
            )
        }
    };
    let mut samples = samples.by_ref().chain((0..delay).map(|_| Ok(0.0)));
    let mut skip = delay;
    let mut written = 0;
    let mut block = [0.0; 256];
    loop {
        let mut length = 0;
        for (slot, sample) in block.iter_mut().zip(samples.by_ref()) {
            *slot = sample?;
            length += 1;
        }
        if length == 0 {
            break;
        }
        rig.process_block(&mut block[..length]);
        let trim = skip.min(length);
        skip -= trim;
        for &sample in &block[trim..length] {
            writer.write_sample(sample)?;
            written += 1;
        }
    }
    writer.finalize()?;
    temporary.persist_noclobber(output)?;
    Ok(written)
}
