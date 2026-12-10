//! Audio wire protocol definitions, configuration, and packet header codecs.

use crate::ProtoError;

/// Canonical Opus streaming sample rate in Hz.
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;

/// Canonical stereo channel count for Opus streaming.
pub const AUDIO_CHANNELS: u16 = 2;

/// Canonical Opus packet frame duration in milliseconds.
pub const AUDIO_FRAME_MS: u16 = 20;

/// Canonical samples per channel for a 20 ms frame at 48 kHz.
pub const AUDIO_FRAME_SAMPLES_PER_CH: usize = 960;

/// Default Opus target bitrate in bits per second.
pub const AUDIO_DEFAULT_BITRATE_BPS: u32 = 96_000;

/// Minimum supported Opus target bitrate in bits per second.
pub const AUDIO_MIN_BITRATE_BPS: u32 = 24_000;

/// Maximum supported Opus target bitrate in bits per second.
pub const AUDIO_MAX_BITRATE_BPS: u32 = 256_000;

/// Fixed wire size in bytes of [`AudioPacketHeader`].
pub const AUDIO_PACKET_HEADER_SIZE: usize = 16;

/// Maximum encoded Opus packet payload size fitting safely inside a QUIC datagram.
pub const MAX_AUDIO_PACKET_PAYLOAD_BYTES: usize = 1150;

/// Supported audio codecs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AudioCodec {
    Opus = 1,
}

impl TryFrom<u8> for AudioCodec {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Opus),
            other => Err(ProtoError::UnsupportedCodec(other)),
        }
    }
}

/// Negotiated audio stream configuration sent during session handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioConfig {
    pub enabled: bool,
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u16,
    pub frame_ms: u16,
    pub bitrate_bps: u32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            codec: AudioCodec::Opus,
            sample_rate: AUDIO_SAMPLE_RATE,
            channels: AUDIO_CHANNELS,
            frame_ms: AUDIO_FRAME_MS,
            bitrate_bps: AUDIO_DEFAULT_BITRATE_BPS,
        }
    }
}

impl AudioConfig {
    /// Returns an [`AudioConfig`] with audio streaming disabled.
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    /// Number of samples per channel in one encoded audio frame.
    pub const fn frame_samples_per_channel(&self) -> usize {
        ((self.sample_rate as usize) * (self.frame_ms as usize)) / 1000
    }
}

/// Fixed 16-byte little-endian header placed before each encoded audio packet.
///
/// Layout:
/// - `[0..4]`   `seq: u32`
/// - `[4..12]`  `pts_us: u64`
/// - `[12]`     `codec: u8` (`AudioCodec`)
/// - `[13]`     `channels: u8` (`1..=2`)
/// - `[14..16]` `frame_samples: u16` (`1..=5760`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPacketHeader {
    pub seq: u32,
    pub pts_us: u64,
    pub codec: AudioCodec,
    pub channels: u8,
    pub frame_samples: u16,
}

impl AudioPacketHeader {
    /// Serializes this header into a 16-byte little-endian array.
    pub fn to_bytes(&self) -> [u8; AUDIO_PACKET_HEADER_SIZE] {
        let mut out = [0u8; AUDIO_PACKET_HEADER_SIZE];
        out[0..4].copy_from_slice(&self.seq.to_le_bytes());
        out[4..12].copy_from_slice(&self.pts_us.to_le_bytes());
        out[12] = self.codec as u8;
        out[13] = self.channels;
        out[14..16].copy_from_slice(&self.frame_samples.to_le_bytes());
        out
    }

    /// Parses and validates a 16-byte little-endian audio packet header from `buf`.
    pub fn from_bytes(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < AUDIO_PACKET_HEADER_SIZE {
            return Err(ProtoError::TruncatedHeader {
                expected: AUDIO_PACKET_HEADER_SIZE,
                actual: buf.len(),
            });
        }

        let seq = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let pts_us = u64::from_le_bytes([
            buf[4], buf[5], buf[6], buf[7], buf[8], buf[9], buf[10], buf[11],
        ]);
        let codec = AudioCodec::try_from(buf[12])?;
        let channels = buf[13];
        let frame_samples = u16::from_le_bytes([buf[14], buf[15]]);

        if !(1..=2).contains(&channels) || !(1..=5760).contains(&frame_samples) {
            return Err(ProtoError::InvalidAudioMetadata {
                channels,
                frame_samples,
            });
        }

        Ok(Self {
            seq,
            pts_us,
            codec,
            channels,
            frame_samples,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_packet_header_roundtrip() {
        let hdr = AudioPacketHeader {
            seq: 42_001,
            pts_us: 1_234_567_890,
            codec: AudioCodec::Opus,
            channels: 2,
            frame_samples: 960,
        };
        let encoded = hdr.to_bytes();
        assert_eq!(encoded.len(), AUDIO_PACKET_HEADER_SIZE);
        let decoded = AudioPacketHeader::from_bytes(&encoded).expect("valid audio header");
        assert_eq!(decoded, hdr);
    }

    #[test]
    fn audio_packet_header_rejects_truncated_and_invalid() {
        let short = [0u8; AUDIO_PACKET_HEADER_SIZE - 1];
        assert_eq!(
            AudioPacketHeader::from_bytes(&short),
            Err(ProtoError::TruncatedHeader {
                expected: AUDIO_PACKET_HEADER_SIZE,
                actual: AUDIO_PACKET_HEADER_SIZE - 1,
            })
        );

        let mut bad_codec = AudioPacketHeader {
            seq: 1,
            pts_us: 20_000,
            codec: AudioCodec::Opus,
            channels: 2,
            frame_samples: 960,
        }
        .to_bytes();
        bad_codec[12] = 99;
        assert_eq!(
            AudioPacketHeader::from_bytes(&bad_codec),
            Err(ProtoError::UnsupportedCodec(99))
        );

        let mut bad_channels = AudioPacketHeader {
            seq: 1,
            pts_us: 20_000,
            codec: AudioCodec::Opus,
            channels: 2,
            frame_samples: 960,
        }
        .to_bytes();
        bad_channels[13] = 0;
        assert_eq!(
            AudioPacketHeader::from_bytes(&bad_channels),
            Err(ProtoError::InvalidAudioMetadata {
                channels: 0,
                frame_samples: 960,
            })
        );

        bad_channels[13] = 6;
        assert_eq!(
            AudioPacketHeader::from_bytes(&bad_channels),
            Err(ProtoError::InvalidAudioMetadata {
                channels: 6,
                frame_samples: 960,
            })
        );

        let mut bad_samples = AudioPacketHeader {
            seq: 1,
            pts_us: 20_000,
            codec: AudioCodec::Opus,
            channels: 2,
            frame_samples: 960,
        }
        .to_bytes();
        bad_samples[14..16].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(
            AudioPacketHeader::from_bytes(&bad_samples),
            Err(ProtoError::InvalidAudioMetadata {
                channels: 2,
                frame_samples: 0,
            })
        );

        bad_samples[14..16].copy_from_slice(&5761u16.to_le_bytes());
        assert_eq!(
            AudioPacketHeader::from_bytes(&bad_samples),
            Err(ProtoError::InvalidAudioMetadata {
                channels: 2,
                frame_samples: 5761,
            })
        );
    }
}
