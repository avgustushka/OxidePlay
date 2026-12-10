//! Shared protocol types, wire codecs, fragmentation/reassembly, and pipeline telemetry.

pub mod abr;
pub mod audio;
pub mod impairment;
pub mod input;
pub mod reassembly;

pub use abr::{
    AbrConfig, AbrController, AbrStats, NetworkSample, VIDEO_MAX_BITRATE_BPS,
    VIDEO_MIN_BITRATE_BPS,
};
pub use audio::{
    AudioCodec, AudioConfig, AudioPacketHeader, AUDIO_CHANNELS, AUDIO_DEFAULT_BITRATE_BPS,
    AUDIO_FRAME_MS, AUDIO_FRAME_SAMPLES_PER_CH, AUDIO_MAX_BITRATE_BPS, AUDIO_MIN_BITRATE_BPS,
    AUDIO_PACKET_HEADER_SIZE, AUDIO_SAMPLE_RATE, MAX_AUDIO_PACKET_PAYLOAD_BYTES,
};
pub use impairment::{ImpairmentConfig, NetImpairment};
pub use input::{
    decode_input_event, encode_input_event, gamepad_buttons, GamepadState, InputEvent,
    InputPermissions, MouseButton, MAX_GAMEPAD_SLOTS,
};
pub use reassembly::{
    fragment_frame, FrameReassembler, ReassembledFrame, ReassemblyOutcome, ReassemblyStats,
};

use std::collections::VecDeque;
use std::time::{Duration, Instant};
use thiserror::Error;

/// Wire protocol version for Hello/Welcome handshake.
pub const PROTOCOL_VERSION: u16 = 1;

/// ALPN identifier negotiated over `iroh` QUIC connections.
pub const OXIDEPLAY_ALPN: &[u8] = b"oxideplay/1";

/// Maximum allowed control message body length in bytes (64 KiB).
pub const MAX_CONTROL_MSG_BYTES: usize = 64 * 1024;

/// Maximum allowed reassembled encoded video frame size in bytes (8 MiB).
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Keyframe bitflag in [`FrameChunkHeader::flags`].
pub const FLAG_KEYFRAME: u8 = 0b0000_0001;

/// Fixed wire size in bytes of [`FrameChunkHeader`].
pub const FRAME_CHUNK_HEADER_SIZE: usize = 20;

/// 1-byte QUIC datagram type tag for fragmented video chunks.
pub const DGRAM_TYPE_VIDEO: u8 = 0x01;

/// 1-byte QUIC datagram type tag for encoded audio packets.
pub const DGRAM_TYPE_AUDIO: u8 = 0x02;

/// Supported video codecs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VideoCodec {
    H264 = 1,
}

impl TryFrom<u8> for VideoCodec {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::H264),
            other => Err(ProtoError::UnsupportedCodec(other)),
        }
    }
}

/// Supported pixel formats for raw video frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Bgra8,
    Nv12,
}

/// Encoder/decoder configuration for a video stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub keyframe_interval_frames: u32,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_bps: 12_000_000,
            keyframe_interval_frames: 120,
        }
    }
}

/// Errors produced when parsing, validating, or framing protocol payloads.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtoError {
    #[error("truncated payload: expected at least {expected} bytes, got {actual}")]
    TruncatedHeader { expected: usize, actual: usize },
    #[error("unsupported codec id: {0}")]
    UnsupportedCodec(u8),
    #[error("invalid chunk metadata: chunk_idx={chunk_idx}, chunk_count={chunk_count}")]
    InvalidChunkRange { chunk_idx: u16, chunk_count: u16 },
    #[error("control message too large: max {max} bytes, got {actual}")]
    MessageTooLarge { max: usize, actual: usize },
    #[error("invalid control message tag: {0}")]
    InvalidTag(u8),
    #[error("invalid UTF-8 in control message string")]
    InvalidUtf8,
    #[error("cannot fragment empty video frame")]
    EmptyPayload,
    #[error("video frame payload exceeds limit ({0} bytes > {MAX_FRAME_BYTES})")]
    PayloadTooLarge(usize),
    #[error("max datagram size {0} is too small (must exceed {FRAME_CHUNK_HEADER_SIZE})")]
    MtuTooSmall(usize),
    #[error("video frame requires too many chunks ({0} > u16::MAX)")]
    TooManyChunks(usize),
    #[error("conflicting chunk metadata for frame {frame_id}")]
    ConflictingChunkMetadata { frame_id: u32 },
    #[error("invalid mouse button id: {0}")]
    InvalidMouseButton(u8),
    #[error("invalid input event tag: {0}")]
    InvalidInputTag(u8),
    #[error("invalid audio packet metadata: channels={channels}, frame_samples={frame_samples}")]
    InvalidAudioMetadata { channels: u8, frame_samples: u16 },
    #[error("invalid gamepad slot index: {0} (must be < {MAX_GAMEPAD_SLOTS})")]
    InvalidGamepadIndex(u8),
}

/// Fixed 20-byte little-endian header placed before each video frame chunk.
///
/// Layout:
/// - `[0..4]`   `frame_id: u32`
/// - `[4..6]`   `chunk_idx: u16`
/// - `[6..8]`   `chunk_count: u16`
/// - `[8]`      `flags: u8` (`FLAG_KEYFRAME`)
/// - `[9]`      `codec: u8` (`VideoCodec`)
/// - `[10..12]` reserved (`0`)
/// - `[12..20]` `pts_us: u64`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameChunkHeader {
    pub frame_id: u32,
    pub chunk_idx: u16,
    pub chunk_count: u16,
    pub flags: u8,
    pub codec: VideoCodec,
    pub pts_us: u64,
}

impl FrameChunkHeader {
    /// Returns `true` if the chunk belongs to a keyframe (IDR).
    #[inline]
    pub const fn is_keyframe(&self) -> bool {
        (self.flags & FLAG_KEYFRAME) != 0
    }

    /// Serializes this header into a 20-byte little-endian array.
    pub fn to_bytes(&self) -> [u8; FRAME_CHUNK_HEADER_SIZE] {
        let mut out = [0u8; FRAME_CHUNK_HEADER_SIZE];
        out[0..4].copy_from_slice(&self.frame_id.to_le_bytes());
        out[4..6].copy_from_slice(&self.chunk_idx.to_le_bytes());
        out[6..8].copy_from_slice(&self.chunk_count.to_le_bytes());
        out[8] = self.flags;
        out[9] = self.codec as u8;
        out[10] = 0;
        out[11] = 0;
        out[12..20].copy_from_slice(&self.pts_us.to_le_bytes());
        out
    }

    /// Parses and validates a 20-byte little-endian header from `buf`.
    pub fn from_bytes(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < FRAME_CHUNK_HEADER_SIZE {
            return Err(ProtoError::TruncatedHeader {
                expected: FRAME_CHUNK_HEADER_SIZE,
                actual: buf.len(),
            });
        }

        let frame_id = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let chunk_idx = u16::from_le_bytes([buf[4], buf[5]]);
        let chunk_count = u16::from_le_bytes([buf[6], buf[7]]);
        let flags = buf[8];
        let codec = VideoCodec::try_from(buf[9])?;
        let pts_us = u64::from_le_bytes([
            buf[12], buf[13], buf[14], buf[15], buf[16], buf[17], buf[18], buf[19],
        ]);

        if chunk_count == 0 || chunk_idx >= chunk_count {
            return Err(ProtoError::InvalidChunkRange {
                chunk_idx,
                chunk_count,
            });
        }

        Ok(Self {
            frame_id,
            chunk_idx,
            chunk_count,
            flags,
            codec,
            pts_us,
        })
    }
}

/// Control messages exchanged over the reliable QUIC control stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMsg {
    Hello {
        protocol_version: u16,
        pin: [u8; 6],
        client_name: String,
    },
    Welcome {
        accepted: bool,
        reject_reason: String,
        video: VideoConfig,
        permissions: InputPermissions,
        audio: AudioConfig,
    },
    KeyframeRequest,
    BitrateHint(u32),
    Ping(u64),
    Pong(u64),
    Disconnect {
        reason: String,
    },
    Input(InputEvent),
    PermissionsUpdate(InputPermissions),
}

const TAG_HELLO: u8 = 1;
const TAG_WELCOME: u8 = 2;
const TAG_KEYFRAME_REQUEST: u8 = 3;
const TAG_BITRATE_HINT: u8 = 4;
const TAG_PING: u8 = 5;
const TAG_PONG: u8 = 6;
const TAG_DISCONNECT: u8 = 7;
const TAG_INPUT_EVENT: u8 = 8;
const TAG_PERMISSIONS_UPDATE: u8 = 9;

/// Encodes a [`ControlMsg`] with a 4-byte little-endian length prefix.
pub fn encode_control_msg(msg: &ControlMsg) -> Result<Vec<u8>, ProtoError> {
    let mut body = Vec::with_capacity(64);
    match msg {
        ControlMsg::Hello {
            protocol_version,
            pin,
            client_name,
        } => {
            body.push(TAG_HELLO);
            body.extend_from_slice(&protocol_version.to_le_bytes());
            body.extend_from_slice(pin);
            write_str(&mut body, client_name)?;
        }
        ControlMsg::Welcome {
            accepted,
            reject_reason,
            video,
            permissions,
            audio,
        } => {
            body.push(TAG_WELCOME);
            body.push(u8::from(*accepted));
            write_str(&mut body, reject_reason)?;
            body.extend_from_slice(&video.width.to_le_bytes());
            body.extend_from_slice(&video.height.to_le_bytes());
            body.extend_from_slice(&video.fps.to_le_bytes());
            body.extend_from_slice(&video.bitrate_bps.to_le_bytes());
            body.extend_from_slice(&video.keyframe_interval_frames.to_le_bytes());
            body.push(permissions.to_bits());
            body.push(u8::from(audio.enabled));
            body.push(audio.codec as u8);
            body.extend_from_slice(&audio.sample_rate.to_le_bytes());
            body.extend_from_slice(&audio.channels.to_le_bytes());
            body.extend_from_slice(&audio.frame_ms.to_le_bytes());
            body.extend_from_slice(&audio.bitrate_bps.to_le_bytes());
        }
        ControlMsg::KeyframeRequest => {
            body.push(TAG_KEYFRAME_REQUEST);
        }
        ControlMsg::BitrateHint(bps) => {
            body.push(TAG_BITRATE_HINT);
            body.extend_from_slice(&bps.to_le_bytes());
        }
        ControlMsg::Ping(ts_us) => {
            body.push(TAG_PING);
            body.extend_from_slice(&ts_us.to_le_bytes());
        }
        ControlMsg::Pong(ts_us) => {
            body.push(TAG_PONG);
            body.extend_from_slice(&ts_us.to_le_bytes());
        }
        ControlMsg::Disconnect { reason } => {
            body.push(TAG_DISCONNECT);
            write_str(&mut body, reason)?;
        }
        ControlMsg::Input(event) => {
            body.push(TAG_INPUT_EVENT);
            encode_input_event(event, &mut body);
        }
        ControlMsg::PermissionsUpdate(perms) => {
            body.push(TAG_PERMISSIONS_UPDATE);
            body.push(perms.to_bits());
        }
    }

    if body.len() > MAX_CONTROL_MSG_BYTES {
        return Err(ProtoError::MessageTooLarge {
            max: MAX_CONTROL_MSG_BYTES,
            actual: body.len(),
        });
    }

    let mut framed = Vec::with_capacity(4 + body.len());
    framed.extend_from_slice(&(body.len() as u32).to_le_bytes());
    framed.extend_from_slice(&body);
    Ok(framed)
}

/// Decodes a [`ControlMsg`] from the body bytes (excluding the 4-byte length prefix).
pub fn decode_control_msg_body(body: &[u8]) -> Result<ControlMsg, ProtoError> {
    if body.len() > MAX_CONTROL_MSG_BYTES {
        return Err(ProtoError::MessageTooLarge {
            max: MAX_CONTROL_MSG_BYTES,
            actual: body.len(),
        });
    }
    if body.is_empty() {
        return Err(ProtoError::TruncatedHeader {
            expected: 1,
            actual: 0,
        });
    }

    let tag = body[0];
    let mut cur = &body[1..];

    match tag {
        TAG_HELLO => {
            let protocol_version = read_u16(&mut cur)?;
            let pin_slice = read_exact(&mut cur, 6)?;
            let mut pin = [0u8; 6];
            pin.copy_from_slice(pin_slice);
            let client_name = read_str(&mut cur)?;
            Ok(ControlMsg::Hello {
                protocol_version,
                pin,
                client_name,
            })
        }
        TAG_WELCOME => {
            let accepted = read_u8(&mut cur)? != 0;
            let reject_reason = read_str(&mut cur)?;
            let video = VideoConfig {
                width: read_u32(&mut cur)?,
                height: read_u32(&mut cur)?,
                fps: read_u32(&mut cur)?,
                bitrate_bps: read_u32(&mut cur)?,
                keyframe_interval_frames: read_u32(&mut cur)?,
            };
            let permissions = InputPermissions::from_bits(read_u8(&mut cur)?);
            let audio = AudioConfig {
                enabled: read_u8(&mut cur)? != 0,
                codec: AudioCodec::try_from(read_u8(&mut cur)?)?,
                sample_rate: read_u32(&mut cur)?,
                channels: read_u16(&mut cur)?,
                frame_ms: read_u16(&mut cur)?,
                bitrate_bps: read_u32(&mut cur)?,
            };
            Ok(ControlMsg::Welcome {
                accepted,
                reject_reason,
                video,
                permissions,
                audio,
            })
        }
        TAG_KEYFRAME_REQUEST => Ok(ControlMsg::KeyframeRequest),
        TAG_BITRATE_HINT => Ok(ControlMsg::BitrateHint(read_u32(&mut cur)?)),
        TAG_PING => Ok(ControlMsg::Ping(read_u64(&mut cur)?)),
        TAG_PONG => Ok(ControlMsg::Pong(read_u64(&mut cur)?)),
        TAG_DISCONNECT => Ok(ControlMsg::Disconnect {
            reason: read_str(&mut cur)?,
        }),
        TAG_INPUT_EVENT => Ok(ControlMsg::Input(decode_input_event(&mut cur)?)),
        TAG_PERMISSIONS_UPDATE => {
            let perms = InputPermissions::from_bits(read_u8(&mut cur)?);
            Ok(ControlMsg::PermissionsUpdate(perms))
        }
        other => Err(ProtoError::InvalidTag(other)),
    }
}

fn write_str(out: &mut Vec<u8>, s: &str) -> Result<(), ProtoError> {
    let bytes = s.as_bytes();
    let len = u16::try_from(bytes.len()).map_err(|_| ProtoError::MessageTooLarge {
        max: u16::MAX as usize,
        actual: bytes.len(),
    })?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn read_exact<'a>(cur: &mut &'a [u8], n: usize) -> Result<&'a [u8], ProtoError> {
    if cur.len() < n {
        return Err(ProtoError::TruncatedHeader {
            expected: n,
            actual: cur.len(),
        });
    }
    let (head, tail) = cur.split_at(n);
    *cur = tail;
    Ok(head)
}

fn read_u8(cur: &mut &[u8]) -> Result<u8, ProtoError> {
    Ok(read_exact(cur, 1)?[0])
}

fn read_u16(cur: &mut &[u8]) -> Result<u16, ProtoError> {
    let b = read_exact(cur, 2)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn read_u32(cur: &mut &[u8]) -> Result<u32, ProtoError> {
    let b = read_exact(cur, 4)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_u64(cur: &mut &[u8]) -> Result<u64, ProtoError> {
    let b = read_exact(cur, 8)?;
    Ok(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

fn read_str(cur: &mut &[u8]) -> Result<String, ProtoError> {
    let len = read_u16(cur)? as usize;
    let raw = read_exact(cur, len)?;
    std::str::from_utf8(raw)
        .map(|s| s.to_owned())
        .map_err(|_| ProtoError::InvalidUtf8)
}

/// Per-frame timing and byte telemetry across pipeline stages.
#[derive(Debug, Clone, Copy, Default)]
pub struct StageTimings {
    pub capture_ms: f32,
    pub color_ms: f32,
    pub encode_ms: f32,
    pub decode_ms: f32,
    pub total_ms: f32,
    pub encoded_bytes: usize,
    pub is_keyframe: bool,
}

/// Aggregated min/avg/p95 summary for a single latency metric.
#[derive(Debug, Clone, Copy, Default)]
pub struct MetricSummary {
    pub min: f32,
    pub avg: f32,
    pub p95: f32,
}

/// Snapshot of rolling pipeline statistics.
#[derive(Debug, Clone, Copy, Default)]
pub struct StatsSnapshot {
    pub fps: f32,
    pub bitrate_kbps: f32,
    pub frames_total: u64,
    pub keyframes_total: u64,
    pub dropped_capture_frames: u64,
    pub dropped_render_frames: u64,
    pub capture: MetricSummary,
    pub color: MetricSummary,
    pub encode: MetricSummary,
    pub decode: MetricSummary,
    pub total: MetricSummary,
}

#[derive(Debug, Clone, Copy)]
struct SampleEntry {
    at: Instant,
    timings: StageTimings,
}

/// Rolling-window aggregator for pipeline frame timings, FPS, and bitrate.
pub struct PipelineStats {
    window_capacity: usize,
    samples: VecDeque<SampleEntry>,
    frames_total: u64,
    keyframes_total: u64,
    dropped_capture_frames: u64,
    dropped_render_frames: u64,
}

impl PipelineStats {
    /// Creates a new aggregator retaining up to `window_capacity` recent frames.
    pub fn new(window_capacity: usize) -> Self {
        let cap = window_capacity.max(1);
        Self {
            window_capacity: cap,
            samples: VecDeque::with_capacity(cap),
            frames_total: 0,
            keyframes_total: 0,
            dropped_capture_frames: 0,
            dropped_render_frames: 0,
        }
    }

    /// Records a completed frame at `now`.
    pub fn record_at(&mut self, now: Instant, timings: StageTimings) {
        self.frames_total = self.frames_total.saturating_add(1);
        if timings.is_keyframe {
            self.keyframes_total = self.keyframes_total.saturating_add(1);
        }
        if self.samples.len() == self.window_capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(SampleEntry { at: now, timings });
    }

    /// Records a completed frame at `Instant::now()`.
    pub fn record(&mut self, timings: StageTimings) {
        self.record_at(Instant::now(), timings);
    }

    /// Updates the cumulative dropped frame counters.
    pub fn set_dropped(&mut self, capture_dropped: u64, render_dropped: u64) {
        self.dropped_capture_frames = capture_dropped;
        self.dropped_render_frames = render_dropped;
    }

    /// Computes a snapshot over the currently retained rolling window.
    pub fn snapshot(&self) -> StatsSnapshot {
        let count = self.samples.len();
        if count == 0 {
            return StatsSnapshot {
                frames_total: self.frames_total,
                keyframes_total: self.keyframes_total,
                dropped_capture_frames: self.dropped_capture_frames,
                dropped_render_frames: self.dropped_render_frames,
                ..Default::default()
            };
        }

        let elapsed = if count >= 2 {
            let first = self.samples.front().expect("non-empty").at;
            let last = self.samples.back().expect("non-empty").at;
            last.saturating_duration_since(first)
        } else {
            Duration::ZERO
        };

        let elapsed_secs = elapsed.as_secs_f32();
        let fps = if count >= 2 && elapsed_secs > 1e-4 {
            (count - 1) as f32 / elapsed_secs
        } else {
            0.0
        };

        let total_bytes: usize = self.samples.iter().map(|s| s.timings.encoded_bytes).sum();
        let bitrate_kbps = if count >= 2 && elapsed_secs > 1e-4 {
            (total_bytes as f32 * 8.0) / elapsed_secs / 1000.0
        } else {
            0.0
        };

        let capture = summarize(self.samples.iter().map(|s| s.timings.capture_ms));
        let color = summarize(self.samples.iter().map(|s| s.timings.color_ms));
        let encode = summarize(self.samples.iter().map(|s| s.timings.encode_ms));
        let decode = summarize(self.samples.iter().map(|s| s.timings.decode_ms));
        let total = summarize(self.samples.iter().map(|s| s.timings.total_ms));

        StatsSnapshot {
            fps,
            bitrate_kbps,
            frames_total: self.frames_total,
            keyframes_total: self.keyframes_total,
            dropped_capture_frames: self.dropped_capture_frames,
            dropped_render_frames: self.dropped_render_frames,
            capture,
            color,
            encode,
            decode,
            total,
        }
    }
}

fn summarize<I>(iter: I) -> MetricSummary
where
    I: Iterator<Item = f32>,
{
    let mut vals: Vec<f32> = iter.collect();
    if vals.is_empty() {
        return MetricSummary::default();
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let min = vals[0];
    let sum: f32 = vals.iter().sum();
    let avg = sum / vals.len() as f32;
    let p95_idx = ((vals.len() as f32 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(vals.len() - 1);
    let p95 = vals[p95_idx];
    MetricSummary { min, avg, p95 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_chunk_header_roundtrip() {
        let hdr = FrameChunkHeader {
            frame_id: 0x1234_5678,
            chunk_idx: 2,
            chunk_count: 5,
            flags: FLAG_KEYFRAME,
            codec: VideoCodec::H264,
            pts_us: 987_654_321,
        };
        let bytes = hdr.to_bytes();
        assert_eq!(bytes.len(), FRAME_CHUNK_HEADER_SIZE);
        let decoded = FrameChunkHeader::from_bytes(&bytes).expect("valid header");
        assert_eq!(decoded, hdr);
        assert!(decoded.is_keyframe());
    }

    #[test]
    fn frame_chunk_header_rejects_truncated_and_invalid() {
        let short = [0u8; FRAME_CHUNK_HEADER_SIZE - 1];
        assert_eq!(
            FrameChunkHeader::from_bytes(&short),
            Err(ProtoError::TruncatedHeader {
                expected: FRAME_CHUNK_HEADER_SIZE,
                actual: FRAME_CHUNK_HEADER_SIZE - 1,
            })
        );

        let mut bad_codec = [0u8; FRAME_CHUNK_HEADER_SIZE];
        bad_codec[6..8].copy_from_slice(&1u16.to_le_bytes());
        bad_codec[9] = 99;
        assert_eq!(
            FrameChunkHeader::from_bytes(&bad_codec),
            Err(ProtoError::UnsupportedCodec(99))
        );

        let mut bad_range = [0u8; FRAME_CHUNK_HEADER_SIZE];
        bad_range[4..6].copy_from_slice(&3u16.to_le_bytes());
        bad_range[6..8].copy_from_slice(&3u16.to_le_bytes());
        bad_range[9] = VideoCodec::H264 as u8;
        assert_eq!(
            FrameChunkHeader::from_bytes(&bad_range),
            Err(ProtoError::InvalidChunkRange {
                chunk_idx: 3,
                chunk_count: 3,
            })
        );
    }

    #[test]
    fn control_msg_roundtrips_all_variants() {
        let samples = vec![
            ControlMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
                pin: *b"123456",
                client_name: "Laptop-Girlfriend".to_string(),
            },
            ControlMsg::Welcome {
                accepted: true,
                reject_reason: String::new(),
                video: VideoConfig {
                    width: 1280,
                    height: 720,
                    fps: 60,
                    bitrate_bps: 8_000_000,
                    keyframe_interval_frames: 120,
                },
                permissions: InputPermissions::keyboard_mouse(),
                audio: AudioConfig::default(),
            },
            ControlMsg::KeyframeRequest,
            ControlMsg::BitrateHint(6_500_000),
            ControlMsg::Ping(42_000),
            ControlMsg::Pong(42_000),
            ControlMsg::Disconnect {
                reason: "Host stopped".to_string(),
            },
            ControlMsg::Input(InputEvent::Key {
                scancode: 0x11,
                extended: false,
                pressed: true,
            }),
            ControlMsg::Input(InputEvent::MouseMoveRelative { dx: -15, dy: 24 }),
            ControlMsg::Input(InputEvent::GamepadState(GamepadState {
                pad_index: 0,
                buttons: gamepad_buttons::A | gamepad_buttons::LB,
                left_trigger: 50,
                right_trigger: 200,
                thumb_lx: 12_000,
                thumb_ly: -12_000,
                thumb_rx: 0,
                thumb_ry: 0,
            })),
            ControlMsg::Input(InputEvent::GamepadDisconnect { pad_index: 0 }),
            ControlMsg::PermissionsUpdate(InputPermissions::view_only()),
        ];

        for msg in samples {
            let framed = encode_control_msg(&msg).expect("encode control msg");
            let len = u32::from_le_bytes([framed[0], framed[1], framed[2], framed[3]]) as usize;
            assert_eq!(len + 4, framed.len());
            let decoded = decode_control_msg_body(&framed[4..]).expect("decode control msg");
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn control_msg_rejects_malformed_and_oversized() {
        assert_eq!(
            decode_control_msg_body(&[]),
            Err(ProtoError::TruncatedHeader {
                expected: 1,
                actual: 0
            })
        );
        assert_eq!(decode_control_msg_body(&[250]), Err(ProtoError::InvalidTag(250)));

        // Truncated Hello string claiming 100 bytes when only 1 byte follows.
        let mut crafted = vec![TAG_HELLO];
        crafted.extend_from_slice(&1u16.to_le_bytes());
        crafted.extend_from_slice(b"000000");
        crafted.extend_from_slice(&100u16.to_le_bytes());
        crafted.push(b'A');
        assert!(matches!(
            decode_control_msg_body(&crafted),
            Err(ProtoError::TruncatedHeader { .. })
        ));

        let huge = ControlMsg::Disconnect {
            reason: "x".repeat(MAX_CONTROL_MSG_BYTES + 10),
        };
        assert!(matches!(
            encode_control_msg(&huge),
            Err(ProtoError::MessageTooLarge { .. })
        ));
    }

    #[test]
    fn pipeline_stats_calculates_fps_bitrate_and_p95() {
        let mut stats = PipelineStats::new(100);
        let start = Instant::now();
        for i in 0..=60 {
            let t = start + Duration::from_secs_f64(i as f64 / 60.0);
            stats.record_at(
                t,
                StageTimings {
                    capture_ms: 1.0,
                    color_ms: 1.5,
                    encode_ms: 2.0 + (i as f32 * 0.1),
                    decode_ms: 1.0,
                    total_ms: 5.5 + (i as f32 * 0.1),
                    encoded_bytes: 10_000,
                    is_keyframe: i == 0 || i == 60,
                },
            );
        }
        stats.set_dropped(2, 1);
        let snap = stats.snapshot();
        assert_eq!(snap.frames_total, 61);
        assert_eq!(snap.keyframes_total, 2);
        assert_eq!(snap.dropped_capture_frames, 2);
        assert_eq!(snap.dropped_render_frames, 1);
        assert!((snap.fps - 60.0).abs() < 0.2, "fps={}", snap.fps);
        assert!(
            (snap.bitrate_kbps - 4880.0).abs() < 20.0,
            "bitrate={}",
            snap.bitrate_kbps
        );
        assert!((snap.encode.min - 2.0).abs() < 1e-4);
        assert!(snap.encode.p95 >= snap.encode.avg);
        assert!((snap.total.p95 - 11.2).abs() < 0.2, "p95={}", snap.total.p95);
    }
}
