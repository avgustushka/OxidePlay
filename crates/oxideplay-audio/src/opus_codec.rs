//! Pure-Rust Opus 48 kHz encoder/decoder wrapper powered by `rusty-opus`.

use crate::AudioError;
use oxideplay_proto::{
    AudioConfig, AUDIO_MAX_BITRATE_BPS, AUDIO_MIN_BITRATE_BPS, MAX_AUDIO_PACKET_PAYLOAD_BYTES,
};
use rusty_opus::{Application, OpusDecoder, OpusEncoder};

/// Stateful Opus encoder producing 20 ms compressed packets from normalized PCM frames.
pub struct OpusAudioEncoder {
    inner: OpusEncoder,
    channels: usize,
    frame_samples: usize,
    pcm_scratch: Vec<f32>,
    out_scratch: Vec<u8>,
}

impl OpusAudioEncoder {
    /// Initializes an Opus encoder for `config`.
    pub fn new(config: AudioConfig) -> Result<Self, AudioError> {
        if !(1..=2).contains(&config.channels) {
            return Err(AudioError::InvalidConfig(format!(
                "unsupported Opus channel count: {}",
                config.channels
            )));
        }
        let frame_samples = config.frame_samples_per_channel();
        if frame_samples == 0 {
            return Err(AudioError::InvalidConfig(
                "audio frame_samples must be non-zero".to_string(),
            ));
        }

        let mut enc = OpusEncoder::new(
            config.sample_rate as i32,
            usize::from(config.channels),
            Application::Audio,
        )
        .map_err(|e| AudioError::Codec(format!("encoder init: {e}")))?;

        let bitrate = config
            .bitrate_bps
            .clamp(AUDIO_MIN_BITRATE_BPS, AUDIO_MAX_BITRATE_BPS) as i32;
        enc.bitrate_bps = bitrate;
        enc.complexity = 5;

        let total_floats = frame_samples * usize::from(config.channels);
        Ok(Self {
            inner: enc,
            channels: usize::from(config.channels),
            frame_samples,
            pcm_scratch: Vec::with_capacity(total_floats),
            out_scratch: vec![0u8; MAX_AUDIO_PACKET_PAYLOAD_BYTES],
        })
    }

    /// Encodes one interleaved PCM frame (`frame_samples * channels` samples) into an Opus packet.
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Vec<u8>, AudioError> {
        let expected = self.frame_samples * self.channels;
        if pcm.len() != expected {
            return Err(AudioError::InvalidConfig(format!(
                "expected {expected} PCM samples for Opus frame, got {}",
                pcm.len()
            )));
        }

        self.pcm_scratch.clear();
        self.pcm_scratch.extend(pcm.iter().map(|&s| {
            if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        }));

        let encoded_len = self
            .inner
            .encode(&self.pcm_scratch, self.frame_samples, &mut self.out_scratch)
            .map_err(|e| AudioError::Codec(format!("encode: {e}")))?;

        Ok(self.out_scratch[..encoded_len].to_vec())
    }
}

/// Stateful Opus decoder supporting normal packets and Packet Loss Concealment (PLC).
pub struct OpusAudioDecoder {
    inner: OpusDecoder,
    channels: usize,
    frame_samples: usize,
}

impl OpusAudioDecoder {
    /// Initializes an Opus decoder matching `config`.
    pub fn new(config: AudioConfig) -> Result<Self, AudioError> {
        if !(1..=2).contains(&config.channels) {
            return Err(AudioError::InvalidConfig(format!(
                "unsupported Opus channel count: {}",
                config.channels
            )));
        }
        let frame_samples = config.frame_samples_per_channel();
        if frame_samples == 0 {
            return Err(AudioError::InvalidConfig(
                "audio frame_samples must be non-zero".to_string(),
            ));
        }

        let dec = OpusDecoder::new(config.sample_rate as i32, usize::from(config.channels))
            .map_err(|e| AudioError::Codec(format!("decoder init: {e}")))?;

        Ok(Self {
            inner: dec,
            channels: usize::from(config.channels),
            frame_samples,
        })
    }

    /// Returns the number of interleaved `f32` samples produced per frame.
    pub const fn frame_floats(&self) -> usize {
        self.frame_samples * self.channels
    }

    /// Decodes a non-empty Opus packet into `out_pcm` and returns decoded samples per channel.
    pub fn decode(&mut self, packet: &[u8], out_pcm: &mut [f32]) -> Result<usize, AudioError> {
        if packet.is_empty() || packet.len() > MAX_AUDIO_PACKET_PAYLOAD_BYTES {
            return Err(AudioError::Codec(format!(
                "invalid Opus packet length: {}",
                packet.len()
            )));
        }
        let expected = self.frame_floats();
        if out_pcm.len() < expected {
            return Err(AudioError::InvalidConfig(format!(
                "decode output buffer too small: need {expected}, got {}",
                out_pcm.len()
            )));
        }
        self.inner
            .decode(packet, self.frame_samples, out_pcm)
            .map_err(|e| AudioError::Codec(format!("decode: {e}")))
    }

    /// Synthesizes one concealment frame when a packet was dropped (Opus PLC).
    pub fn decode_plc(&mut self, out_pcm: &mut [f32]) -> Result<usize, AudioError> {
        let expected = self.frame_floats();
        if out_pcm.len() < expected {
            return Err(AudioError::InvalidConfig(format!(
                "PLC output buffer too small: need {expected}, got {}",
                out_pcm.len()
            )));
        }
        self.inner
            .decode(&[], self.frame_samples, out_pcm)
            .map_err(|e| AudioError::Codec(format!("decode_plc: {e}")))
    }
}

/// Generates a phase-continuous stereo sine frame at -12 dBFS (`0.25` amplitude) for benchmarks/tests.
pub fn generate_sine_frame(
    freq_left_hz: f32,
    freq_right_hz: f32,
    sample_rate: u32,
    frame_samples: usize,
    phase_l: &mut f32,
    phase_r: &mut f32,
) -> Vec<f32> {
    let mut out = Vec::with_capacity(frame_samples * 2);
    let step_l = std::f32::consts::TAU * freq_left_hz / sample_rate.max(1) as f32;
    let step_r = std::f32::consts::TAU * freq_right_hz / sample_rate.max(1) as f32;
    for _ in 0..frame_samples {
        out.push(phase_l.sin() * 0.25);
        out.push(phase_r.sin() * 0.25);
        *phase_l = (*phase_l + step_l) % std::f32::consts::TAU;
        *phase_r = (*phase_r + step_r) % std::f32::consts::TAU;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_stereo_encode_decode_roundtrip_and_plc() {
        let cfg = AudioConfig::default();
        let mut enc = OpusAudioEncoder::new(cfg).expect("opus encoder");
        let mut dec = OpusAudioDecoder::new(cfg).expect("opus decoder");

        let frame_samples = cfg.frame_samples_per_channel();
        let mut out_pcm = vec![0.0f32; frame_samples * usize::from(cfg.channels)];
        let mut phase_l = 0.0f32;
        let mut phase_r = 0.0f32;

        let mut total_packet_bytes = 0usize;
        let mut warm_rms = 0.0f32;

        for idx in 0..50u32 {
            let input = generate_sine_frame(
                440.0,
                554.37,
                cfg.sample_rate,
                frame_samples,
                &mut phase_l,
                &mut phase_r,
            );
            let pkt = enc.encode(&input).expect("encode opus");
            assert!(!pkt.is_empty());
            assert!(pkt.len() <= MAX_AUDIO_PACKET_PAYLOAD_BYTES);
            total_packet_bytes += pkt.len();

            let decoded_ch_samples = dec.decode(&pkt, &mut out_pcm).expect("decode opus");
            assert_eq!(decoded_ch_samples, frame_samples);
            assert!(out_pcm.iter().all(|s| s.is_finite()));

            if idx >= 10 {
                let sum_sq: f32 = out_pcm.iter().map(|s| s * s).sum();
                warm_rms += (sum_sq / out_pcm.len() as f32).sqrt();
            }
        }

        // 50 * 20ms = 1.0s raw f32 stereo = 384,000 bytes; Opus @ 96 kbps should be ~12 KB.
        assert!(
            total_packet_bytes < 25_000,
            "unexpected compressed size: {total_packet_bytes}"
        );
        let avg_rms = warm_rms / 40.0;
        assert!(avg_rms > 0.10, "decoded signal lost energy: rms={avg_rms}");

        // Verify PLC produces finite samples of full frame duration.
        let plc_samples = dec.decode_plc(&mut out_pcm).expect("decode PLC");
        assert_eq!(plc_samples, frame_samples);
        assert!(out_pcm.iter().all(|s| s.is_finite()));
    }
}
