//! Windows `SendInput` backend and monitor virtual-desktop coordinate mapping.

use crate::gamepad::VigemGamepadManager;
use crate::{InputBackend, InputError, MonitorRect};
use oxideplay_proto::{GamepadState, MouseButton};
use std::mem::size_of;
use windows::Win32::Foundation::{BOOL, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, XBUTTON1, XBUTTON2,
};

/// Queries the virtual-desktop bounding rectangle for monitor `index` (`0` = primary/first).
pub fn monitor_rect_by_index(index: usize) -> MonitorRect {
    let mut rects: Vec<MonitorRect> = Vec::new();
    let ptr = (&mut rects as *mut Vec<MonitorRect>) as isize;
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(enum_monitor_proc), LPARAM(ptr));
    }

    if let Some(r) = rects.get(index) {
        return *r;
    }
    if let Some(first) = rects.first() {
        return *first;
    }

    MonitorRect {
        left: 0,
        top: 0,
        width: unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1),
        height: unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(1),
    }
}

unsafe extern "system" fn enum_monitor_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let rects = &mut *(data.0 as *mut Vec<MonitorRect>);
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(hmon, &mut info).as_bool() {
        let r = info.rcMonitor;
        let width = (r.right - r.left).max(1);
        let height = (r.bottom - r.top).max(1);
        rects.push(MonitorRect {
            left: r.left,
            top: r.top,
            width,
            height,
        });
    }
    BOOL(1)
}

/// Maps normalized `0..=65535` monitor-relative coordinates onto `0..=65535` virtual-desktop coordinates.
pub fn map_monitor_norm_to_virtual(
    x_norm: u16,
    y_norm: u16,
    mon: MonitorRect,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> (i32, i32) {
    let vw = vw.max(1) as f64;
    let vh = vh.max(1) as f64;
    let px = f64::from(mon.left) + (f64::from(x_norm) / 65535.0) * f64::from(mon.width.max(1));
    let py = f64::from(mon.top) + (f64::from(y_norm) / 65535.0) * f64::from(mon.height.max(1));

    let vdx = (((px - f64::from(vx)) / vw) * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as i32;
    let vdy = (((py - f64::from(vy)) / vh) * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as i32;
    (vdx, vdy)
}

/// Windows `SendInput` + ViGEmBus-backed [`InputBackend`].
pub struct Win32InputBackend {
    monitor: MonitorRect,
    gamepad: VigemGamepadManager,
}

impl Win32InputBackend {
    /// Creates a Win32 input backend targeting `monitor`.
    pub fn new(monitor: MonitorRect) -> Self {
        Self {
            monitor,
            gamepad: VigemGamepadManager::new(),
        }
    }

    fn send_one(input: INPUT, context: &'static str) -> Result<(), InputError> {
        let sent = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
        if sent == 0 {
            return Err(InputError::Win32 {
                context,
                source: windows::core::Error::from_win32(),
            });
        }
        Ok(())
    }
}

impl InputBackend for Win32InputBackend {
    fn send_key(&mut self, scancode: u16, extended: bool, pressed: bool) -> Result<(), InputError> {
        let mut flags = KEYEVENTF_SCANCODE;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !pressed {
            flags |= KEYEVENTF_KEYUP;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: scancode,
                    dwFlags: KEYBD_EVENT_FLAGS(flags.0),
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        Self::send_one(input, "SendInput(keyboard)")
    }

    fn send_mouse_abs(&mut self, x_norm: u16, y_norm: u16) -> Result<(), InputError> {
        let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
        let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };

        let (dx, dy) = map_monitor_norm_to_virtual(x_norm, y_norm, self.monitor, vx, vy, vw, vh);
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        Self::send_one(input, "SendInput(mouse_abs)")
    }

    fn send_mouse_rel(&mut self, dx: i16, dy: i16) -> Result<(), InputError> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: i32::from(dx),
                    dy: i32::from(dy),
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        Self::send_one(input, "SendInput(mouse_rel)")
    }

    fn send_mouse_button(&mut self, button: MouseButton, pressed: bool) -> Result<(), InputError> {
        let (flags, mouse_data): (MOUSE_EVENT_FLAGS, u32) = match (button, pressed) {
            (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, u32::from(XBUTTON1)),
            (MouseButton::Back, false) => (MOUSEEVENTF_XUP, u32::from(XBUTTON1)),
            (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, u32::from(XBUTTON2)),
            (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, u32::from(XBUTTON2)),
        };

        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        Self::send_one(input, "SendInput(mouse_button)")
    }

    fn send_mouse_wheel(&mut self, delta_x: i16, delta_y: i16) -> Result<(), InputError> {
        if delta_y != 0 {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: i32::from(delta_y) as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            Self::send_one(input, "SendInput(mouse_wheel_v)")?;
        }
        if delta_x != 0 {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: i32::from(delta_x) as u32,
                        dwFlags: MOUSEEVENTF_HWHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            Self::send_one(input, "SendInput(mouse_wheel_h)")?;
        }
        Ok(())
    }

    fn send_gamepad(&mut self, state: GamepadState) -> Result<(), InputError> {
        self.gamepad.update(state)
    }

    fn disconnect_gamepad(&mut self, pad_index: u8) -> Result<(), InputError> {
        self.gamepad.disconnect(pad_index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_desktop_mapping_handles_multi_monitor_offsets() {
        let secondary = MonitorRect {
            left: 1920,
            top: 0,
            width: 1920,
            height: 1080,
        };
        // Virtual screen covers 2 monitors side-by-side (3840x1080).
        let (x0, y0) = map_monitor_norm_to_virtual(0, 0, secondary, 0, 0, 3840, 1080);
        let (x1, y1) = map_monitor_norm_to_virtual(65535, 65535, secondary, 0, 0, 3840, 1080);
        assert!((x0 - 32768).abs() <= 2, "x0={x0}");
        assert_eq!(y0, 0);
        assert_eq!(x1, 65535);
        assert_eq!(y1, 65535);
    }
}
