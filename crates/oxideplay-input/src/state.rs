//! Stateful input injector with permission checks, combo filtering, Dead-Man Switch, and RAII cleanup.

use crate::{InputBackend, InputError};
use oxideplay_proto::{
    GamepadState, InputEvent, InputPermissions, MouseButton, MAX_GAMEPAD_SLOTS,
};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use tracing::{debug, warn};

const MAX_HELD_KEYS: usize = 32;

// Windows Set 1 scan codes for dangerous host combo filtering.
const SC_ESC: u16 = 0x01;
const SC_CTRL: u16 = 0x1D;
const SC_LSHIFT: u16 = 0x2A;
const SC_RSHIFT: u16 = 0x36;
const SC_ALT: u16 = 0x38;
const SC_DELETE: u16 = 0x53;

/// Recorded input action emitted by [`MockInputBackend`] in tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordedInput {
    Key {
        scancode: u16,
        extended: bool,
        pressed: bool,
    },
    MouseAbs {
        x_norm: u16,
        y_norm: u16,
    },
    MouseRel {
        dx: i16,
        dy: i16,
    },
    MouseButton {
        button: MouseButton,
        pressed: bool,
    },
    MouseWheel {
        delta_x: i16,
        delta_y: i16,
    },
    Gamepad(GamepadState),
    GamepadDisconnect(u8),
}

/// In-memory [`InputBackend`] for automated tests without touching OS input state.
#[derive(Debug, Default)]
pub struct MockInputBackend {
    pub events: Vec<RecordedInput>,
}

impl InputBackend for MockInputBackend {
    fn send_key(&mut self, scancode: u16, extended: bool, pressed: bool) -> Result<(), InputError> {
        self.events.push(RecordedInput::Key {
            scancode,
            extended,
            pressed,
        });
        Ok(())
    }

    fn send_mouse_abs(&mut self, x_norm: u16, y_norm: u16) -> Result<(), InputError> {
        self.events.push(RecordedInput::MouseAbs { x_norm, y_norm });
        Ok(())
    }

    fn send_mouse_rel(&mut self, dx: i16, dy: i16) -> Result<(), InputError> {
        self.events.push(RecordedInput::MouseRel { dx, dy });
        Ok(())
    }

    fn send_mouse_button(&mut self, button: MouseButton, pressed: bool) -> Result<(), InputError> {
        self.events
            .push(RecordedInput::MouseButton { button, pressed });
        Ok(())
    }

    fn send_mouse_wheel(&mut self, delta_x: i16, delta_y: i16) -> Result<(), InputError> {
        self.events
            .push(RecordedInput::MouseWheel { delta_x, delta_y });
        Ok(())
    }

    fn send_gamepad(&mut self, state: GamepadState) -> Result<(), InputError> {
        self.events.push(RecordedInput::Gamepad(state));
        Ok(())
    }

    fn disconnect_gamepad(&mut self, pad_index: u8) -> Result<(), InputError> {
        self.events
            .push(RecordedInput::GamepadDisconnect(pad_index));
        Ok(())
    }
}

/// Safe remote input state machine enforcing permissions, combo filtering, and Dead-Man Switch.
pub struct InputInjector<B: InputBackend> {
    backend: B,
    permissions: InputPermissions,
    pressed_keys: HashSet<(u16, bool)>,
    pressed_buttons: HashSet<MouseButton>,
    active_gamepads: [bool; MAX_GAMEPAD_SLOTS as usize],
    non_neutral_gamepads: [bool; MAX_GAMEPAD_SLOTS as usize],
    last_peer_alive: Instant,
    deadman_timeout: Duration,
}

impl<B: InputBackend> InputInjector<B> {
    /// Creates a new injector with `permissions` and `deadman_timeout`.
    pub fn new(backend: B, permissions: InputPermissions, deadman_timeout: Duration) -> Self {
        Self {
            backend,
            permissions,
            pressed_keys: HashSet::new(),
            pressed_buttons: HashSet::new(),
            active_gamepads: [false; MAX_GAMEPAD_SLOTS as usize],
            non_neutral_gamepads: [false; MAX_GAMEPAD_SLOTS as usize],
            last_peer_alive: Instant::now(),
            deadman_timeout,
        }
    }

    /// Returns a reference to the underlying backend.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Returns current active permissions.
    pub const fn permissions(&self) -> InputPermissions {
        self.permissions
    }

    /// Updates permissions and immediately releases any held inputs whose permission was revoked.
    pub fn set_permissions(&mut self, new_perms: InputPermissions) {
        if !new_perms.allow_keyboard {
            self.release_all_keys();
        }
        if !new_perms.allow_mouse {
            self.release_all_buttons();
        }
        if !new_perms.allow_gamepad {
            self.release_all_gamepads();
            self.disconnect_all_gamepads();
        }
        self.permissions = new_perms;
    }

    /// Refreshes the peer liveness timestamp (call on `Ping` or incoming `Input`).
    pub fn touch_peer_alive(&mut self, now: Instant) {
        self.last_peer_alive = now;
    }

    /// Returns `true` if any key, mouse button, or gamepad control is currently held down.
    pub fn has_held_inputs(&self) -> bool {
        !self.pressed_keys.is_empty()
            || !self.pressed_buttons.is_empty()
            || self.non_neutral_gamepads.iter().any(|&v| v)
    }

    /// Processes a remote [`InputEvent`] if permitted and safe.
    pub fn handle_event(&mut self, event: InputEvent, now: Instant) -> Result<(), InputError> {
        self.last_peer_alive = now;

        match event {
            InputEvent::Key {
                scancode,
                extended,
                pressed,
            } => {
                if !self.permissions.allow_keyboard {
                    return Ok(());
                }
                if pressed && self.is_blocked_combo(scancode, extended) {
                    warn!(scancode, extended, "Blocked dangerous host key combination");
                    return Ok(());
                }
                if pressed {
                    if !self.pressed_keys.contains(&(scancode, extended))
                        && self.pressed_keys.len() >= MAX_HELD_KEYS
                    {
                        debug!("Pressed key cap ({MAX_HELD_KEYS}) reached; ignoring extra keydown");
                        return Ok(());
                    }
                    self.pressed_keys.insert((scancode, extended));
                } else {
                    self.pressed_keys.remove(&(scancode, extended));
                }
                self.backend.send_key(scancode, extended, pressed)?;
            }
            InputEvent::MouseMoveAbsolute { x_norm, y_norm } => {
                if !self.permissions.allow_mouse {
                    return Ok(());
                }
                self.backend.send_mouse_abs(x_norm, y_norm)?;
            }
            InputEvent::MouseMoveRelative { dx, dy } => {
                if !self.permissions.allow_mouse {
                    return Ok(());
                }
                self.backend.send_mouse_rel(dx, dy)?;
            }
            InputEvent::MouseButton { button, pressed } => {
                if !self.permissions.allow_mouse {
                    return Ok(());
                }
                if pressed {
                    self.pressed_buttons.insert(button);
                } else {
                    self.pressed_buttons.remove(&button);
                }
                self.backend.send_mouse_button(button, pressed)?;
            }
            InputEvent::MouseWheel { delta_x, delta_y } => {
                if !self.permissions.allow_mouse {
                    return Ok(());
                }
                self.backend.send_mouse_wheel(delta_x, delta_y)?;
            }
            InputEvent::ReleaseAll => {
                self.release_all();
            }
            InputEvent::GamepadState(state) => {
                if !self.permissions.allow_gamepad || state.pad_index >= MAX_GAMEPAD_SLOTS {
                    return Ok(());
                }
                let slot = usize::from(state.pad_index);
                self.active_gamepads[slot] = true;
                self.non_neutral_gamepads[slot] = !state.is_neutral();
                self.backend.send_gamepad(state)?;
            }
            InputEvent::GamepadDisconnect { pad_index } => {
                if !self.permissions.allow_gamepad || pad_index >= MAX_GAMEPAD_SLOTS {
                    return Ok(());
                }
                let slot = usize::from(pad_index);
                self.active_gamepads[slot] = false;
                self.non_neutral_gamepads[slot] = false;
                self.backend.disconnect_gamepad(pad_index)?;
            }
        }

        Ok(())
    }

    /// Dead-Man Switch: releases all held keys and buttons if no peer heartbeat arrived within
    /// `deadman_timeout`. Returns the number of released inputs.
    pub fn check_deadman(&mut self, now: Instant) -> usize {
        if !self.has_held_inputs() {
            return 0;
        }
        if now.saturating_duration_since(self.last_peer_alive) >= self.deadman_timeout {
            let count = self.release_all();
            if count > 0 {
                warn!(
                    released = count,
                    "Dead-man switch triggered after peer silence; released all held inputs"
                );
            }
            count
        } else {
            0
        }
    }

    /// Releases every currently held key, mouse button, and active gamepad axis/button immediately.
    pub fn release_all(&mut self) -> usize {
        self.release_all_keys() + self.release_all_buttons() + self.release_all_gamepads()
    }

    fn release_all_keys(&mut self) -> usize {
        let keys: Vec<(u16, bool)> = self.pressed_keys.drain().collect();
        let count = keys.len();
        for (scancode, extended) in keys {
            let _ = self.backend.send_key(scancode, extended, false);
        }
        count
    }

    fn release_all_buttons(&mut self) -> usize {
        let buttons: Vec<MouseButton> = self.pressed_buttons.drain().collect();
        let count = buttons.len();
        for button in buttons {
            let _ = self.backend.send_mouse_button(button, false);
        }
        count
    }

    fn release_all_gamepads(&mut self) -> usize {
        let mut count = 0usize;
        for slot in 0..usize::from(MAX_GAMEPAD_SLOTS) {
            if self.non_neutral_gamepads[slot] {
                self.non_neutral_gamepads[slot] = false;
                let _ = self.backend.send_gamepad(GamepadState::neutral(slot as u8));
                count += 1;
            }
        }
        count
    }

    fn disconnect_all_gamepads(&mut self) {
        for slot in 0..usize::from(MAX_GAMEPAD_SLOTS) {
            if self.active_gamepads[slot] {
                self.active_gamepads[slot] = false;
                self.non_neutral_gamepads[slot] = false;
                let _ = self.backend.disconnect_gamepad(slot as u8);
            }
        }
    }

    fn is_blocked_combo(&self, scancode: u16, extended: bool) -> bool {
        let ctrl_held =
            self.pressed_keys.contains(&(SC_CTRL, false)) || self.pressed_keys.contains(&(SC_CTRL, true));
        let alt_held =
            self.pressed_keys.contains(&(SC_ALT, false)) || self.pressed_keys.contains(&(SC_ALT, true));
        let shift_held = self.pressed_keys.contains(&(SC_LSHIFT, false))
            || self.pressed_keys.contains(&(SC_RSHIFT, false));

        // Block Ctrl+Alt+Delete
        if ctrl_held && alt_held && scancode == SC_DELETE && extended {
            return true;
        }
        // Block Ctrl+Alt+Shift+Esc (reserved for host emergency kill-switch)
        if ctrl_held && alt_held && shift_held && scancode == SC_ESC && !extended {
            return true;
        }
        false
    }
}

impl<B: InputBackend> Drop for InputInjector<B> {
    fn drop(&mut self) {
        self.release_all();
        self.disconnect_all_gamepads();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_permissions_and_releases_on_revoke() {
        let mut inj = InputInjector::new(
            MockInputBackend::default(),
            InputPermissions::view_only(),
            Duration::from_millis(500),
        );
        let t0 = Instant::now();
        inj.handle_event(
            InputEvent::Key {
                scancode: 0x11,
                extended: false,
                pressed: true,
            },
            t0,
        )
        .unwrap();
        inj.handle_event(
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
            t0,
        )
        .unwrap();
        assert!(inj.backend().events.is_empty());

        inj.set_permissions(InputPermissions::keyboard_mouse());
        inj.handle_event(
            InputEvent::Key {
                scancode: 0x11,
                extended: false,
                pressed: true,
            },
            t0,
        )
        .unwrap();
        assert!(inj.has_held_inputs());

        // Revoking keyboard permission must immediately release held W key.
        inj.set_permissions(InputPermissions {
            allow_keyboard: false,
            allow_mouse: true,
            allow_gamepad: false,
        });
        assert!(!inj.has_held_inputs());
        assert_eq!(
            inj.backend().events.last(),
            Some(&RecordedInput::Key {
                scancode: 0x11,
                extended: false,
                pressed: false,
            })
        );
    }

    #[test]
    fn filters_ctrl_alt_del_and_ctrl_alt_shift_esc() {
        let mut inj = InputInjector::new(
            MockInputBackend::default(),
            InputPermissions::keyboard_mouse(),
            Duration::from_millis(500),
        );
        let t0 = Instant::now();

        for sc in [SC_CTRL, SC_ALT, SC_LSHIFT] {
            inj.handle_event(
                InputEvent::Key {
                    scancode: sc,
                    extended: false,
                    pressed: true,
                },
                t0,
            )
            .unwrap();
        }
        let before = inj.backend().events.len();

        // Ctrl+Alt+Del must be blocked.
        inj.handle_event(
            InputEvent::Key {
                scancode: SC_DELETE,
                extended: true,
                pressed: true,
            },
            t0,
        )
        .unwrap();
        // Ctrl+Alt+Shift+Esc must be blocked.
        inj.handle_event(
            InputEvent::Key {
                scancode: SC_ESC,
                extended: false,
                pressed: true,
            },
            t0,
        )
        .unwrap();

        assert_eq!(inj.backend().events.len(), before);
    }

    #[test]
    fn deadman_switch_respects_keepalive_and_releases_on_silence() {
        let mut inj = InputInjector::new(
            MockInputBackend::default(),
            InputPermissions::keyboard_mouse(),
            Duration::from_millis(500),
        );
        let t0 = Instant::now();

        inj.handle_event(
            InputEvent::Key {
                scancode: 0x11,
                extended: false,
                pressed: true,
            },
            t0,
        )
        .unwrap();
        inj.handle_event(
            InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: true,
            },
            t0,
        )
        .unwrap();

        // Keepalive at 300ms keeps dead-man switch quiet at 600ms.
        inj.touch_peer_alive(t0 + Duration::from_millis(300));
        assert_eq!(inj.check_deadman(t0 + Duration::from_millis(600)), 0);
        assert!(inj.has_held_inputs());

        // Silence until 850ms (>500ms since 300ms) triggers release of both held inputs.
        assert_eq!(inj.check_deadman(t0 + Duration::from_millis(850)), 2);
        assert!(!inj.has_held_inputs());
    }

    #[test]
    fn gamepad_permissions_gate_and_revoke_disconnects() {
        let mut inj = InputInjector::new(
            MockInputBackend::default(),
            InputPermissions::keyboard_mouse(),
            Duration::from_millis(500),
        );
        let t0 = Instant::now();
        let active_pad = GamepadState {
            pad_index: 0,
            buttons: oxideplay_proto::gamepad_buttons::A,
            left_trigger: 0,
            right_trigger: 200,
            thumb_lx: 20_000,
            thumb_ly: 0,
            thumb_rx: 0,
            thumb_ry: 0,
        };

        // Blocked when allow_gamepad == false.
        inj.handle_event(InputEvent::GamepadState(active_pad), t0)
            .unwrap();
        assert!(inj.backend().events.is_empty());

        // Allowed when granted.
        inj.set_permissions(InputPermissions::all());
        inj.handle_event(InputEvent::GamepadState(active_pad), t0)
            .unwrap();
        assert!(inj.has_held_inputs());
        assert_eq!(inj.backend().events.last(), Some(&RecordedInput::Gamepad(active_pad)));

        // Revoking gamepad permission must neutralize & unplug virtual controller.
        inj.set_permissions(InputPermissions::keyboard_mouse());
        assert!(!inj.has_held_inputs());
        let len = inj.backend().events.len();
        assert_eq!(
            inj.backend().events[len - 2],
            RecordedInput::Gamepad(GamepadState::neutral(0))
        );
        assert_eq!(
            inj.backend().events[len - 1],
            RecordedInput::GamepadDisconnect(0)
        );
    }

    #[test]
    fn deadman_switch_neutralizes_held_gamepad_inputs() {
        let mut inj = InputInjector::new(
            MockInputBackend::default(),
            InputPermissions::all(),
            Duration::from_millis(500),
        );
        let t0 = Instant::now();
        let held_pad = GamepadState {
            pad_index: 1,
            buttons: oxideplay_proto::gamepad_buttons::X,
            thumb_lx: -32767,
            ..GamepadState::neutral(1)
        };
        inj.handle_event(InputEvent::GamepadState(held_pad), t0)
            .unwrap();
        assert!(inj.has_held_inputs());

        assert_eq!(inj.check_deadman(t0 + Duration::from_millis(550)), 1);
        assert!(!inj.has_held_inputs());
        assert_eq!(
            inj.backend().events.last(),
            Some(&RecordedInput::Gamepad(GamepadState::neutral(1)))
        );
    }
}
