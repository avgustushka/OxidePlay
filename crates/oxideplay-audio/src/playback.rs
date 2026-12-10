//! Low-latency speaker audio playback driven by [`AudioJitterBuffer`] and [`OpusAudioDecoder`].

use crate::jitter::{AudioJitterBuffer, JitterPop};
use crate::opus_codec::OpusAudioDecoder;
use crate::resampler::OutputResampler;
use crate::AudioError;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;
use oxideplay_proto::AudioConfig;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tracing::{debug, warn};

const UNDERRUN_FADE_SAMPLES: usize = 128;

/// Metadata about the active client audio output endpoint.
#[derive(Debug, Clone)]
pub struct PlaybackDeviceInfo {
    pub device_name: String,
    pub sample_rate: u32,
    pub channels: u16,
}

/// RAII handle owning the dedicated client audio decode + `cpal` playback thread.
pub struct AudioPlayerHandle {
    running: Arc<AtomicBool>,
    info: PlaybackDeviceInfo,
    worker: Option<JoinHandle<()>>,
}

impl AudioPlayerHandle {
    /// Starts low-latency Opus decode and audio output playback pulling from `jitter`.
    pub fn start(
        audio_cfg: AudioConfig,
        jitter: Arc<Mutex<AudioJitterBuffer>>,
    ) -> Result<Self, AudioError> {
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let (init_tx, init_rx) = mpsc::channel::<Result<PlaybackDeviceInfo, AudioError>>();

        let worker = thread::Builder::new()
            .name("oxideplay-audio-out".to_string())
            .spawn(move || {
                run_playback_worker(audio_cfg, jitter, worker_running, init_tx);
            })
            .map_err(|e| AudioError::StreamBuild(format!("spawn audio playback thread: {e}")))?;

        let info = match init_rx.recv() {
            Ok(Ok(info)) => info,
            Ok(Err(err)) => {
                running.store(false, Ordering::Release);
                let _ = worker.join();
                return Err(err);
            }
            Err(_) => {
                running.store(false, Ordering::Release);
                let _ = worker.join();
                return Err(AudioError::StreamBuild(
                    "audio playback thread terminated during startup".to_string(),
                ));
            }
        };

        Ok(Self {
            running,
            info,
            worker: Some(worker),
        })
    }

    pub fn info(&self) -> &PlaybackDeviceInfo {
        &self.info
    }
}

impl Drop for AudioPlayerHandle {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_playback_worker(
    audio_cfg: AudioConfig,
    jitter: Arc<Mutex<AudioJitterBuffer>>,
    running: Arc<AtomicBool>,
    init_tx: mpsc::Sender<Result<PlaybackDeviceInfo, AudioError>>,
) {
    let mut decoder = match OpusAudioDecoder::new(audio_cfg) {
        Ok(d) => d,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    let host = cpal::default_host();
    let Some(device) = host.default_output_device() else {
        let _ = init_tx.send(Err(AudioError::NoOutputDevice));
        return;
    };

    let device_name = device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "Default Output".to_string());

    let conf = match device.default_output_config() {
        Ok(c) => c,
        Err(e) => {
            let _ = init_tx.send(Err(AudioError::DeviceConfig(e.to_string())));
            return;
        }
    };

    let sample_format = conf.sample_format();
    let dst_rate = conf.sample_rate();
    let dst_channels = conf.channels();
    let stream_config: cpal::StreamConfig = conf.into();

    let mut out_resampler = match OutputResampler::new(audio_cfg.sample_rate, dst_rate, dst_channels)
    {
        Ok(r) => r,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    let out_frame_floats = (((dst_rate as usize) * usize::from(audio_cfg.frame_ms)) / 1000)
        .max(1)
        * usize::from(dst_channels);
    let target_ring_samples = out_frame_floats * 2;
    let max_ring_samples = out_frame_floats * 7;

    let ring: Arc<Mutex<VecDeque<f32>>> =
        Arc::new(Mutex::new(VecDeque::with_capacity(max_ring_samples)));
    let cb_ring = Arc::clone(&ring);

    let err_fn = |err| {
        warn!(error = %err, "Audio playback stream error");
    };

    let mut last_sample = 0.0f32;
    let mut fade_rem = 0usize;

    let stream_res = match sample_format {
        SampleFormat::F32 => device.build_output_stream(
            &stream_config,
            move |out: &mut [f32], _| {
                fill_output_slice(&cb_ring, &mut last_sample, &mut fade_rem, out.len(), |i, s| {
                    out[i] = s;
                });
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_output_stream(
            &stream_config,
            move |out: &mut [i16], _| {
                fill_output_slice(&cb_ring, &mut last_sample, &mut fade_rem, out.len(), |i, s| {
                    out[i] = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                });
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_output_stream(
            &stream_config,
            move |out: &mut [u16], _| {
                fill_output_slice(&cb_ring, &mut last_sample, &mut fade_rem, out.len(), |i, s| {
                    out[i] = ((s.clamp(-1.0, 1.0) * 32767.0) + 32768.0) as u16;
                });
            },
            err_fn,
            None,
        ),
        other => {
            let _ = init_tx.send(Err(AudioError::DeviceConfig(format!(
                "unsupported output sample format: {other:?}"
            ))));
            return;
        }
    };

    let stream = match stream_res {
        Ok(s) => s,
        Err(e) => {
            let _ = init_tx.send(Err(AudioError::StreamBuild(e.to_string())));
            return;
        }
    };

    if let Err(e) = stream.play() {
        let _ = init_tx.send(Err(AudioError::StreamPlay(e.to_string())));
        return;
    }

    let info = PlaybackDeviceInfo {
        device_name: device_name.clone(),
        sample_rate: dst_rate,
        channels: dst_channels,
    };
    if init_tx.send(Ok(info)).is_err() {
        return;
    }

    let mut decoded_pcm = vec![0.0f32; decoder.frame_floats()];
    let mut converted_pcm = Vec::with_capacity(out_frame_floats * 2);

    while running.load(Ordering::Acquire) {
        let current_len = ring.lock().map(|g| g.len()).unwrap_or(0);
        if current_len < target_ring_samples {
            let pop = match jitter.lock() {
                Ok(mut jb) => jb.pop(),
                Err(_) => JitterPop::Silence,
            };

            let decode_ok = match pop {
                JitterPop::Packet(pkt) => match decoder.decode(&pkt, &mut decoded_pcm) {
                    Ok(_) => true,
                    Err(err) => {
                        debug!(error = %err, "Failed decoding Opus packet; substituting silence");
                        decoded_pcm.fill(0.0);
                        true
                    }
                },
                JitterPop::Conceal => match decoder.decode_plc(&mut decoded_pcm) {
                    Ok(_) => true,
                    Err(err) => {
                        debug!(error = %err, "Opus PLC failed; substituting silence");
                        decoded_pcm.fill(0.0);
                        true
                    }
                },
                JitterPop::Silence => {
                    decoded_pcm.fill(0.0);
                    true
                }
            };

            if decode_ok {
                converted_pcm.clear();
                out_resampler.push_stereo(&decoded_pcm, &mut converted_pcm);
                if let Ok(mut g) = ring.lock() {
                    let ch = usize::from(dst_channels).max(1);
                    while g.len() + converted_pcm.len() > max_ring_samples && g.len() >= ch {
                        for _ in 0..ch {
                            let _ = g.pop_front();
                        }
                    }
                    g.extend(converted_pcm.iter().copied());
                }
            }
        } else {
            thread::sleep(Duration::from_millis(5));
        }
    }

    drop(stream);
}

#[inline]
fn fill_output_slice<F>(
    ring: &Mutex<VecDeque<f32>>,
    last_sample: &mut f32,
    fade_rem: &mut usize,
    len: usize,
    mut write_sample: F,
) where
    F: FnMut(usize, f32),
{
    let mut guard = ring.try_lock().ok();
    for i in 0..len {
        let sample = if let Some(ref mut deque) = guard {
            if let Some(s) = deque.pop_front() {
                *last_sample = s;
                *fade_rem = UNDERRUN_FADE_SAMPLES;
                s
            } else {
                fade_to_zero(last_sample, fade_rem)
            }
        } else {
            fade_to_zero(last_sample, fade_rem)
        };
        write_sample(i, sample);
    }
}

#[inline]
fn fade_to_zero(last_sample: &mut f32, fade_rem: &mut usize) -> f32 {
    if *fade_rem > 0 {
        *fade_rem -= 1;
        let gain = *fade_rem as f32 / UNDERRUN_FADE_SAMPLES as f32;
        let out = *last_sample * gain;
        if *fade_rem == 0 {
            *last_sample = 0.0;
        }
        out
    } else {
        *last_sample = 0.0;
        0.0
    }
}
