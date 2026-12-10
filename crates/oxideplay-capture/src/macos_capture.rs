//! macOS screen capture via Apple ScreenCaptureKit (`SCShareableContent` + `SCStream`).

use crate::{BufferRecycler, CaptureConfig, CaptureError, CapturedFrame, FrameMailbox, MonitorInfo};
use screencapturekit::cm::CMSampleBufferExt;
use screencapturekit::cv::CVPixelBufferLockFlags;
use screencapturekit::prelude::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tracing::{error, info, warn};

/// Enumerates active macOS displays via ScreenCaptureKit, with safe fallback in headless environments.
pub fn list_monitors() -> Vec<MonitorInfo> {
    let mut out = Vec::new();
    if let Ok(content) = SCShareableContent::get() {
        for (idx, disp) in content.displays().into_iter().enumerate() {
            let width = disp.width();
            let height = disp.height();
            if width > 0 && height > 0 {
                out.push(MonitorInfo {
                    index: idx,
                    name: format!("Display {} (#{} )", idx + 1, disp.display_id())
                        .replace(" )", ")"),
                    width,
                    height,
                });
            }
        }
    }
    if out.is_empty() {
        out.push(MonitorInfo {
            index: 0,
            name: "Primary Display".to_string(),
            width: 1920,
            height: 1080,
        });
    }
    out
}

struct MacOutputHandler {
    mailbox: FrameMailbox<CapturedFrame>,
    recycler: BufferRecycler,
    frame_index: Arc<AtomicU64>,
}

impl SCStreamOutputTrait for MacOutputHandler {
    fn did_output_sample_buffer(&self, sample: CMSampleBuffer, output_type: SCStreamOutputType) {
        if !matches!(output_type, SCStreamOutputType::Screen) || self.mailbox.is_closed() {
            return;
        }
        let Some(pixel_buffer) = sample.pixel_buffer() else {
            return;
        };
        let Ok(guard) = pixel_buffer.lock(CVPixelBufferLockFlags::READ_ONLY) else {
            return;
        };

        let width = guard.width() as u32;
        let height = guard.height() as u32;
        if width == 0 || height == 0 {
            return;
        }
        let src_stride = guard.bytes_per_row();
        let dst_stride = (width as usize) * 4;
        if src_stride < dst_stride {
            return;
        }
        let Some(src_slice) = (unsafe { guard.as_slice() }) else {
            return;
        };
        let required_src = src_stride.saturating_mul(height as usize);
        if src_slice.len() < required_src {
            return;
        }

        let expected = dst_stride * (height as usize);
        let mut bgra = self.recycler.take_or_empty();
        bgra.resize(expected, 0);

        if src_stride == dst_stride {
            bgra.copy_from_slice(&src_slice[..expected]);
        } else {
            for row in 0..(height as usize) {
                let src_off = row * src_stride;
                let dst_off = row * dst_stride;
                bgra[dst_off..dst_off + dst_stride]
                    .copy_from_slice(&src_slice[src_off..src_off + dst_stride]);
            }
        }

        let idx = self.frame_index.fetch_add(1, Ordering::Relaxed);
        let (_, evicted) = self.mailbox.push_returning_evicted(CapturedFrame {
            width,
            height,
            stride: dst_stride,
            bgra,
            captured_at: Instant::now(),
            frame_index: idx,
        });
        if let Some(old) = evicted {
            self.recycler.recycle(old.bgra);
        }
    }
}

/// Active macOS ScreenCaptureKit session pushing latest frames into a [`FrameMailbox`].
pub struct ScreenCapturer {
    width: u32,
    height: u32,
    mailbox: FrameMailbox<CapturedFrame>,
    recycler: BufferRecycler,
    stream: Option<SCStream>,
}

impl ScreenCapturer {
    /// Starts non-blocking ScreenCaptureKit capture on the selected monitor.
    pub fn start(config: CaptureConfig) -> Result<Self, CaptureError> {
        if config.target_fps == 0 {
            return Err(CaptureError::InvalidFps);
        }

        let content = SCShareableContent::get()
            .map_err(|e| CaptureError::Backend(format!("SCShareableContent failed (check Screen Recording permission): {e:?}")))?;
        let displays = content.displays();
        let target_display = displays
            .into_iter()
            .nth(config.monitor_index)
            .ok_or(CaptureError::MonitorNotFound(config.monitor_index))?;

        let display_id = target_display.display_id();
        let width = target_display.width();
        let height = target_display.height();
        if width == 0 || height == 0 {
            return Err(CaptureError::InvalidDimensions { width, height });
        }

        info!(
            display_id,
            width,
            height,
            target_fps = config.target_fps,
            "Starting macOS ScreenCaptureKit screen capture"
        );

        let filter = SCContentFilter::create()
            .with_display(&target_display)
            .with_excluding_windows(&[])
            .build()
            .map_err(|e| CaptureError::Backend(format!("SCContentFilter::build failed: {e:?}")))?;

        let sc_cfg = SCStreamConfiguration::new()
            .with_width(width)
            .with_height(height)
            .with_pixel_format(PixelFormat::BGRA)
            .with_shows_cursor(config.capture_cursor)
            .with_fps(config.target_fps)
            .with_queue_depth(3);

        let mailbox = FrameMailbox::new();
        let recycler = BufferRecycler::default();
        let mut stream = SCStream::new(&filter, &sc_cfg)
            .map_err(|e| CaptureError::Backend(format!("SCStream::new failed: {e:?}")))?;

        let handler = MacOutputHandler {
            mailbox: mailbox.clone(),
            recycler: recycler.clone(),
            frame_index: Arc::new(AtomicU64::new(0)),
        };
        if let Err(err) = stream.add_output_handler(handler, SCStreamOutputType::Screen) {
            error!(error = ?err, "Failed adding ScreenCaptureKit output handler");
            return Err(CaptureError::Backend(format!("add_output_handler failed: {err:?}")));
        }

        stream
            .start_capture()
            .map_err(|e| CaptureError::Backend(format!("SCStream::start_capture failed: {e:?}")))?;

        Ok(Self {
            width,
            height,
            mailbox,
            recycler,
            stream: Some(stream),
        })
    }

    pub const fn width(&self) -> u32 {
        self.width
    }

    pub const fn height(&self) -> u32 {
        self.height
    }

    pub fn mailbox(&self) -> FrameMailbox<CapturedFrame> {
        self.mailbox.clone()
    }

    pub fn recycler(&self) -> BufferRecycler {
        self.recycler.clone()
    }

    pub fn recycle_buffer(&self, buf: Vec<u8>) {
        self.recycler.recycle(buf);
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.mailbox.close();
        if let Some(stream) = self.stream.take() {
            if let Err(err) = stream.stop_capture() {
                warn!(error = ?err, "Error stopping macOS ScreenCaptureKit stream");
            }
        }
    }
}

impl Drop for ScreenCapturer {
    fn drop(&mut self) {
        self.stop_inner();
    }
}
