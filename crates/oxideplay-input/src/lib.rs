//! Remote keyboard & mouse injection, safety filtering, Dead-Man Switch, and emergency kill-switch.

pub mod client_gamepad;
#[cfg(windows)]
pub mod gamepad;
#[cfg(windows)]
pub mod hotkey;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod macos_keymap;
pub mod state;
#[cfg(windows)]
pub mod win32;

pub use client_gamepad::ClientGamepadReader;
#[cfg(windows)]
pub use gamepad::VigemGamepadManager;
#[cfg(windows)]
pub use hotkey::EmergencyHotkeyGuard;
#[cfg(windows)]
pub use win32::{monitor_rect_by_index, Win32InputBackend as PlatformInputBackend, Win32InputBackend};

#[cfg(target_os = "macos")]
pub use macos::{monitor_rect_by_index, EmergencyHotkeyGuard, MacosInputBackend as PlatformInputBackend};

pub use state::{InputInjector, MockInputBackend, RecordedInput};

use oxideplay_proto::{GamepadState, MouseButton};
use thiserror::Error;

/// Rectangle of a target monitor in OS desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorRect {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

/// Errors produced by input injection or emergency hotkey registration.
#[derive(Debug, Error)]
pub enum InputError {
    #[cfg(windows)]
    #[error("Win32 SendInput failed ({context}): {source}")]
    Win32 {
        context: &'static str,
        #[source]
        source: windows::core::Error,
    },
    #[error("platform input failed: {0}")]
    Platform(String),
    #[error("failed to spawn hotkey thread: {0}")]
    Thread(#[from] std::io::Error),
    #[error("gamepad error: {0}")]
    Gamepad(String),
}

/// Backend abstraction allowing real Win32 injection or deterministic unit-test recording.
pub trait InputBackend: Send {
    fn send_key(&mut self, scancode: u16, extended: bool, pressed: bool) -> Result<(), InputError>;
    fn send_mouse_abs(&mut self, x_norm: u16, y_norm: u16) -> Result<(), InputError>;
    fn send_mouse_rel(&mut self, dx: i16, dy: i16) -> Result<(), InputError>;
    fn send_mouse_button(&mut self, button: MouseButton, pressed: bool) -> Result<(), InputError>;
    fn send_mouse_wheel(&mut self, delta_x: i16, delta_y: i16) -> Result<(), InputError>;
    fn send_gamepad(&mut self, state: GamepadState) -> Result<(), InputError>;
    fn disconnect_gamepad(&mut self, pad_index: u8) -> Result<(), InputError>;
}
