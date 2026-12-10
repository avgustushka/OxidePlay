//! Windows WASAPI Loopback system audio capture via `cpal`.

use crate::resampler::StereoResampler;
use crate::AudioError;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;
use oxideplay_proto::AudioConfig;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::Arc;
use tracing::warn;

/// Active WASAPI Loopback capture stream.
///
/// Note: On Windows `cpal::Stream` is `!Send`; create and hold this on a dedicated audio OS thread.
pub struct WasapiLoopbackCapturer {
    _stream: cpal::Stream,
    device_name: String,
    src_sample_rate: u32,
    src_channels: u16,
    dropped_frames: Arc<AtomicU64>,
}

impl WasapiLoopbackCapturer {
    /// Opens the system default output endpoint in WASAPI loopback mode and pushes normalized
    /// fixed-size stereo `AudioConfig::sample_rate` PCM frames into `frame_tx`.
    pub fn start(
        audio_cfg: AudioConfig,
        frame_tx: SyncSender<Vec<f32>>,
    ) -> Result<Self, AudioError> {
        let host = cpal::default_host();
        let (device, device_name, conf) = select_capture_device_and_config(&host)?;

        let sample_format = conf.sample_format();
        let src_sample_rate = conf.sample_rate();
        let src_channels = conf.channels();
        let stream_config: cpal::StreamConfig = conf.into();

        let frame_samples = audio_cfg.frame_samples_per_channel();
        let mut resampler = StereoResampler::new(
            src_sample_rate,
            src_channels,
            audio_cfg.sample_rate,
            audio_cfg.channels,
            frame_samples,
        )?;

        let dropped_frames = Arc::new(AtomicU64::new(0));
        let cb_dropped = Arc::clone(&dropped_frames);
        let mut frames_scratch: Vec<Vec<f32>> = Vec::with_capacity(8);

        let err_fn = |err| {
            warn!(error = %err, "WASAPI loopback capture stream error");
        };

        let stream = match sample_format {
            SampleFormat::F32 => device.build_input_stream(
                &stream_config,
                move |data: &[f32], _| {
                    resampler.push_f32(data, &mut frames_scratch);
                    forward_frames(&mut frames_scratch, &frame_tx, &cb_dropped);
                },
                err_fn,
                None,
            ),
            SampleFormat::I16 => device.build_input_stream(
                &stream_config,
                move |data: &[i16], _| {
                    resampler.push_i16(data, &mut frames_scratch);
                    forward_frames(&mut frames_scratch, &frame_tx, &cb_dropped);
                },
                err_fn,
                None,
            ),
            SampleFormat::U16 => device.build_input_stream(
                &stream_config,
                move |data: &[u16], _| {
                    resampler.push_u16(data, &mut frames_scratch);
                    forward_frames(&mut frames_scratch, &frame_tx, &cb_dropped);
                },
                err_fn,
                None,
            ),
            other => {
                return Err(AudioError::DeviceConfig(format!(
                    "unsupported WASAPI loopback sample format: {other:?}"
                )));
            }
        }
        .map_err(|e| AudioError::StreamBuild(e.to_string()))?;

        stream
            .play()
            .map_err(|e| AudioError::StreamPlay(e.to_string()))?;

        Ok(Self {
            _stream: stream,
            device_name,
            src_sample_rate,
            src_channels,
            dropped_frames,
        })
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn src_sample_rate(&self) -> u32 {
        self.src_sample_rate
    }

    pub fn src_channels(&self) -> u16 {
        self.src_channels
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }
}

#[inline]
fn forward_frames(
    frames: &mut Vec<Vec<f32>>,
    frame_tx: &SyncSender<Vec<f32>>,
    dropped: &AtomicU64,
) {
    for frame in frames.drain(..) {
        if frame_tx.try_send(frame).is_err() {
            dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(windows)]
fn select_capture_device_and_config(
    host: &cpal::Host,
) -> Result<(cpal::Device, String, cpal::SupportedStreamConfig), AudioError> {
    let device = host
        .default_output_device()
        .ok_or(AudioError::NoOutputDevice)?;
    let device_name = device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "Default Output".to_string());
    let conf = device
        .default_output_config()
        .map_err(|e| AudioError::DeviceConfig(e.to_string()))?;
    Ok((device, device_name, conf))
}

#[cfg(not(windows))]
fn select_capture_device_and_config(
    host: &cpal::Host,
) -> Result<(cpal::Device, String, cpal::SupportedStreamConfig), AudioError> {
    let mut loopback_match = None;
    if let Ok(devices) = host.input_devices() {
        for dev in devices {
            if let Ok(desc) = dev.description() {
                let lower = desc.name().to_ascii_lowercase();
                if lower.contains("blackhole")
                    || lower.contains("loopback")
                    || lower.contains("soundflower")
                {
                    loopback_match = Some((dev, desc.name().to_string()));
                    break;
                }
            }
        }
    }

    let (device, device_name) = match loopback_match {
        Some(pair) => pair,
        None => {
            let dev = host
                .default_input_device()
                .ok_or(AudioError::NoOutputDevice)?;
            let name = dev
                .description()
                .map(|d| d.name().to_string())
                .unwrap_or_else(|_| "Default Audio Input".to_string());
            (dev, name)
        }
    };

    let conf = device
        .default_input_config()
        .map_err(|e| AudioError::DeviceConfig(e.to_string()))?;
    Ok((device, device_name, conf))
}
