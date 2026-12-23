pub mod dsp;
pub mod project;
pub mod undo;
pub use project::EffectChain;
pub mod generative;
pub mod composition;
pub mod mini_notation;
pub mod audition;
pub mod audio {
    pub mod amp;
    pub mod balance;
    pub mod clap;
    pub mod engine;
    pub mod export;
    pub mod flow;
    pub mod input;
    pub mod mixer;
    pub mod monitor;
    pub mod nam;
    pub mod track_monitor;
    pub mod live_plugin;
    pub mod pedals;

    pub mod mp3;
    mod sample_file;
    pub mod scheduling;
    pub mod sfz;
    pub mod take_switch;
    pub mod transcribe;
    pub(crate) mod spatial;
    pub use engine::{AudioEngine, load_wav_stereo, wav_peaks, wav_duration_sec, sec_to_sample};
    pub use sample_file::{ClipBufferMap, load_sample_stereo, sample_duration_sec, sample_waveform};
    pub use balance::{auto_balance, compute_balance, BalanceResult};
    pub use export::{export_mp3, export_wav, render_project_samples, ExportFormat};
    pub use mixer::{AudioEvent, Freeverb, Mixer, PingPongDelay, ReturnBus, ReturnFx, Strip, StripKind, StripMeter, StripSpec, MAX_STRIPS, STRIP_UTILITY};
}
pub mod sequencer {
    pub mod engine;
    pub mod record;
    pub use engine::{Sequencer, SequencerCommand, TICKS_PER_BAR, TICKS_PER_BEAT};
    pub use record::{
        commit_take_to_project, is_expression_cc, raw_bend_to_cents, MidiRecorder, RecordedTake,
        VolumeAutomationRecorder,
    };
}

pub mod session;

pub mod render_control;

pub mod musical_time;

pub mod jam;
