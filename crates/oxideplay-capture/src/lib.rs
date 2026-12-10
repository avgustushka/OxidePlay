//! Low-latency cross-platform screen capture (Windows Graphics Capture & macOS ScreenCaptureKit).

pub mod mailbox;
#[cfg(target_os = "macos")]
mod macos_capture;

pub use mailbox::FrameMailbox;
#[cfg(target_os = "macos")]
pub use macos_capture::{list_monitors, ScreenCapturer};

use std::sync::{Arc, Mutex};
use std::time::Instant;
#[cfg(windows)]
use std::time::Duration;
use thiserror::Error;
#[cfg(windows)]
use tracing::{debug, info, warn};
#[cfg(windows)]
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
#[cfg(windows)]
use windows_capture::frame::Frame;
#[cfg(windows)]
use windows_capture::graphics_capture_api::InternalCaptureControl;
#[cfg(windows)]
use windows_capture::monitor::Monitor;
#[cfg(windows)]
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};

/// Raw BGRA8 frame delivered from the capture session.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub bgra: Vec<u8>,
    pub captured_at: Instant,
    pub frame_index: u64,
}

/// Configuration for [`ScreenCapturer`].
#[derive(Debug, Clone, Copy)]
pub struct CaptureConfig {
    pub monitor_index: usize,
    pub target_fps: u32,
    pub capture_cursor: bool,
}

/// Metadata describing an available display monitor for capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    pub index: usize,
    pub name: String,
    pub width: u32,
    pub height: u32,
}

/// Enumerates active display monitors with human-readable names and dimensions.
#[cfg(windows)]
pub fn list_monitors() -> Vec<MonitorInfo> {
    let mut out = Vec::new();
    if let Ok(monitors) = Monitor::enumerate() {
        for (idx, mon) in monitors.into_iter().enumerate() {
            let name = mon.name().unwrap_or_else(|_| format!("Display {}", idx + 1));
            let width = mon.width().unwrap_or(0);
            let height = mon.height().unwrap_or(0);
            if width > 0 && height > 0 {
                out.push(MonitorInfo {
                    index: idx,
                    name,
                    width,
                    height,
                });
            }
        }
    }
    if out.is_empty() {
        if let Ok(primary) = Monitor::primary() {
            let name = primary.name().unwrap_or_else(|_| "Primary Display".to_string());
            let width = primary.width().unwrap_or(1920);
            let height = primary.height().unwrap_or(1080);
            out.push(MonitorInfo {
                index: 0,
                name,
                width,
                height,
            });
        }
    }
    out
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            monitor_index: 0,
            target_fps: 60,
            capture_cursor: true,
        }
    }
}

/// Errors returned by screen capture initialization or runtime.
#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("monitor index {0} not found")]
    MonitorNotFound(usize),
    #[error("invalid monitor dimensions: {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },
    #[error("target fps must be greater than zero")]
    InvalidFps,
    #[error("windows capture error: {0}")]
    Backend(String),
}

const MAX_POOLED_BGRA_BUFFERS: usize = 3;

/// Cloneable handle allowing downstream consumers to return consumed BGRA buffers for zero-alloc reuse.
#[derive(Clone, Default)]
pub struct BufferRecycler {
    pool: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl BufferRecycler {
    /// Takes a pooled buffer (reusing its heap allocation) or returns an empty `Vec`.
    fn take_or_empty(&self) -> Vec<u8> {
        if let Ok(mut guard) = self.pool.lock() {
            if let Some(buf) = guard.pop() {
                return buf;
            }
        }
        Vec::new()
    }

    /// Returns `buf` to the bounded pool (`<= 3` buffers) so capture avoids per-frame allocations.
    pub fn recycle(&self, mut buf: Vec<u8>) {
        if buf.capacity() == 0 {
            return;
        }
        buf.clear();
        if let Ok(mut guard) = self.pool.lock() {
            if guard.len() < MAX_POOLED_BGRA_BUFFERS {
                guard.push(buf);
            }
        }
    }
}

#[cfg(windows)]
struct HandlerFlags {
    mailbox: FrameMailbox<CapturedFrame>,
    recycler: BufferRecycler,
}

#[cfg(windows)]
struct CaptureHandler {
    mailbox: FrameMailbox<CapturedFrame>,
    recycler: BufferRecycler,
    frame_index: u64,
    scratch: Vec<u8>,
}

#[cfg(windows)]
impl GraphicsCaptureApiHandler for CaptureHandler {
    type Flags = HandlerFlags;
    type Error = CaptureError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            mailbox: ctx.flags.mailbox,
            recycler: ctx.flags.recycler,
            frame_index: 0,
            scratch: Vec::new(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.mailbox.is_closed() {
            capture_control.stop();
            return Ok(());
        }

        let captured_at = Instant::now();
        let buffer = frame
            .buffer()
            .map_err(|e| CaptureError::Backend(e.to_string()))?;
        let width = buffer.width();
        let height = buffer.height();
        if width == 0 || height == 0 {
            return Ok(());
        }

        let nopad = buffer.as_nopadding_buffer(&mut self.scratch);
        let stride = (width as usize) * 4;
        let expected = stride * (height as usize);
        if nopad.len() < expected {
            return Err(CaptureError::Backend(format!(
                "short capture buffer: expected {expected}, got {}",
                nopad.len()
            )));
        }

        let mut bgra = self.recycler.take_or_empty();
        bgra.resize(expected, 0);
        bgra.copy_from_slice(&nopad[..expected]);

        let idx = self.frame_index;
        self.frame_index = self.frame_index.saturating_add(1);

        let (_, evicted) = self.mailbox.push_returning_evicted(CapturedFrame {
            width,
            height,
            stride,
            bgra,
            captured_at,
            frame_index: idx,
        });
        if let Some(old) = evicted {
            self.recycler.recycle(old.bgra);
        }

        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        debug!("WGC capture session closed");
        self.mailbox.close();
        Ok(())
    }
}

/// Active screen capture session pushing latest frames into a [`FrameMailbox`].
#[cfg(windows)]
pub struct ScreenCapturer {
    width: u32,
    height: u32,
    mailbox: FrameMailbox<CapturedFrame>,
    recycler: BufferRecycler,
    control: Option<CaptureControl<CaptureHandler, CaptureError>>,
}

#[cfg(windows)]
impl ScreenCapturer {
    /// Starts non-blocking WGC capture on the configured monitor.
    pub fn start(config: CaptureConfig) -> Result<Self, CaptureError> {
        if config.target_fps == 0 {
            return Err(CaptureError::InvalidFps);
        }

        let monitor = select_monitor(config.monitor_index)?;
        let width = monitor
            .width()
            .map_err(|e| CaptureError::Backend(e.to_string()))?;
        let height = monitor
            .height()
            .map_err(|e| CaptureError::Backend(e.to_string()))?;
        if width == 0 || height == 0 {
            return Err(CaptureError::InvalidDimensions { width, height });
        }

        let name = monitor.name().unwrap_or_else(|_| "Monitor".to_string());
        info!(
            monitor = %name,
            width,
            height,
            target_fps = config.target_fps,
            "Starting WGC screen capture"
        );

        let mailbox = FrameMailbox::new();
        let recycler = BufferRecycler::default();
        let interval = Duration::from_secs_f64(1.0 / f64::from(config.target_fps));
        let cursor = if config.capture_cursor {
            CursorCaptureSettings::WithCursor
        } else {
            CursorCaptureSettings::WithoutCursor
        };

        let attempts = [
            (
                DrawBorderSettings::WithoutBorder,
                MinimumUpdateIntervalSettings::Custom(interval),
            ),
            (
                DrawBorderSettings::Default,
                MinimumUpdateIntervalSettings::Custom(interval),
            ),
            (
                DrawBorderSettings::Default,
                MinimumUpdateIntervalSettings::Default,
            ),
        ];

        let mut control = None;
        let mut last_err = None;
        for (border, min_interval) in attempts {
            let mon = select_monitor(config.monitor_index)?;
            let settings = Settings::new(
                mon,
                cursor,
                border,
                SecondaryWindowSettings::Default,
                min_interval,
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                HandlerFlags {
                    mailbox: mailbox.clone(),
                    recycler: recycler.clone(),
                },
            );
            match CaptureHandler::start_free_threaded(settings) {
                Ok(ctrl) => {
                    control = Some(ctrl);
                    break;
                }
                Err(err) => {
                    debug!(error = %err, "WGC start attempt failed, retrying with compatible settings");
                    last_err = Some(CaptureError::Backend(err.to_string()));
                }
            }
        }

        let control = match control {
            Some(c) => c,
            None => {
                return Err(last_err.unwrap_or_else(|| {
                    CaptureError::Backend("failed to start WGC capture".to_string())
                }));
            }
        };

        Ok(Self {
            width,
            height,
            mailbox,
            recycler,
            control: Some(control),
        })
    }

    /// Returns the captured monitor width in pixels.
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Returns the captured monitor height in pixels.
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Returns a clone of the mailbox receiving captured frames.
    pub fn mailbox(&self) -> FrameMailbox<CapturedFrame> {
        self.mailbox.clone()
    }

    /// Returns a cloneable [`BufferRecycler`] for returning consumed `CapturedFrame::bgra` buffers.
    pub fn recycler(&self) -> BufferRecycler {
        self.recycler.clone()
    }

    /// Returns a consumed `CapturedFrame::bgra` allocation back into the capture pool.
    pub fn recycle_buffer(&self, buf: Vec<u8>) {
        self.recycler.recycle(buf);
    }

    /// Stops capture gracefully and waits for the background capture thread to exit.
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.mailbox.close();
        if let Some(ctrl) = self.control.take() {
            if let Err(err) = ctrl.stop() {
                warn!(error = %err, "Error stopping WGC capture control");
            }
        }
    }
}

#[cfg(windows)]
impl Drop for ScreenCapturer {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

#[cfg(windows)]
fn select_monitor(index: usize) -> Result<Monitor, CaptureError> {
    if index == 0 {
        return Monitor::primary().map_err(|e| CaptureError::Backend(e.to_string()));
    }
    let monitors = Monitor::enumerate().map_err(|e| CaptureError::Backend(e.to_string()))?;
    monitors
        .into_iter()
        .nth(index)
        .ok_or(CaptureError::MonitorNotFound(index))
}

/// Generates a deterministic synthetic BGRA8 frame for tests without display capture.
pub fn generate_synthetic_bgra(width: u32, height: u32, frame_idx: u64) -> CapturedFrame {
    let stride = (width as usize) * 4;
    let mut bgra = vec![0u8; stride * (height as usize)];
    let shift = (frame_idx * 5) as u32;
    for y in 0..height {
        let row = &mut bgra[(y as usize) * stride..((y as usize) + 1) * stride];
        for x in 0..width {
            let off = (x as usize) * 4;
            let b = ((x + shift) & 0xFF) as u8;
            let g = ((y + shift / 2) & 0xFF) as u8;
            let r = (((x ^ y) + shift) & 0xFF) as u8;
            row[off] = b;
            row[off + 1] = g;
            row[off + 2] = r;
            row[off + 3] = 255;
        }
    }
    CapturedFrame {
        width,
        height,
        stride,
        bgra,
        captured_at: Instant::now(),
        frame_index: frame_idx,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_bgra_has_expected_layout() {
        let f = generate_synthetic_bgra(64, 32, 3);
        assert_eq!(f.stride, 256);
        assert_eq!(f.bgra.len(), 256 * 32);
        assert_eq!(f.bgra[3], 255);
    }

    #[test]
    fn list_monitors_returns_valid_entries() {
        let mons = list_monitors();
        for mon in &mons {
            assert!(mon.width > 0 && mon.height > 0);
            assert!(!mon.name.is_empty());
        }
    }

    #[test]
    fn buffer_recycler_reuses_capacity_and_caps_pool() {
        let recycler = BufferRecycler::default();
        for i in 0..5 {
            let b = Vec::with_capacity(1024 + i * 16);
            recycler.recycle(b);
        }
        let mut popped_caps = Vec::new();
        for _ in 0..5 {
            popped_caps.push(recycler.take_or_empty().capacity());
        }
        // Only up to MAX_POOLED_BGRA_BUFFERS (3) buffers were retained.
        assert!(popped_caps[0] >= 1024);
        assert!(popped_caps[1] >= 1024);
        assert!(popped_caps[2] >= 1024);
        assert_eq!(popped_caps[3], 0);
        assert_eq!(popped_caps[4], 0);
    }
}
