//! macOS remote keyboard/mouse injection via CoreGraphics (`CGEvent`).

use crate::macos_keymap::scancode_to_macos_keycode;
use crate::{InputBackend, InputError, MonitorRect};
use oxideplay_proto::{GamepadState, MouseButton};
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::{debug, info};

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

const K_CG_HID_EVENT_TAP: u32 = 0;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
const K_CG_MOUSE_BUTTON_CENTER: u32 = 2;
const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;
const K_CG_SCROLL_EVENT_UNIT_PIXEL: u32 = 0;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut u32,
        display_count: *mut u32,
    ) -> i32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGEventCreateKeyboardEvent(
        source: *const c_void,
        virtual_key: u16,
        key_down: bool,
    ) -> *mut c_void;
    fn CGEventCreateMouseEvent(
        source: *const c_void,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> *mut c_void;
    fn CGEventCreateScrollWheelEvent(
        source: *const c_void,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
    ) -> *mut c_void;
    fn CGEventSetIntegerValueField(event: *mut c_void, field: u32, value: i64);
    fn CGEventPost(tap: u32, event: *mut c_void);
}

/// Queries the target macOS display bounds in CoreGraphics global coordinate space.
pub fn monitor_rect_by_index(index: usize) -> MonitorRect {
    let mut ids = [0u32; 16];
    let mut count: u32 = 0;
    let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if err == 0 && (index as u32) < count {
        let bounds = unsafe { CGDisplayBounds(ids[index]) };
        if bounds.size.width > 0.0 && bounds.size.height > 0.0 {
            return MonitorRect {
                left: bounds.origin.x.round() as i32,
                top: bounds.origin.y.round() as i32,
                width: bounds.size.width.round() as i32,
                height: bounds.size.height.round() as i32,
            };
        }
    }
    MonitorRect {
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
    }
}

/// CoreGraphics HID event injector for macOS hosts (note: virtual Xbox gamepads are not supported on macOS).
pub struct MacosInputBackend {
    monitor: MonitorRect,
    cursor_x: f64,
    cursor_y: f64,
    left_held: bool,
    warned_gamepad: bool,
}

impl MacosInputBackend {
    pub fn new(monitor: MonitorRect) -> Self {
        let cx = f64::from(monitor.left) + f64::from(monitor.width) / 2.0;
        let cy = f64::from(monitor.top) + f64::from(monitor.height) / 2.0;
        Self {
            monitor,
            cursor_x: cx,
            cursor_y: cy,
            left_held: false,
            warned_gamepad: false,
        }
    }

    fn post_and_release(event: *mut c_void) -> Result<(), InputError> {
        if event.is_null() {
            return Err(InputError::Platform("CGEventCreate returned null".to_string()));
        }
        unsafe {
            CGEventPost(K_CG_HID_EVENT_TAP, event);
            CFRelease(event);
        }
        Ok(())
    }
}

impl InputBackend for MacosInputBackend {
    fn send_key(&mut self, scancode: u16, extended: bool, pressed: bool) -> Result<(), InputError> {
        let Some(keycode) = scancode_to_macos_keycode(scancode, extended) else {
            return Ok(());
        };
        let ev = unsafe { CGEventCreateKeyboardEvent(ptr::null(), keycode, pressed) };
        Self::post_and_release(ev)
    }

    fn send_mouse_abs(&mut self, x_norm: u16, y_norm: u16) -> Result<(), InputError> {
        let fx = f64::from(x_norm) / 65535.0;
        let fy = f64::from(y_norm) / 65535.0;
        self.cursor_x = f64::from(self.monitor.left) + fx * f64::from(self.monitor.width.max(1));
        self.cursor_y = f64::from(self.monitor.top) + fy * f64::from(self.monitor.height.max(1));

        let ev_type = if self.left_held {
            K_CG_EVENT_LEFT_MOUSE_DRAGGED
        } else {
            K_CG_EVENT_MOUSE_MOVED
        };
        let ev = unsafe {
            CGEventCreateMouseEvent(
                ptr::null(),
                ev_type,
                CGPoint {
                    x: self.cursor_x,
                    y: self.cursor_y,
                },
                K_CG_MOUSE_BUTTON_LEFT,
            )
        };
        Self::post_and_release(ev)
    }

    fn send_mouse_rel(&mut self, dx: i16, dy: i16) -> Result<(), InputError> {
        let min_x = f64::from(self.monitor.left);
        let max_x = f64::from(self.monitor.left + self.monitor.width.max(1));
        let min_y = f64::from(self.monitor.top);
        let max_y = f64::from(self.monitor.top + self.monitor.height.max(1));

        self.cursor_x = (self.cursor_x + f64::from(dx)).clamp(min_x, max_x);
        self.cursor_y = (self.cursor_y + f64::from(dy)).clamp(min_y, max_y);

        let ev_type = if self.left_held {
            K_CG_EVENT_LEFT_MOUSE_DRAGGED
        } else {
            K_CG_EVENT_MOUSE_MOVED
        };
        let ev = unsafe {
            CGEventCreateMouseEvent(
                ptr::null(),
                ev_type,
                CGPoint {
                    x: self.cursor_x,
                    y: self.cursor_y,
                },
                K_CG_MOUSE_BUTTON_LEFT,
            )
        };
        if ev.is_null() {
            return Err(InputError::Platform("CGEventCreateMouseEvent returned null".to_string()));
        }
        unsafe {
            CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_X, i64::from(dx));
            CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_Y, i64::from(dy));
            CGEventPost(K_CG_HID_EVENT_TAP, ev);
            CFRelease(ev);
        }
        Ok(())
    }

    fn send_mouse_button(&mut self, button: MouseButton, pressed: bool) -> Result<(), InputError> {
        let (ev_type, cg_btn) = match button {
            MouseButton::Left => {
                self.left_held = pressed;
                (
                    if pressed {
                        K_CG_EVENT_LEFT_MOUSE_DOWN
                    } else {
                        K_CG_EVENT_LEFT_MOUSE_UP
                    },
                    K_CG_MOUSE_BUTTON_LEFT,
                )
            }
            MouseButton::Right => (
                if pressed {
                    K_CG_EVENT_RIGHT_MOUSE_DOWN
                } else {
                    K_CG_EVENT_RIGHT_MOUSE_UP
                },
                K_CG_MOUSE_BUTTON_RIGHT,
            ),
            MouseButton::Middle => (
                if pressed {
                    K_CG_EVENT_OTHER_MOUSE_DOWN
                } else {
                    K_CG_EVENT_OTHER_MOUSE_UP
                },
                K_CG_MOUSE_BUTTON_CENTER,
            ),
            MouseButton::Back => (
                if pressed {
                    K_CG_EVENT_OTHER_MOUSE_DOWN
                } else {
                    K_CG_EVENT_OTHER_MOUSE_UP
                },
                3,
            ),
            MouseButton::Forward => (
                if pressed {
                    K_CG_EVENT_OTHER_MOUSE_DOWN
                } else {
                    K_CG_EVENT_OTHER_MOUSE_UP
                },
                4,
            ),
        };
        let ev = unsafe {
            CGEventCreateMouseEvent(
                ptr::null(),
                ev_type,
                CGPoint {
                    x: self.cursor_x,
                    y: self.cursor_y,
                },
                cg_btn,
            )
        };
        Self::post_and_release(ev)
    }

    fn send_mouse_wheel(&mut self, delta_x: i16, delta_y: i16) -> Result<(), InputError> {
        let px_y = (i32::from(delta_y) / 120) * 16;
        let px_x = (i32::from(delta_x) / 120) * 16;
        let ev = unsafe {
            CGEventCreateScrollWheelEvent(
                ptr::null(),
                K_CG_SCROLL_EVENT_UNIT_PIXEL,
                2,
                px_y,
                px_x,
            )
        };
        Self::post_and_release(ev)
    }

    fn send_gamepad(&mut self, _state: GamepadState) -> Result<(), InputError> {
        if !self.warned_gamepad {
            self.warned_gamepad = true;
            debug!("Virtual gamepad forwarding is Windows-only; ignoring gamepad events on macOS host");
        }
        Ok(())
    }

    fn disconnect_gamepad(&mut self, _pad_index: u8) -> Result<(), InputError> {
        Ok(())
    }
}

/// Stub emergency kill-switch guard for macOS hosts (Windows uses `RegisterHotKey`).
pub struct EmergencyHotkeyGuard {
    triggered: Arc<AtomicBool>,
}

impl EmergencyHotkeyGuard {
    pub fn start() -> Result<Self, InputError> {
        info!("Host GUI stop button / Ctrl+C active on macOS (global hotkey guard is Windows-only)");
        Ok(Self {
            triggered: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn take_triggered(&self) -> bool {
        self.triggered.swap(false, Ordering::AcqRel)
    }

    pub fn stop(&self) {}
}
