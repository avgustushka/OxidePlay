//! Host-side global emergency kill-switch (`Ctrl+Alt+Shift+Esc`) with RAII cleanup.

use crate::InputError;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tracing::{debug, warn};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, VK_CONTROL, VK_ESCAPE, VK_MENU, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, MSG, PM_REMOVE, WM_HOTKEY};

const EMERGENCY_HOTKEY_ID: i32 = 0x4F58; // 'OX'

/// Registers `Ctrl+Alt+Shift+Esc` globally on Windows and flips `triggered` when pressed.
pub struct EmergencyHotkeyGuard {
    triggered: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl EmergencyHotkeyGuard {
    /// Starts monitoring `Ctrl+Alt+Shift+Esc` on a dedicated background thread.
    pub fn start() -> Result<Self, InputError> {
        let triggered = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));

        let t_trig = Arc::clone(&triggered);
        let t_stop = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("oxideplay-killswitch".to_string())
            .spawn(move || {
                run_hotkey_loop(t_trig, t_stop);
            })?;

        Ok(Self {
            triggered,
            stop,
            thread: Some(handle),
        })
    }

    /// Returns `true` if the emergency kill-switch has been pressed, and optionally resets it.
    pub fn take_triggered(&self) -> bool {
        self.triggered.swap(false, Ordering::AcqRel)
    }

    /// Returns `true` if currently triggered without clearing the flag.
    pub fn is_triggered(&self) -> bool {
        self.triggered.load(Ordering::Acquire)
    }
}

impl Drop for EmergencyHotkeyGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_hotkey_loop(triggered: Arc<AtomicBool>, stop: Arc<AtomicBool>) {
    let modifiers = MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT;
    let registered = unsafe {
        RegisterHotKey(None, EMERGENCY_HOTKEY_ID, modifiers, u32::from(VK_ESCAPE.0))
    }
    .is_ok();

    if registered {
        debug!("Registered global emergency hotkey Ctrl+Alt+Shift+Esc");
    } else {
        warn!("RegisterHotKey(Ctrl+Alt+Shift+Esc) unavailable; using GetAsyncKeyState polling fallback");
    }

    let mut msg = MSG::default();
    let mut was_down = false;

    while !stop.load(Ordering::Acquire) {
        if registered {
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                if msg.message == WM_HOTKEY && msg.wParam.0 == EMERGENCY_HOTKEY_ID as usize {
                    warn!("Emergency kill-switch hotkey pressed!");
                    triggered.store(true, Ordering::Release);
                }
            }
        } else {
            let is_down = is_emergency_combo_down();
            if is_down && !was_down {
                warn!("Emergency kill-switch hotkey pressed (poll)!");
                triggered.store(true, Ordering::Release);
            }
            was_down = is_down;
        }
        thread::sleep(Duration::from_millis(25));
    }

    if registered {
        unsafe {
            let _ = UnregisterHotKey(None, EMERGENCY_HOTKEY_ID);
        }
    }
}

fn is_emergency_combo_down() -> bool {
    let down = |vk: u16| -> bool { (unsafe { GetAsyncKeyState(i32::from(vk)) } as u16 & 0x8000) != 0 };
    down(VK_CONTROL.0) && down(VK_MENU.0) && down(VK_SHIFT.0) && down(VK_ESCAPE.0)
}
