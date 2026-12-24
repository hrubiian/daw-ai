pub static LATE_AUDIO_EVENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static CALLBACK_OVERRUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static CALLBACK_MAX_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static AUDIO_STREAM_ERRORS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static AUDIO_STREAM_STALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static AUDIO_STREAM_RECOVERIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static SUPPRESSED_PARTIAL_ACKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const RING_CRITICAL_RESERVE: usize = 256;

/// Best-effort one-shot elevation of the RT audio callback thread priority on
/// Linux (zero allocations, never panics): tries `SCHED_FIFO` priority 20 first,
/// falling back to `setpriority(PRIO_PROCESS, 0, -10)` when unprivileged.
fn boost_audio_thread_priority() {
    #[cfg(target_os = "linux")]
    unsafe {
        let param = libc::sched_param { sched_priority: 20 };
        let rc = libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param);
        if rc != 0 {
            let _ = libc::setpriority(libc::PRIO_PROCESS, 0, -10);
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AudioDiagnostics {
    pub dropped_events: u64,
    #[serde(default)]
    pub late_events: u64,
    #[serde(default)]
    pub dropped_plugin_events: u64,
    #[serde(default)]
    pub plugin_process_errors: u64,
    #[serde(default)]
    pub sampler_voice_steals: u64,
    #[serde(default)]
    pub clip_voice_overloads: u64,
    #[serde(default)]
    pub deferred_clap_teardowns: u64,
    #[serde(default)]
    pub suppressed_partial_acks: u64,
    pub callback_overruns: u64,
    pub callback_max_ns: u64,
    pub stream_errors: u64,
    #[serde(default)]
    pub stream_stalls: u64,
    #[serde(default)]
    pub stream_recoveries: u64,
}

impl AudioDiagnostics {
    /// Compute recent per-interval deltas from an earlier snapshot, keeping
    /// recent activity separate from lifetime totals.
    pub fn delta_since(&self, previous: &Self) -> Self {
        Self {
            dropped_events: self.dropped_events.saturating_sub(previous.dropped_events),
            late_events: self.late_events.saturating_sub(previous.late_events),
            dropped_plugin_events: self
                .dropped_plugin_events
                .saturating_sub(previous.dropped_plugin_events),
            plugin_process_errors: self
                .plugin_process_errors
                .saturating_sub(previous.plugin_process_errors),
            sampler_voice_steals: self
                .sampler_voice_steals
                .saturating_sub(previous.sampler_voice_steals),
            clip_voice_overloads: self
                .clip_voice_overloads
                .saturating_sub(previous.clip_voice_overloads),
            deferred_clap_teardowns: self
                .deferred_clap_teardowns
                .saturating_sub(previous.deferred_clap_teardowns),
            suppressed_partial_acks: self
                .suppressed_partial_acks
                .saturating_sub(previous.suppressed_partial_acks),
            callback_overruns: self
                .callback_overruns
                .saturating_sub(previous.callback_overruns),
            callback_max_ns: self.callback_max_ns,
            stream_errors: self.stream_errors.saturating_sub(previous.stream_errors),
            stream_stalls: self.stream_stalls.saturating_sub(previous.stream_stalls),
            stream_recoveries: self
                .stream_recoveries
                .saturating_sub(previous.stream_recoveries),
        }
    }
}

/// Lock-free bounded microsecond latency histogram (64 log-linear buckets from
/// 0 µs up to >65 ms) updated inside the RT audio callback with zero allocations.
pub const CALLBACK_HIST_BUCKETS: usize = 64;

/// Upper bound in microseconds for histogram bucket `idx` (`0..64`).
pub fn callback_hist_bucket_upper_us(idx: usize) -> u64 {
    if idx < 16 {
        // 0..160 µs in 10 µs steps
        ((idx + 1) * 10) as u64
    } else if idx < 32 {
        // 160..960 µs in 50 µs steps
        160 + ((idx - 15) * 50) as u64
    } else if idx < 48 {
        // 960..4160 µs in 200 µs steps
        960 + ((idx - 31) * 200) as u64
    } else {
        // 4160..68160 µs in 4000 µs steps
        4160 + ((idx - 47) * 4000) as u64
    }
}

fn callback_hist_bucket_index(elapsed_ns: u64) -> usize {
    let us = elapsed_ns / 1000;
    if us < 160 {
        (us / 10) as usize
    } else if us < 960 {
        16 + ((us - 160) / 50) as usize
    } else if us < 4160 {
        32 + ((us - 960) / 200) as usize
    } else {
        (48 + ((us - 4160) / 4000) as usize).min(CALLBACK_HIST_BUCKETS - 1)
    }
}

/// Summary of callback execution latency percentiles derived off-thread from the
/// lock-free histogram.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CallbackLatencyReport {
    pub count: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
}

/// Per-stream counters so each opened output stream tracks its own lifetime
/// totals and recent deltas independently of process-wide globals.
pub struct StreamDiagnostics {
    pub dropped_events: std::sync::atomic::AtomicU64,
    pub late_events: std::sync::atomic::AtomicU64,
    pub callback_overruns: std::sync::atomic::AtomicU64,
    pub callback_max_ns: std::sync::atomic::AtomicU64,
    pub stream_errors: std::sync::atomic::AtomicU64,
    pub stream_stalls: std::sync::atomic::AtomicU64,
    pub stream_recoveries: std::sync::atomic::AtomicU64,
    pub suppressed_partial_acks: std::sync::atomic::AtomicU64,
    pub callback_count: std::sync::atomic::AtomicU64,
    /// Microseconds since stream epoch when the most recent audio callback ran.
    pub last_callback_us: std::sync::atomic::AtomicU64,
    callback_hist: [std::sync::atomic::AtomicU64; CALLBACK_HIST_BUCKETS],
}

impl Default for StreamDiagnostics {
    fn default() -> Self {
        Self {
            dropped_events: Default::default(),
            late_events: Default::default(),
            callback_overruns: Default::default(),
            callback_max_ns: Default::default(),
            stream_errors: Default::default(),
            stream_stalls: Default::default(),
            stream_recoveries: Default::default(),
            suppressed_partial_acks: Default::default(),
            callback_count: Default::default(),
            last_callback_us: Default::default(),
            callback_hist: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
        }
    }
}

impl StreamDiagnostics {
    pub fn record_callback_ns(&self, elapsed_ns: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        self.callback_count.fetch_add(1, Relaxed);
        self.callback_max_ns.fetch_max(elapsed_ns, Relaxed);
        let idx = callback_hist_bucket_index(elapsed_ns);
        self.callback_hist[idx].fetch_add(1, Relaxed);
    }

    pub fn record_heartbeat_us(&self, since_epoch_us: u64) {
        self.last_callback_us
            .store(since_epoch_us, std::sync::atomic::Ordering::Relaxed);
    }

    /// True once callbacks have begun AND no callback has executed for more
    /// than `threshold_us` microseconds (detects silent ALSA/PipeWire stalls).
    pub fn is_stalled(&self, now_since_epoch_us: u64, threshold_us: u64) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        if self.callback_count.load(Relaxed) == 0 {
            return false;
        }
        let last = self.last_callback_us.load(Relaxed);
        now_since_epoch_us.saturating_sub(last) > threshold_us
    }

    pub fn latency_report(&self) -> CallbackLatencyReport {
        use std::sync::atomic::Ordering::Relaxed;
        let counts: [u64; CALLBACK_HIST_BUCKETS] =
            std::array::from_fn(|i| self.callback_hist[i].load(Relaxed));
        let total: u64 = counts.iter().sum();
        let max_us = self.callback_max_ns.load(Relaxed) / 1000;
        if total == 0 {
            return CallbackLatencyReport {
                count: 0,
                p50_us: 0,
                p95_us: 0,
                p99_us: 0,
                max_us,
            };
        }
        let pct = |p: f64| -> u64 {
            let target = ((total as f64) * p).ceil().max(1.0) as u64;
            let mut acc = 0u64;
            for (i, &c) in counts.iter().enumerate() {
                acc = acc.saturating_add(c);
                if acc >= target {
                    return callback_hist_bucket_upper_us(i).min(max_us.max(10));
                }
            }
            max_us
        };
        CallbackLatencyReport {
            count: total,
            p50_us: pct(0.50),
            p95_us: pct(0.95),
            p99_us: pct(0.99),
            max_us,
        }
    }

    pub fn snapshot(&self) -> AudioDiagnostics {
        use std::sync::atomic::Ordering::Relaxed;
        AudioDiagnostics {
            dropped_events: self.dropped_events.load(Relaxed),
            late_events: self.late_events.load(Relaxed),
            dropped_plugin_events: super::clap::DROPPED_CLAP_EVENTS.load(Relaxed),
            plugin_process_errors: super::clap::CLAP_PROCESS_ERRORS.load(Relaxed),
            sampler_voice_steals: super::mixer::SAMPLER_VOICE_STEALS.load(Relaxed),
            clip_voice_overloads: super::mixer::CLIP_VOICE_OVERLOADS.load(Relaxed),
            deferred_clap_teardowns: super::mixer::DEFERRED_CLAP_TEARDOWNS.load(Relaxed),
            suppressed_partial_acks: self.suppressed_partial_acks.load(Relaxed),
            callback_overruns: self.callback_overruns.load(Relaxed),
            callback_max_ns: self.callback_max_ns.load(Relaxed),
            stream_errors: self.stream_errors.load(Relaxed),
            stream_stalls: self.stream_stalls.load(Relaxed),
            stream_recoveries: self.stream_recoveries.load(Relaxed),
        }
    }
}

fn enqueue_with_reserve(
    producer: &mut ringbuf::HeapProd<AudioEvent>,
    event: AudioEvent,
    reserve: usize,
    stream_dropped: Option<&std::sync::atomic::AtomicU64>,
) -> bool {
    let critical = super::scheduling::is_critical_audio_event(&event);
    if !critical && producer.vacant_len() <= reserve {
        DROPPED_AUDIO_EVENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(c) = stream_dropped {
            c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        return false;
    }
    if producer.try_push(event).is_err() {
        DROPPED_AUDIO_EVENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(c) = stream_dropped {
            c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        false
    } else {
        true
    }
}

#[cfg(test)]
fn enqueue(producer: &mut ringbuf::HeapProd<AudioEvent>, event: AudioEvent) -> bool {
    let reserve = if producer.capacity().get() > RING_CRITICAL_RESERVE * 2 {
        RING_CRITICAL_RESERVE
    } else {
        0
    };
    enqueue_with_reserve(producer, event, reserve, None)
}

pub fn diagnostics() -> AudioDiagnostics {
    use std::sync::atomic::Ordering::Relaxed;
    AudioDiagnostics {
        sampler_voice_steals: super::mixer::SAMPLER_VOICE_STEALS.load(Relaxed),
        clip_voice_overloads: super::mixer::CLIP_VOICE_OVERLOADS.load(Relaxed),
        deferred_clap_teardowns: super::mixer::DEFERRED_CLAP_TEARDOWNS.load(Relaxed),
        suppressed_partial_acks: SUPPRESSED_PARTIAL_ACKS.load(Relaxed),
        dropped_plugin_events: super::clap::DROPPED_CLAP_EVENTS.load(Relaxed),
        plugin_process_errors: super::clap::CLAP_PROCESS_ERRORS.load(Relaxed),
        late_events: LATE_AUDIO_EVENTS.load(Relaxed),
        dropped_events: DROPPED_AUDIO_EVENTS.load(Relaxed),
        callback_overruns: CALLBACK_OVERRUNS.load(Relaxed),
        callback_max_ns: CALLBACK_MAX_NS.load(Relaxed),
        stream_errors: AUDIO_STREAM_ERRORS.load(Relaxed),
        stream_stalls: AUDIO_STREAM_STALLS.load(Relaxed),
        stream_recoveries: AUDIO_STREAM_RECOVERIES.load(Relaxed),
    }
}
pub static DROPPED_AUDIO_EVENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
use super::mixer::{AudioEvent, Mixer, StripMeter};
use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use ringbuf::traits::{Consumer, Producer, Split, Observer};
use ringbuf::HeapRb;
use rustysynth::{SoundFont, Synthesizer, SynthesizerSettings};
use std::path::Path;
use std::sync::{Arc, Mutex};

pub fn write_wav(path: &Path, samples: &[f32], sample_rate: u32, channels: u16) -> Result<()> {
    let spec = hound::WavSpec {
        channels,
        sample_rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec)?;
    for &s in samples { writer.write_sample(s)?; }
    writer.finalize()?;
    Ok(())
}

// ── WAV loading helper (used by relay thread) ─────────────────────────────────

/// Decode every sample to f32 in [-1, 1]. Integer samples are scaled by
/// their real bit depth (hound returns raw values, so 24-bit data divided by
/// 2^31 came out 48 dB quiet). Stops at the first decode error: a truncated
/// file — or a 44-byte header claiming gigabytes of data — can't expand into
/// a huge zero-filled buffer.
pub fn read_samples_f32<R: std::io::Read>(reader: &mut hound::WavReader<R>) -> Vec<f32> {
    let spec = reader.spec();
    match spec.sample_format {
        hound::SampleFormat::Float => reader.samples::<f32>().map_while(|s| s.ok()).collect(),
        hound::SampleFormat::Int => {
            let bits = spec.bits_per_sample.clamp(1, 32) as u32;
            let scale = 1.0 / (1u64 << (bits - 1)) as f32;
            reader.samples::<i32>().map_while(|s| s.ok()).map(|s| s as f32 * scale).collect()
        }
    }
}

pub fn load_wav_stereo(path: &Path, target_sr: u32) -> Result<(Vec<f32>, Vec<f32>)> {
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    let source_sr = spec.sample_rate;
    let ch = spec.channels as usize;
    if ch == 0 || source_sr == 0 {
        anyhow::bail!("invalid WAV header ({ch} channels, {source_sr} Hz)");
    }

    let raw = read_samples_f32(&mut reader);

    let frames = raw.len() / ch;
    let left:  Vec<f32> = (0..frames).map(|i| raw[i * ch]).collect();
    let right: Vec<f32> = if ch >= 2 {
        (0..frames).map(|i| raw[i * ch + 1]).collect()
    } else {
        left.clone()
    };

    Ok(resample_stereo(left, right, source_sr, target_sr))
}

pub(super) fn resample_stereo(
    left: Vec<f32>,
    right: Vec<f32>,
    source_sr: u32,
    target_sr: u32,
) -> (Vec<f32>, Vec<f32>) {
    if source_sr == target_sr || target_sr == 0 {
        return (left, right);
    }
    let ratio = source_sr as f64 / target_sr as f64;
    let frames = left.len();
    let out_frames = ((frames as f64 / ratio).ceil() as usize).max(1);
    let resample = |src: &[f32]| -> Vec<f32> {
        (0..out_frames).map(|i| {
            let pos = i as f64 * ratio;
            let idx = pos as usize;
            let frac = (pos - idx as f64) as f32;
            let a = src.get(idx).copied().unwrap_or(0.0);
            let b = src.get(idx + 1).copied().unwrap_or(0.0);
            a + (b - a) * frac
        }).collect()
    };

    (resample(&left), resample(&right))
}

/// Convert seconds to a sample index at `sr` (rounded).
pub fn sec_to_sample(sec: f64, sr: u32) -> usize {
    (sec.max(0.0) * sr as f64).round() as usize
}

/// Duration of a WAV in seconds (frames / sample_rate), without decoding samples.
pub fn wav_duration_sec(path: &Path) -> Result<f64> {
    let reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    let frames = reader.len() as f64 / spec.channels.max(1) as f64;
    Ok(frames / spec.sample_rate.max(1) as f64)
}

/// Compute `buckets` waveform peaks (max-abs magnitude, mono mix, 0.0..=1.0),
/// evenly spaced across the whole file. No resampling — this is for display.
pub fn wav_peaks(path: &Path, buckets: usize) -> Result<Vec<f32>> {
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    let ch = spec.channels.max(1) as usize;

    let raw = read_samples_f32(&mut reader);

    Ok(peak_buckets(raw.len() / ch, buckets, |frame| {
        raw[frame * ch..(frame + 1) * ch].iter().sum::<f32>() / ch as f32
    }))
}

pub(super) fn peak_buckets(frames: usize, buckets: usize, mono: impl Fn(usize) -> f32) -> Vec<f32> {
    let buckets = buckets.max(1);
    let mut out = vec![0.0f32; buckets];
    for (b, peak) in out.iter_mut().enumerate() {
        let lo = b * frames / buckets;
        let hi = ((b + 1) * frames / buckets).max(lo + 1).min(frames);
        for f in lo..hi {
            *peak = peak.max(mono(f).abs());
        }
    }
    out
}

// ── Audio engine ──────────────────────────────────────────────────────────────

/// Saved configuration needed to reopen the output stream automatically if the
/// host audio server (e.g. PipeWire/ALSA) silently stalls without firing cpal's
/// error callback.
#[derive(Clone)]
struct StreamOpenParams {
    sf2_path: std::path::PathBuf,
    sound_font: Arc<SoundFont>,
    vis_buf: Option<Arc<Mutex<crate::dsp::output::OutputHistory>>>,
    track_vis: Option<(Arc<std::sync::atomic::AtomicU8>, Arc<Mutex<crate::dsp::output::OutputHistory>>)>,
    master_meter: Arc<StripMeter>,
    return_meters: [Arc<StripMeter>; 2],
    clap_garbage: crossbeam_channel::Sender<(String, super::clap::ClapProcessor)>,
    clock: Arc<super::scheduling::AudioClock>,
    requested_sample_rate: Option<u32>,
    buffer_frames: Option<u32>,
}

pub struct AudioEngine {
    _output_stream: cpal::Stream,
    producer:       ringbuf::HeapProd<AudioEvent>,
    pub schedule_at: Option<(u64, u64)>,
    pub sample_rate: u32,
    pub device_name: String,
    stream_diag: Arc<StreamDiagnostics>,
    stream_epoch: std::time::Instant,
    last_diag_poll: AudioDiagnostics,
    revision_drop_tainted: bool,
    open_params: StreamOpenParams,
    strip_meters: Vec<Arc<StripMeter>>,
    recovery_specs: Option<Vec<super::mixer::StripSpec>>,
    recovered: bool,
    last_fx_bypass: bool,
    last_tempo: f64,
    last_returns: Option<crate::project::Returns>,
    // Declared last: stream teardown stops the producer before worker shutdown.
    _retirement_lifetime: Arc<()>,
}

fn find_output_device(host: &cpal::Host) -> Result<(cpal::Device, cpal::SupportedStreamConfig)> {
    // Enumerating output_devices probes every ALSA PCM, including optional JACK,
    // OSS and capture-only aliases. Avoid that noise (and startup delay) when
    // the desktop's default output is already usable.
    let mut last_err = String::from("no default output device");
    if let Some(device) = host.default_output_device() {
        match device.default_output_config() {
            Ok(cfg) => return Ok((device, cfg)),
            Err(e) => last_err = format!("default output: {e}"),
        }
    }
    let devices = host.output_devices()
        .map_err(|e| anyhow::anyhow!("{last_err}; cannot enumerate fallback outputs: {e}"))?;
    for device in devices {
        let name = device.name().unwrap_or_default();
        match device.default_output_config() {
            Ok(cfg) => return Ok((device, cfg)),
            Err(e) => last_err = format!("{name}: {e}"),
        }
    }
    anyhow::bail!("no usable audio output device found ({last_err})")
}

/// Identify the output the engine would use, without opening a stream.
pub fn probe_output_device() -> Result<(String, u32, u16)> {
    let (device, config) = find_output_device(&cpal::default_host())?;
    let name = device.name().unwrap_or_else(|_| "unnamed output".into());
    Ok((name, config.sample_rate().0, config.channels()))
}

fn load_soundfont(path: &Path) -> Result<Arc<SoundFont>> {
    super::mixer::load_cached_soundfont(path)
}

/// Parse a SoundFont using the same loader as live playback.
pub fn probe_soundfont(path: &Path) -> Result<()> {
    load_soundfont(path)?;
    Ok(())
}

impl AudioEngine {
    pub fn new(
        sf2_path: &Path,
        vis_buf: Option<Arc<Mutex<crate::dsp::output::OutputHistory>>>,
        track_vis: Option<(Arc<std::sync::atomic::AtomicU8>, Arc<Mutex<crate::dsp::output::OutputHistory>>)>,
        master_meter: Arc<StripMeter>,
        return_meters: [Arc<StripMeter>; 2],
        clap_garbage: crossbeam_channel::Sender<(String, super::clap::ClapProcessor)>,
        clock: Arc<super::scheduling::AudioClock>,
    ) -> Result<Self> {
        Self::new_with_buffer(
            sf2_path, vis_buf, track_vis, master_meter, return_meters,
            clap_garbage, clock, None,
        )
    }

    pub fn new_with_buffer(
        sf2_path: &Path,
        vis_buf: Option<Arc<Mutex<crate::dsp::output::OutputHistory>>>,
        track_vis: Option<(Arc<std::sync::atomic::AtomicU8>, Arc<Mutex<crate::dsp::output::OutputHistory>>)>,
        master_meter: Arc<StripMeter>,
        return_meters: [Arc<StripMeter>; 2],
        clap_garbage: crossbeam_channel::Sender<(String, super::clap::ClapProcessor)>,
        clock: Arc<super::scheduling::AudioClock>,
        buffer_frames: Option<u32>,
    ) -> Result<Self> {
        Self::new_with_config(
            sf2_path, vis_buf, track_vis, master_meter, return_meters,
            clap_garbage, clock, None, buffer_frames,
        )
    }

    /// Open the output stream requesting an explicit `sample_rate` (e.g. 44100 or 48000 Hz)
    /// and/or target callback period `buffer_frames` (scaled for ALSA's multi-period
    /// ring on Linux via `open_with_playback_period`).
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_config(
        sf2_path: &Path,
        vis_buf: Option<Arc<Mutex<crate::dsp::output::OutputHistory>>>,
        track_vis: Option<(Arc<std::sync::atomic::AtomicU8>, Arc<Mutex<crate::dsp::output::OutputHistory>>)>,
        master_meter: Arc<StripMeter>,
        return_meters: [Arc<StripMeter>; 2],
        clap_garbage: crossbeam_channel::Sender<(String, super::clap::ClapProcessor)>,
        clock: Arc<super::scheduling::AudioClock>,
        requested_sample_rate: Option<u32>,
        buffer_frames: Option<u32>,
    ) -> Result<Self> {
        let sound_font = load_soundfont(sf2_path)?;
        let open_params = StreamOpenParams {
            sf2_path: sf2_path.to_path_buf(),
            sound_font,
            vis_buf,
            track_vis,
            master_meter,
            return_meters,
            clap_garbage,
            clock,
            requested_sample_rate,
            buffer_frames,
        };
        let stream_diag = Arc::new(StreamDiagnostics::default());
        Self::open_from_params(open_params, stream_diag)
    }

    fn open_from_params(
        open_params: StreamOpenParams,
        stream_diag: Arc<StreamDiagnostics>,
    ) -> Result<Self> {
        let host = cpal::default_host();
        let (device, config) = find_output_device(&host)?;
        let mut config: cpal::StreamConfig = config.into();
        if let Some(sr) = open_params.requested_sample_rate {
            config.sample_rate = cpal::SampleRate(sr);
        }
        super::monitor::open_with_playback_period("playback", open_params.buffer_frames, |size| {
            let mut stream_config = config.clone();
            stream_config.buffer_size = size;
            Self::start_stream(&device, &stream_config, &open_params, Arc::clone(&stream_diag))
        })
    }

    fn start_stream(
        device: &cpal::Device,
        stream_config: &cpal::StreamConfig,
        open_params: &StreamOpenParams,
        stream_diag: Arc<StreamDiagnostics>,
    ) -> Result<Self> {
        let sound_font = &open_params.sound_font;
        let vis_buf = open_params.vis_buf.clone();
        let track_vis = open_params.track_vis.clone();
        let master_meter = Arc::clone(&open_params.master_meter);
        let return_meters = open_params.return_meters.clone();
        let clap_garbage = open_params.clap_garbage.clone();
        let clock = Arc::clone(&open_params.clock);
        let sample_rate = stream_config.sample_rate.0;

        // ── Utility synth (metronome/previews) on the main soundfont ─────
        let settings   = SynthesizerSettings::new(sample_rate as i32);
        let utility    = Synthesizer::new(sound_font, &settings)?;

        // ── The mixer: all strips render through it ───────────────────────
        let mut mixer = Mixer::new(sample_rate, Some(utility), master_meter, return_meters);
        if let Some((target, buf)) = track_vis {
            mixer.set_vis_tap(target, buf);
        }

        // ── Ring buffer ───────────────────────────────────────────────────
        let rb = HeapRb::<AudioEvent>::new(4096);
        let (producer, mut consumer) = rb.split();
        // Resource swaps enqueue old buffers/strips for destruction on a worker.
        // If this bounded queue is full, defer event processing to the next block.
        let (mut retire_tx, mut retire_rx) = HeapRb::<AudioEvent>::new(4096).split();
        let retirement_lifetime = Arc::new(());
        let lifetime = Arc::downgrade(&retirement_lifetime);

        // ── Render buffers ────────────────────────────────────────────────
        let max_frames = 8192usize;
        let mut left_buf  = vec![0f32; max_frames];
        let mut right_buf = vec![0f32; max_frames];

        // ── Output stream ─────────────────────────────────────────────────
        let channels = stream_config.channels as usize;
        let vis_write = vis_buf;
        let callback_clock = Arc::clone(&clock);

        let mut scheduled = super::scheduling::EventQueue::new(4096);
        // A reopened stream continues the shared clock. Restarting at 0 would leave
        // the sequencer waiting for the clock to catch up with its next event.
        let mut device_frame = clock.frame.load(std::sync::atomic::Ordering::Acquire);
        let stream_epoch = std::time::Instant::now();
        let cb_diag = Arc::clone(&stream_diag);
        let err_diag = Arc::clone(&stream_diag);
        let mut priority_boosted = false;
        let output_stream = device.build_output_stream(
            stream_config,
            move |data: &mut [f32], _| {
                if !priority_boosted {
                    priority_boosted = true;
                    boost_audio_thread_priority();
                }
                let started = std::time::Instant::now();
                cb_diag.record_heartbeat_us(stream_epoch.elapsed().as_micros().min(u64::MAX as u128) as u64);
                mixer.flush_deferred_clap(&clap_garbage);
                for _ in 0..1024 {
                    if retire_tx.vacant_len() < 2 || !mixer.has_clap_retire_capacity() { break; }
                    let Some(ev) = consumer.try_pop() else { break; };
                    if let AudioEvent::Scheduled(event) = ev {
                        if let Err(mut event) = scheduled.push(event) {
                            DROPPED_AUDIO_EVENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            cb_diag.dropped_events.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if super::scheduling::is_release_audio_event(&event.event) {
                                let payload = std::mem::replace(&mut event.event, AudioEvent::Panic);
                                apply_callback_event(payload, &mut mixer, &mut retire_tx, &clap_garbage);
                            }
                            let _ = retire_tx.try_push(AudioEvent::Scheduled(event));
                        }
                    } else {
                        apply_callback_event(ev, &mut mixer, &mut retire_tx, &clap_garbage);
                    }
                }

                let total = data.len() / channels;
                callback_clock.quantum.store(total as u32, std::sync::atomic::Ordering::Relaxed);
                let generation = callback_clock.generation.load(std::sync::atomic::Ordering::Acquire);
                // Render oversized device buffers in `max_frames` chunks so the
                // mixer stays in step with the device clock (no silent tail).
                let mut done = 0;
                let late_before = LATE_AUDIO_EVENTS.load(std::sync::atomic::Ordering::Relaxed);
                while done < total {
                    let frames = (total - done).min(max_frames);
                    render_scheduled_block(&mut mixer, &mut scheduled, device_frame + done as u64, generation,
                        &mut left_buf[..frames], &mut right_buf[..frames],
                        &mut retire_tx, &clap_garbage);
                    let out = &mut data[done * channels..(done + frames) * channels];
                    for (i, frame) in out.chunks_mut(channels).enumerate() {
                        for (ch, sample) in frame.iter_mut().enumerate() {
                            *sample = if ch == 0 { left_buf[i] } else if ch == 1 { right_buf[i] } else { 0.0 };
                        }
                    }
                    if let Some(Ok(mut history)) = vis_write.as_ref().map(|history| history.try_lock()) {
                        history.push(&left_buf[..frames], (channels > 1).then_some(&right_buf[..frames]));
                    }
                    done += frames;
                }
                let late_delta = LATE_AUDIO_EVENTS
                    .load(std::sync::atomic::Ordering::Relaxed)
                    .saturating_sub(late_before);
                if late_delta > 0 {
                    cb_diag.late_events.fetch_add(late_delta, std::sync::atomic::Ordering::Relaxed);
                }
                mixer.flush_deferred_clap(&clap_garbage);
                device_frame += total as u64;
                callback_clock.frame.store(device_frame, std::sync::atomic::Ordering::Release);

                let elapsed = started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
                CALLBACK_MAX_NS.fetch_max(elapsed, std::sync::atomic::Ordering::Relaxed);
                cb_diag.record_callback_ns(elapsed);
                if elapsed > total as u64 * 1_000_000_000 / sample_rate as u64 {
                    CALLBACK_OVERRUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    cb_diag.callback_overruns.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            },
            move |err| {
                AUDIO_STREAM_ERRORS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                err_diag.stream_errors.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                eprintln!("audio stream error: {err}");
            },
            None,
        )?;
        output_stream.play()?;
        std::thread::spawn(move || {
            while lifetime.strong_count() > 0 || !retire_rx.is_empty() {
                while let Some(retired) = retire_rx.try_pop() { drop(retired); }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        });
        clock.sample_rate.store(sample_rate, std::sync::atomic::Ordering::Release);

        let device_name = device.name().unwrap_or_else(|_| "unnamed output".into());
        Ok(AudioEngine {
            _output_stream: output_stream,
            _retirement_lifetime: retirement_lifetime,
            producer,
            schedule_at: None,
            sample_rate,
            device_name,
            stream_diag,
            stream_epoch,
            last_diag_poll: AudioDiagnostics::default(),
            revision_drop_tainted: false,
            open_params: open_params.clone(),
            strip_meters: Vec::new(),
            recovery_specs: None,
            recovered: false,
            last_fx_bypass: false,
            last_tempo: 120.0,
            last_returns: None,
        })
    }

    /// Store strip specs so automatic silent-stall recovery can rebuild strips
    /// seamlessly onto the reopened stream while reusing the same meter handles.
    pub fn set_recovery_specs(&mut self, specs: Vec<super::mixer::StripSpec>) {
        self.recovery_specs = Some(specs);
    }

    /// Returns `true` when the output stream has previously run callbacks and
    /// has gone silent for longer than `threshold` (silent ALSA/PipeWire stall).
    pub fn is_stream_stalled(&self, threshold: std::time::Duration) -> bool {
        let now_us = self.stream_epoch.elapsed().as_micros().min(u64::MAX as u128) as u64;
        let thr_us = threshold.as_micros().min(u64::MAX as u128) as u64;
        self.stream_diag.is_stalled(now_us, thr_us)
    }

    /// True once after a recovery. The new mixer has its strips back, but the
    /// caller owns the audio clips and CLAP plugins and must send them again.
    pub fn take_recovered(&mut self) -> bool {
        std::mem::take(&mut self.recovered)
    }

    fn clear_tracked_strip_keys(&self) {
        for m in &self.strip_meters {
            m.set_keys([0; 2]);
        }
    }

    /// Watchdog recovery: if the output stream silently stalled (no callbacks
    /// for `> threshold`), clear stuck key latches, reopen the cpal output
    /// stream with the same diagnostics & config, and restore strips/tempo/returns.
    /// Returns `Ok(true)` if a recovery occurred, `Ok(false)` if stream was healthy.
    pub fn recover_if_stalled(&mut self, threshold: std::time::Duration) -> Result<bool> {
        if !self.is_stream_stalled(threshold) {
            return Ok(false);
        }
        AUDIO_STREAM_STALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.stream_diag
            .stream_stalls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.clear_tracked_strip_keys();

        let reopened = Self::open_from_params(self.open_params.clone(), Arc::clone(&self.stream_diag))?;
        self._output_stream = reopened._output_stream;
        self._retirement_lifetime = reopened._retirement_lifetime;
        self.producer = reopened.producer;
        self.sample_rate = reopened.sample_rate;
        self.device_name = reopened.device_name;
        self.stream_epoch = reopened.stream_epoch;
        self.revision_drop_tainted = false;
        self.stream_diag.record_heartbeat_us(0);

        // Rebuild and restore strips, reusing existing StripMeter handles so UI/host stay wired.
        if let Some(specs) = self.recovery_specs.clone() {
            let (mut strips, _) = super::mixer::build_strips(
                &specs,
                &self.open_params.sf2_path,
                self.sample_rate,
            );
            for (st, prev_meter) in strips.iter_mut().zip(self.strip_meters.iter()) {
                st.meter = Arc::clone(prev_meter);
                st.meter.set_keys([0; 2]);
            }
            let _ = enqueue_with_reserve(
                &mut self.producer,
                AudioEvent::SetStrips { strips },
                RING_CRITICAL_RESERVE,
                Some(&self.stream_diag.dropped_events),
            );
        }
        let _ = enqueue_with_reserve(
            &mut self.producer,
            AudioEvent::SetTempo { bpm: self.last_tempo },
            RING_CRITICAL_RESERVE,
            Some(&self.stream_diag.dropped_events),
        );
        if let Some(returns) = self.last_returns.clone() {
            let _ = enqueue_with_reserve(
                &mut self.producer,
                AudioEvent::SetReturns { returns },
                RING_CRITICAL_RESERVE,
                Some(&self.stream_diag.dropped_events),
            );
        }

        let _ = enqueue_with_reserve(
            &mut self.producer,
            AudioEvent::SetFxBypass { bypassed: self.last_fx_bypass },
            RING_CRITICAL_RESERVE,
            Some(&self.stream_diag.dropped_events),
        );
        self.recovered = true;
        AUDIO_STREAM_RECOVERIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.stream_diag
            .stream_recoveries
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(true)
    }

    pub fn callback_latency_report(&self) -> CallbackLatencyReport {
        self.stream_diag.latency_report()
    }

    pub fn stream_diagnostics(&self) -> AudioDiagnostics {
        self.stream_diag.snapshot()
    }

    /// Return `(lifetime, recent_delta)` for this stream independently of global totals.
    pub fn poll_stream_diagnostics(&mut self) -> (AudioDiagnostics, AudioDiagnostics) {
        let lifetime = self.stream_diag.snapshot();
        let recent = lifetime.delta_since(&self.last_diag_poll);
        self.last_diag_poll = lifetime.clone();
        (lifetime, recent)
    }

    pub fn send(&mut self, event: AudioEvent) {
        const AUTO_STALL_THRESHOLD: std::time::Duration = std::time::Duration::from_millis(500);
        if matches!(event, AudioEvent::Applied { .. }) && self.revision_drop_tainted {
            // Never acknowledge a partially delivered revision.
            self.revision_drop_tainted = false;
            SUPPRESSED_PARTIAL_ACKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.stream_diag
                .suppressed_partial_acks
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        let is_panic = matches!(event, AudioEvent::Panic);
        match &event {
            AudioEvent::SetStrips { strips } => {
                self.strip_meters = strips.iter().map(|s| Arc::clone(&s.meter)).collect();
            }
            AudioEvent::SetTempo { bpm } => {
                self.last_tempo = *bpm;
            }
            AudioEvent::SetReturns { returns } => {
                self.last_returns = Some(returns.clone());
            }
            AudioEvent::SetFxBypass { bypassed } => {
                self.last_fx_bypass = *bypassed;
            }
            other => {
                if let Some(specs) = &mut self.recovery_specs {
                    keep_recovery_specs_current(specs, other);
                }
            }
        }

        // Silent-stall protection: if the host audio stream stopped firing callbacks
        // while the ring is backing up (or on Panic), recover the stream immediately
        // instead of overflowing the ring or leaving stuck keys behind!
        if (self.producer.vacant_len() <= RING_CRITICAL_RESERVE * 2 || is_panic)
            && self.is_stream_stalled(AUTO_STALL_THRESHOLD)
        {
            self.clear_tracked_strip_keys();
            let _ = self.recover_if_stalled(AUTO_STALL_THRESHOLD);
        }

        let event = match event {
            AudioEvent::SetAudioClips { clips } => AudioEvent::PreparedAudioClips { clips: clips.into_iter().map(|(id, l, r)| (id, (l, r))).collect() },
            other => other,
        };
        let event = if let Some((frame, generation)) = self.schedule_at {
            AudioEvent::Scheduled(Box::new(super::scheduling::ScheduledEvent { frame, generation, event }))
        } else { event };
        let ok = enqueue_with_reserve(
            &mut self.producer,
            event,
            RING_CRITICAL_RESERVE,
            Some(&self.stream_diag.dropped_events),
        );
        if !ok {
            self.revision_drop_tainted = true;
        } else if is_panic {
            self.revision_drop_tainted = false;
        }
    }
}

/// Mix edits reach the strips directly, without a rebuild. Track them so a
/// reopened device does not go back to the levels of the last rebuild.
fn keep_recovery_specs_current(specs: &mut [super::mixer::StripSpec], event: &AudioEvent) {
    let strip = match event {
        AudioEvent::SetStripGain { strip, .. }
        | AudioEvent::SetStripPan { strip, .. }
        | AudioEvent::SetStripMute { strip, .. }
        | AudioEvent::SetStripEffects { strip, .. } => usize::from(*strip),
        _ => return,
    };
    let Some(spec) = specs.get_mut(strip) else { return };
    match event {
        AudioEvent::SetStripGain { gain, .. } => spec.gain = *gain,
        AudioEvent::SetStripPan { pan, .. } => spec.pan = *pan,
        AudioEvent::SetStripMute { muted, .. } => spec.muted = *muted,
        AudioEvent::SetStripEffects { effects, .. } => spec.effects = effects.clone(),
        _ => {}
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    #[test]
    fn recovery_keeps_mix_edits_made_after_the_strips_were_built() {
        use super::*;
        let mut specs = crate::audio::mixer::StripSpec::from_project(&crate::project::Project::default_project());
        for event in [
            AudioEvent::SetStripGain { strip: 1, gain: 0.25 },
            AudioEvent::SetStripPan { strip: 1, pan: -0.5 },
            AudioEvent::SetStripMute { strip: 1, muted: true },
            AudioEvent::SetStripGain { strip: 200, gain: 0.1 },
        ] {
            keep_recovery_specs_current(&mut specs, &event);
        }
        assert_eq!((specs[1].gain, specs[1].pan, specs[1].muted), (0.25, -0.5, true));
        assert!(!specs[0].muted);
    }

    #[test]
    fn queue_saturation_is_measured() {
        use super::*;
        let (mut producer, mut consumer) = HeapRb::new(1).split();
        // Other overload tests also exercise the global diagnostics counter.
        let dropped = std::sync::atomic::AtomicU64::new(0);
        assert!(enqueue(&mut producer, AudioEvent::Panic));
        assert!(!enqueue_with_reserve(&mut producer, AudioEvent::Panic, 0, Some(&dropped)));
        assert_eq!(dropped.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(consumer.try_pop().is_some());
        assert!(enqueue(&mut producer, AudioEvent::Panic));
    }

    #[test]
    fn stream_stall_watchdog_and_latency_histogram_behave_deterministically() {
        use super::*;
        let diag = StreamDiagnostics::default();
        // Before any callback fires, stream is NOT considered stalled.
        assert!(!diag.is_stalled(2_000_000, 500_000));

        // After callbacks run and heartbeat updates, within threshold is healthy; past threshold is stalled.
        diag.record_callback_ns(55_000);
        diag.record_callback_ns(85_000);
        diag.record_callback_ns(195_000);
        diag.record_heartbeat_us(1_000_000);
        assert!(!diag.is_stalled(1_300_000, 500_000));
        assert!(diag.is_stalled(1_600_000, 500_000));

        let rep = diag.latency_report();
        assert_eq!(rep.count, 3);
        assert_eq!(rep.max_us, 195);
        assert!(rep.p50_us >= 60 && rep.p99_us <= 210);

        // Linux ALSA period sizing maps 256f target period to >=1024f device buffer so ALSA's 4-period split yields ~256f callbacks.
        let buf_256 = super::super::monitor::playback_buffer_for_period(256);
        let buf_1024 = super::super::monitor::playback_buffer_for_period(1024);
        assert!(buf_256 >= 256);
        assert!(buf_1024 >= 1024);
        #[cfg(target_os = "linux")]
        {
            assert_eq!(buf_256, 1024);
            assert_eq!(buf_1024, 4096);
        }
    }

    use super::*;

    #[test]
    fn int_wavs_scale_by_bit_depth_and_truncation_stops() {
        let dir = std::env::temp_dir();
        for bits in [8u16, 16, 24, 32] {
            let path = dir.join(format!("daw_bits_{}_{bits}.wav", std::process::id()));
            let spec = hound::WavSpec {
                channels: 1, sample_rate: 44100,
                bits_per_sample: bits, sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::create(&path, spec).unwrap();
            let half = 1i64 << (bits - 2); // 0.5 full scale
            for _ in 0..16 { w.write_sample(half as i32).unwrap(); }
            w.finalize().unwrap();
            let (l, _) = load_wav_stereo(&path, 44100).unwrap();
            assert!((l[0] - 0.5).abs() < 1e-3, "{bits}-bit half scale → 0.5, got {}", l[0]);
            std::fs::remove_file(&path).ok();
        }
        // A header claiming far more data than the file holds decodes only
        // what is present instead of zero-filling the claimed length.
        let path = dir.join(format!("daw_trunc_{}.wav", std::process::id()));
        write_test_wav(&path, 44100, 1000, 0.25);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.truncate(44 + 400); // keep 100 f32 frames of the 1000 declared
        std::fs::write(&path, &bytes).unwrap();
        if let Ok((l, _)) = load_wav_stereo(&path, 44100) {
            assert!(l.len() <= 100, "decoded {} frames from a truncated file", l.len());
        }
        std::fs::remove_file(&path).ok();
    }

    fn write_test_wav(path: &std::path::Path, sr: u32, frames: usize, amp: f32) {
        let spec = hound::WavSpec {
            channels: 1, sample_rate: sr,
            bits_per_sample: 32, sample_format: hound::SampleFormat::Float,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for _ in 0..frames { w.write_sample(amp).unwrap(); }
        w.finalize().unwrap();
    }

    #[test]
    fn wav_duration_and_peaks() {
        let dir = std::env::temp_dir();
        let p = dir.join("daw_core_peaks_test.wav");
        write_test_wav(&p, 1000, 1000, 0.5); // 1000 frames @ 1000 Hz = 1.0s, const 0.5

        let dur = wav_duration_sec(&p).unwrap();
        assert!((dur - 1.0).abs() < 1e-6, "duration {dur}");

        let peaks = wav_peaks(&p, 10).unwrap();
        assert_eq!(peaks.len(), 10);
        for v in &peaks { assert!((v - 0.5).abs() < 1e-3, "peak {v}"); }

        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn sec_to_sample_rounds() {
        assert_eq!(sec_to_sample(1.0, 44100), 44100);
        assert_eq!(sec_to_sample(0.0, 48000), 0);
        assert_eq!(sec_to_sample(0.5, 44100), 22050);
    }

    #[test]
    #[ignore]
    fn smoke_plays_note() {
        // Per-strip routing: build one melodic strip, then play through it.
        let sf2 = Path::new("../../assets/GeneralUser.sf2");
        let master = Arc::new(StripMeter::new());
        let mut engine = AudioEngine::new(
            sf2, None, None, Arc::clone(&master),
            [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())],
            crossbeam_channel::unbounded().0,
            Arc::new(super::super::scheduling::AudioClock::default()),
        )
        .expect("audio engine init failed");
        let spec = super::super::mixer::StripSpec {
            audio_track: None,
            kind: super::super::mixer::StripKind::Melodic { font: None, bank: 0, preset: 0 },
            gain: 1.0, pan: 0.0, muted: false,
            effects: crate::project::EffectChain::default(),
            clap_instrument: None,
            clap_fx: Vec::new(),
            tuning_cents: 0.0,
            pitch_bend_range_semitones: 2,
            clip_voice_capacity: super::super::mixer::DEFAULT_CLIP_VOICE_CAPACITY,
            is_frozen: false,
            sidechain_source: None,
            is_sidechain_source: false,
        };
        let (strips, _meters) = super::super::mixer::build_strips(&[spec], sf2, engine.sample_rate);
        engine.send(AudioEvent::SetStrips { strips });
        engine.send(AudioEvent::NoteOn { strip: 0, pitch: 60, velocity: 100 });
        std::thread::sleep(std::time::Duration::from_secs(1));
        engine.send(AudioEvent::NoteOff { strip: 0, pitch: 60 });
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(master.read().0 >= 0.0);
    }
}

#[doc(hidden)]
pub fn apply_callback_event(
    ev: AudioEvent, mixer: &mut Mixer, retire_tx: &mut ringbuf::HeapProd<AudioEvent>,
    clap_garbage: &crossbeam_channel::Sender<(String, super::clap::ClapProcessor)>,
) {
                    match ev {
                        AudioEvent::SetStrips { strips } => {
                            let old = std::mem::replace(&mut mixer.strips, strips);
                            let _ = retire_tx.try_push(AudioEvent::SetStrips { strips: old });
                        }
                        AudioEvent::PreparedAudioClips { clips } => {
                            let old = std::mem::replace(&mut mixer.audio_clips, clips);
                            let _ = retire_tx.try_push(AudioEvent::PreparedAudioClips { clips: old });
                        }
                        AudioEvent::SetTrackMonitor { track_id, input } => {
                            if let Some((track_id, input)) = mixer.track_monitor.replace((track_id, input)) {
                                let _ = retire_tx.try_push(AudioEvent::SetTrackMonitor { track_id, input });
                            }
                        }
                        // Retire a CLAP processor: extract it and return it to the
                        // relay over the bounded channel (deferring in strict FIFO
                        // order when full, never dropping ownership on RT).
                        AudioEvent::RemoveClapInstance { uid } => {
                            if let Some(p) = mixer.remove_clap(&uid) {
                                mixer.retire_clap_processor(uid, p, clap_garbage);
                            }
                        }
                        AudioEvent::AddClapInstance { uid, processor } => {
                            if let Some(old) = mixer.clap.insert(uid.clone(), processor) {
                                mixer.retire_clap_processor(uid, old, clap_garbage);
                            }
                        }
                        // Relay-thread events never reach the callback.
                        AudioEvent::LoadStrips { .. }
                        | AudioEvent::LoadAudioClips { .. } => {}
                        // Everything else is mixer routing.
                        other => mixer.handle_event(other),
                    }
                    mixer.flush_retired_clips(retire_tx);
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn render_scheduled_block(
    mixer: &mut Mixer, scheduled: &mut super::scheduling::EventQueue,
    device_frame: u64, generation: u64, left_buf: &mut [f32], right_buf: &mut [f32],
    retire_tx: &mut ringbuf::HeapProd<AudioEvent>,
    clap_garbage: &crossbeam_channel::Sender<(String, super::clap::ClapProcessor)>,
) {
    let frames = left_buf.len();
                let end_frame = device_frame + frames as u64;
                let mut cursor = device_frame;
                let mut dispatched = 0;
                while cursor < end_frame {
                    while dispatched < 1024 && retire_tx.vacant_len() >= 2 {
                        let Some(mut event) = scheduled.pop_due(cursor) else { break; };
                        if !event.cancelled(generation) {
                            if event.frame < cursor { LATE_AUDIO_EVENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
                            let payload = std::mem::replace(&mut event.event, AudioEvent::Panic);
                            apply_callback_event(payload, mixer, retire_tx, clap_garbage);
                        }
                        // Deallocate the scheduling envelope (and cancelled payloads) off-thread.
                        let _ = retire_tx.try_push(AudioEvent::Scheduled(event));
                        dispatched += 1;
                    }
                    let next = if dispatched == 1024 || retire_tx.vacant_len() < 2 {
                        end_frame
                    } else { scheduled.next_frame().unwrap_or(end_frame).min(end_frame) };
                    let a = (cursor - device_frame) as usize;
                    let b = (next - device_frame) as usize;
                    mixer.render_block(&mut left_buf[a..b], &mut right_buf[a..b]);
                    mixer.flush_retired_clips(retire_tx);
                    cursor = next;
                }

}

#[cfg(test)]
mod scheduled_playback_tests {
    use super::*;
    use crate::audio::{mixer::Strip, scheduling::{EventQueue, ScheduledEvent}};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn mixer() -> Mixer {
        let mut mixer = Mixer::new(44100, None, Arc::new(StripMeter::new()),
            [Arc::new(StripMeter::new()), Arc::new(StripMeter::new())]);
        let mut strip = Strip::new(44100);
        let mut pulse = vec![0.; 512]; pulse[0] = 0.25;
        let pulse = Arc::new(pulse);
        strip.pads.insert(36, super::super::mixer::SamplerPadAudio::new(pulse.clone(), pulse, 1.));
        mixer.strips.push(strip);
        mixer
    }
    fn event(frame: u64, generation: u64) -> Box<ScheduledEvent> {
        Box::new(ScheduledEvent { frame, generation,
            event: AudioEvent::TriggerSample { strip: 0, pitch: 36, gain: 1. } })
    }
    #[test]
    fn callback_scheduling_preserves_hits_for_different_buffer_sizes() {
        for size in [128, 257, 1024] {
            let mut mixer = mixer();
            let mut queue = EventQueue::new(16);
            for frame in [184, 368, 1286] { queue.push(event(frame, 0)).unwrap(); }
            let (mut retire, mut retired) = HeapRb::new(64).split();
            let (garbage, _) = crossbeam_channel::unbounded();
            let mut output = Vec::new(); let mut pos = 0;
            while pos < 2048 {
                let frames = size.min(2048 - pos);
                let (mut l, mut r) = (vec![0.; frames], vec![0.; frames]);
                render_scheduled_block(&mut mixer, &mut queue, pos as u64, 0,
                    &mut l, &mut r, &mut retire, &garbage);
                output.extend(l); pos += frames;
                while retired.try_pop().is_some() {}
            }
            let onsets: Vec<_> = output.iter().enumerate().filter(|(_, s)| s.abs() > 0.00001).map(|(i, _)| i).collect();
            assert_eq!(onsets, [184, 368, 1286], "callback size {size}");
        }
    }
    #[test]
    fn seek_cancels_old_notes_but_keeps_revision_ack_at_its_frame() {
        let mut mixer = mixer(); let mut queue = EventQueue::new(8);
        queue.push(event(100, 0)).unwrap(); queue.push(event(368, 1)).unwrap();
        let ack = Arc::new(AtomicU64::new(0));
        queue.push(Box::new(ScheduledEvent { frame: 184, generation: 0,
            event: AudioEvent::Applied { revision: 7, ack: ack.clone() } })).unwrap();
        let (mut retire, _retired) = HeapRb::new(64).split();
        let (garbage, _) = crossbeam_channel::unbounded();
        let (mut l, mut r) = (vec![0.; 184], vec![0.; 184]);
        render_scheduled_block(&mut mixer, &mut queue, 0, 1, &mut l, &mut r, &mut retire, &garbage);
        assert!(l.iter().all(|s| *s == 0.)); assert_eq!(ack.load(Ordering::Acquire), 0);
        let (mut l, mut r) = (vec![0.; 256], vec![0.; 256]);
        render_scheduled_block(&mut mixer, &mut queue, 184, 1, &mut l, &mut r, &mut retire, &garbage);
        assert_eq!(ack.load(Ordering::Acquire), 7);
        assert!(l[..184].iter().all(|s| *s == 0.)); assert!(l[184] > 0.);
    }
    #[test]
    fn callback_event_budget_defers_overload_and_counts_lateness() {
        let mut mixer = mixer(); let mut queue = EventQueue::new(1025);
        for _ in 0..1025 {
            queue.push(Box::new(ScheduledEvent { frame: 0, generation: 0,
                event: AudioEvent::RawCC { strip: 0, cc: 1, value: 0 } })).unwrap();
        }
        assert!(queue.push(event(1, 0)).is_err());
        let (mut retire, _retired) = HeapRb::new(4096).split();
        let (garbage, _) = crossbeam_channel::unbounded();
        let (mut l, mut r) = ([0.; 64], [0.; 64]);
        render_scheduled_block(&mut mixer, &mut queue, 0, 0, &mut l, &mut r, &mut retire, &garbage);
        assert_eq!(queue.next_frame(), Some(0));
        let before = LATE_AUDIO_EVENTS.load(Ordering::Relaxed);
        render_scheduled_block(&mut mixer, &mut queue, 64, 0, &mut l, &mut r, &mut retire, &garbage);
        assert!(LATE_AUDIO_EVENTS.load(Ordering::Relaxed) > before); assert_eq!(queue.next_frame(), None);
    }

    #[test]
    fn overload_preserves_releases_and_seek_discards_stale_sustain_and_pitch_bend() {
        // 1. Producer ring critical reserve: saturate normal slots with NoteOn,
        //    then verify NoteOff, pedal-up (CC64=0), Panic, and Applied still fit.
        let (mut prod, mut cons) = HeapRb::<AudioEvent>::new(12).split();
        let reserve = 4usize;
        for i in 0..8 {
            assert!(enqueue_with_reserve(
                &mut prod,
                AudioEvent::NoteOn { strip: 0, pitch: 60 + i, velocity: 100 },
                reserve,
                None,
            ));
        }
        // Non-critical NoteOn is now throttled to protect the 4-slot critical reserve.
        assert!(!enqueue_with_reserve(
            &mut prod,
            AudioEvent::NoteOn { strip: 0, pitch: 70, velocity: 100 },
            reserve,
            None,
        ));
        // Critical releases/controls still succeed without blocking.
        assert!(enqueue_with_reserve(&mut prod, AudioEvent::NoteOff { strip: 0, pitch: 60 }, reserve, None));
        assert!(enqueue_with_reserve(&mut prod, AudioEvent::RawCC { strip: 0, cc: 64, value: 0 }, reserve, None));
        assert!(enqueue_with_reserve(&mut prod, AudioEvent::Panic, reserve, None));
        let ack = Arc::new(AtomicU64::new(0));
        assert!(enqueue_with_reserve(
            &mut prod,
            AudioEvent::Applied { revision: 5, ack: Arc::clone(&ack) },
            reserve,
            None,
        ));
        while cons.try_pop().is_some() {}

        // 2. Scheduling heap critical reserve: fill normal capacity (16), reject 17th
        //    non-critical NoteOn, accept NoteOff + pedal-up + Panic in reserved slots.
        let mut queue = EventQueue::new(16);
        for f in 0..16u64 {
            queue
                .push(Box::new(ScheduledEvent {
                    frame: f,
                    generation: 1,
                    event: AudioEvent::NoteOn { strip: 0, pitch: 60, velocity: 100 },
                }))
                .unwrap();
        }
        assert!(queue
            .push(Box::new(ScheduledEvent {
                frame: 16,
                generation: 1,
                event: AudioEvent::NoteOn { strip: 0, pitch: 61, velocity: 100 },
            }))
            .is_err());
        assert!(queue
            .push(Box::new(ScheduledEvent {
                frame: 16,
                generation: 1,
                event: AudioEvent::NoteOff { strip: 0, pitch: 60 },
            }))
            .is_ok());
        assert!(queue
            .push(Box::new(ScheduledEvent {
                frame: 17,
                generation: 1,
                event: AudioEvent::RawCC { strip: 0, cc: 64, value: 0 },
            }))
            .is_ok());

        // 3. Seek right before scheduled sustain-on (CC64=127) and pitch bend:
        //    stale performance controls are discarded while project controls survive!
        let stale_sustain = ScheduledEvent {
            frame: 100,
            generation: 1,
            event: AudioEvent::RawCC { strip: 0, cc: 64, value: 127 },
        };
        let stale_bend = ScheduledEvent {
            frame: 101,
            generation: 1,
            event: AudioEvent::PitchBend { strip: 0, lsb: 0, msb: 127 },
        };
        let project_gain = ScheduledEvent {
            frame: 102,
            generation: 1,
            event: AudioEvent::SetStripGain { strip: 0, gain: 0.42 },
        };
        assert!(stale_sustain.cancelled(2), "stale sustain-on must be cancelled on seek");
        assert!(stale_bend.cancelled(2), "stale pitch bend must be cancelled on seek");
        assert!(!project_gain.cancelled(2), "project gain control must survive seek");

        // 4. Per-stream diagnostics separate recent deltas from lifetime totals.
        let sdiag = StreamDiagnostics::default();
        sdiag.dropped_events.fetch_add(3, Ordering::Relaxed);
        let first = sdiag.snapshot();
        sdiag.dropped_events.fetch_add(2, Ordering::Relaxed);
        let second = sdiag.snapshot();
        let delta = second.delta_since(&first);
        assert_eq!(second.dropped_events, 5);
        assert_eq!(delta.dropped_events, 2);
    }
}
