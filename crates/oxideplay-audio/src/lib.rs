//! OxidePlay Stage 4 audio subsystem: WASAPI loopback capture, resampling, Opus codec, jitter buffer, and playback.

pub mod capture;
pub mod jitter;
pub mod opus_codec;
pub mod playback;
pub mod resampler;

pub use capture::WasapiLoopbackCapturer;
pub use jitter::{AudioJitterBuffer, JitterConfig, JitterPop, JitterStats};
pub use opus_codec::{generate_sine_frame, OpusAudioDecoder, OpusAudioEncoder};
pub use playback::{AudioPlayerHandle, PlaybackDeviceInfo};
pub use resampler::{mix_to_stereo_frame, OutputResampler, StereoResampler};

use oxideplay_proto::ProtoError;
use thiserror::Error;

/// Errors produced by audio capture, resampling, Opus coding, jitter buffering, or playback.
#[derive(Debug, Error)]
pub enum AudioError {
    #[error("no default audio output device available")]
    NoOutputDevice,
    #[error("failed querying audio device config: {0}")]
    DeviceConfig(String),
    #[error("failed building audio stream: {0}")]
    StreamBuild(String),
    #[error("failed starting audio stream: {0}")]
    StreamPlay(String),
    #[error("Opus codec error: {0}")]
    Codec(String),
    #[error("invalid audio configuration: {0}")]
    InvalidConfig(String),
    #[error("protocol error: {0}")]
    Proto(#[from] ProtoError),
}
