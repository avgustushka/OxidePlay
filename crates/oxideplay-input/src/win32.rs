//! Windows `SendInput` backend and monitor virtual-desktop coordinate mapping.

use crate::gamepad::VigemGamepadManager;
use crate::{InputBackend, InputError, MonitorRect};
use oxideplay_proto::{GamepadState, MouseButton};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;
use tracing::{debug, warn};
use windows::core::w;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT, WPARAM};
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
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE,
    RAWINPUTHEADER, RIDEV_INPUTSINK, RID_INPUT, RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, GetSystemMetrics, PostMessageW,
    HWND_MESSAGE, MSG, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_INPUT,
    XBUTTON1, XBUTTON2,
};

const HOST_MOUSE_YIELD_MS: u64 = 400;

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

/// Non-blocking Win32 Raw Input observer tracking real hardware mouse activity on the host.
///
/// Synthetic `SendInput` events arrive with a null `hDevice` handle, and game cursor warps via
/// `SetCursorPos` generate no `WM_INPUT` at all, letting us prioritize physical host mouse motion
/// cleanly without cursor tug-of-war.
struct PhysicalMouseTracker {
    origin: Instant,
    last_phys_move_ms: Arc<AtomicU64>,
    hwnd_raw: Arc<AtomicIsize>,
    thread: Option<JoinHandle<()>>,
}

impl PhysicalMouseTracker {
    fn new() -> Self {
        let origin = Instant::now();
        let last_phys_move_ms = Arc::new(AtomicU64::new(0));
        let hwnd_raw = Arc::new(AtomicIsize::new(0));

        let t_move = Arc::clone(&last_phys_move_ms);
        let t_hwnd = Arc::clone(&hwnd_raw);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<bool>(1);

        let thread = match thread::Builder::new()
            .name("oxideplay-host-mouse-mon".to_string())
            .spawn(move || {
                run_physical_mouse_loop(origin, t_move, t_hwnd, ready_tx);
            }) {
            Ok(h) => {
                let _ = ready_rx.recv();
                Some(h)
            }
            Err(err) => {
                warn!(error = %err, "Failed to spawn host physical mouse tracker thread");
                None
            }
        };

        Self {
            origin,
            last_phys_move_ms,
            hwnd_raw,
            thread,
        }
    }

    fn is_host_mouse_active(&self, yield_ms: u64) -> bool {
        let last = self.last_phys_move_ms.load(Ordering::Acquire);
        if last == 0 {
            return false;
        }
        let now_ms = self.origin.elapsed().as_millis().max(1) as u64;
        now_ms.saturating_sub(last) < yield_ms
    }
}

impl Drop for PhysicalMouseTracker {
    fn drop(&mut self) {
        let raw = self.hwnd_raw.swap(0, Ordering::AcqRel);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(HWND(raw as *mut c_void), WM_APP, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_physical_mouse_loop(
    origin: Instant,
    last_phys_move_ms: Arc<AtomicU64>,
    hwnd_raw: Arc<AtomicIsize>,
    ready_tx: mpsc::SyncSender<bool>,
) {
    let hwnd = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            None,
            None,
        )
    } {
        Ok(h) if !h.0.is_null() => h,
        Ok(_) => {
            warn!("CreateWindowExW(HWND_MESSAGE) returned null HWND for Raw Input mouse tracker");
            let _ = ready_tx.send(false);
            return;
        }
        Err(err) => {
            warn!(error = %err, "Failed to create HWND_MESSAGE for Raw Input mouse tracker");
            let _ = ready_tx.send(false);
            return;
        }
    };

    let rid = RAWINPUTDEVICE {
        usUsagePage: 0x01, // HID_USAGE_PAGE_GENERIC
        usUsage: 0x02,     // HID_USAGE_GENERIC_MOUSE
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    };

    if let Err(err) = unsafe { RegisterRawInputDevices(&[rid], size_of::<RAWINPUTDEVICE>() as u32) } {
        warn!(error = %err, "RegisterRawInputDevices(mouse) failed; physical mouse yield disabled");
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        let _ = ready_tx.send(false);
        return;
    }

    hwnd_raw.store(hwnd.0 as isize, Ordering::Release);
    let _ = ready_tx.send(true);
    debug!("Started host physical mouse Raw Input priority tracker");

    let mut msg = MSG::default();
    loop {
        let res = unsafe { GetMessageW(&mut msg, None, 0, 0) }.0;
        if res <= 0 || msg.message == WM_APP {
            break;
        }
        if msg.message == WM_INPUT {
            let mut raw = RAWINPUT::default();
            let mut size = size_of::<RAWINPUT>() as u32;
            let bytes = unsafe {
                GetRawInputData(
                    HRAWINPUT(msg.lParam.0 as *mut c_void),
                    RID_INPUT,
                    Some((&mut raw as *mut RAWINPUT).cast::<c_void>()),
                    &mut size,
                    size_of::<RAWINPUTHEADER>() as u32,
                )
            };
            if bytes != u32::MAX && raw.header.dwType == RIM_TYPEMOUSE.0 && !raw.header.hDevice.is_invalid() {
                let mouse = unsafe { raw.data.mouse };
                if mouse.lLastX != 0 || mouse.lLastY != 0 {
                    let ms = origin.elapsed().as_millis().max(1) as u64;
                    last_phys_move_ms.store(ms, Ordering::Release);
                }
            }
        }
        unsafe {
            let _ = DispatchMessageW(&msg);
        }
    }

    hwnd_raw.store(0, Ordering::Release);
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

/// Windows `SendInput` + ViGEmBus-backed [`InputBackend`].
pub struct Win32InputBackend {
    monitor: MonitorRect,
    gamepad: VigemGamepadManager,
    physical_mouse: PhysicalMouseTracker,
}

impl Win32InputBackend {
    /// Creates a Win32 input backend targeting `monitor`.
    pub fn new(monitor: MonitorRect) -> Self {
        Self {
            monitor,
            gamepad: VigemGamepadManager::new(),
            physical_mouse: PhysicalMouseTracker::new(),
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
        if self.physical_mouse.is_host_mouse_active(HOST_MOUSE_YIELD_MS) {
            return Ok(());
        }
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
        if self.physical_mouse.is_host_mouse_active(HOST_MOUSE_YIELD_MS) {
            return Ok(());
        }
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

    #[test]
    fn physical_mouse_tracker_starts_idle_and_drops_cleanly() {
        let tracker = PhysicalMouseTracker::new();
        assert!(!tracker.is_host_mouse_active(HOST_MOUSE_YIELD_MS));
        drop(tracker);
    }
}
