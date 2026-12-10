//! Hardware-accelerated Windows Media Foundation H.264 codec and BT.709 color conversion.

pub mod color;
pub mod mf_common;
pub mod mf_decoder;
pub mod mf_encoder;

pub use mf_decoder::MfH264Decoder;
pub use mf_encoder::MfH264Encoder;

use std::time::Duration;
use thiserror::Error;

/// Metadata describing an active encoder or decoder backend.
#[derive(Debug, Clone)]
pub struct CodecInfo {
    pub name: String,
    pub is_hardware: bool,
    pub is_async: bool,
}

/// Tightly-packed NV12 video frame (`Y` plane followed by interleaved `UV` plane).
#[derive(Debug, Clone)]
pub struct Nv12Frame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl Nv12Frame {
    /// Allocates a zeroed NV12 buffer for even dimensions `(width, height)`.
    pub fn new(width: u32, height: u32) -> Result<Self, CodecError> {
        validate_even_dimensions(width, height)?;
        let len = expected_nv12_len(width, height)?;
        Ok(Self {
            width,
            height,
            data: vec![0u8; len],
        })
    }

    /// Validates that `self.data` matches the exact tightly-packed NV12 size.
    pub fn validate(&self) -> Result<(), CodecError> {
        validate_even_dimensions(self.width, self.height)?;
        let expected = expected_nv12_len(self.width, self.height)?;
        if self.data.len() != expected {
            return Err(CodecError::InvalidBufferSize {
                expected,
                actual: self.data.len(),
            });
        }
        Ok(())
    }

    /// Returns `(y_plane, uv_plane)` slices.
    pub fn planes(&self) -> Result<(&[u8], &[u8]), CodecError> {
        self.validate()?;
        let y_len = (self.width as usize) * (self.height as usize);
        Ok((&self.data[..y_len], &self.data[y_len..]))
    }
}

/// Validates that dimensions are non-zero and even (required for 4:2:0 NV12).
pub fn validate_even_dimensions(width: u32, height: u32) -> Result<(), CodecError> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(CodecError::InvalidDimensions { width, height });
    }
    Ok(())
}

/// Computes the exact tightly-packed NV12 buffer byte length for `width x height`.
pub fn expected_nv12_len(width: u32, height: u32) -> Result<usize, CodecError> {
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or(CodecError::InvalidDimensions { width, height })?;
    let uv = pixels / 2;
    pixels
        .checked_add(uv)
        .ok_or(CodecError::InvalidDimensions { width, height })
}

/// Encoded H.264 Annex-B access unit produced by a [`VideoEncoder`].
#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub data: Vec<u8>,
    pub is_keyframe: bool,
    pub pts_100ns: i64,
    pub encode_time: Duration,
}

/// Decoded NV12 video frame produced by a [`VideoDecoder`].
#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub nv12: Nv12Frame,
    pub pts_100ns: i64,
    pub decode_time: Duration,
}

/// Errors returned by codec initialization, color conversion, or frame processing.
#[derive(Debug, Error)]
pub enum CodecError {
    #[error("invalid video dimensions {width}x{height} (must be positive and even)")]
    InvalidDimensions { width: u32, height: u32 },
    #[error("invalid buffer size: expected {expected} bytes, got {actual}")]
    InvalidBufferSize { expected: usize, actual: usize },
    #[error("invalid frame rate: {0}")]
    InvalidFps(u32),
    #[error("no suitable Media Foundation MFT available: {0}")]
    NoMftAvailable(String),
    #[error("Media Foundation error ({context}): {source}")]
    Windows {
        context: &'static str,
        #[source]
        source: windows::core::Error,
    },
    #[error("codec error: {0}")]
    Other(String),
}

/// Trait implemented by H.264 (and future) video encoders.
pub trait VideoEncoder: Send {
    fn info(&self) -> &CodecInfo;

    fn encode(
        &mut self,
        frame: &Nv12Frame,
        pts_100ns: i64,
    ) -> Result<Option<EncodedPacket>, CodecError>;

    fn force_keyframe(&mut self) -> Result<(), CodecError>;

    /// Dynamically updates the target encoding bitrate (bits per second) mid-stream.
    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), CodecError>;
}

/// Trait implemented by H.264 (and future) video decoders.
pub trait VideoDecoder: Send {
    fn info(&self) -> &CodecInfo;

    fn decode(
        &mut self,
        packet: &[u8],
        pts_100ns: i64,
    ) -> Result<Option<DecodedFrame>, CodecError>;
}
