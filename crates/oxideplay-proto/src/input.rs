//! Remote input events, permission flags, and compact binary wire codecs.

use crate::ProtoError;

const PERM_KEYBOARD: u8 = 1 << 0;
const PERM_MOUSE: u8 = 1 << 1;
const PERM_GAMEPAD: u8 = 1 << 2;

/// Input permissions negotiated during handshake and updatable at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InputPermissions {
    pub allow_keyboard: bool,
    pub allow_mouse: bool,
    pub allow_gamepad: bool,
}

impl InputPermissions {
    pub const fn view_only() -> Self {
        Self {
            allow_keyboard: false,
            allow_mouse: false,
            allow_gamepad: false,
        }
    }

    pub const fn keyboard_mouse() -> Self {
        Self {
            allow_keyboard: true,
            allow_mouse: true,
            allow_gamepad: false,
        }
    }

    pub const fn all() -> Self {
        Self {
            allow_keyboard: true,
            allow_mouse: true,
            allow_gamepad: true,
        }
    }

    pub const fn to_bits(self) -> u8 {
        let mut bits = 0u8;
        if self.allow_keyboard {
            bits |= PERM_KEYBOARD;
        }
        if self.allow_mouse {
            bits |= PERM_MOUSE;
        }
        if self.allow_gamepad {
            bits |= PERM_GAMEPAD;
        }
        bits
    }

    pub const fn from_bits(bits: u8) -> Self {
        Self {
            allow_keyboard: (bits & PERM_KEYBOARD) != 0,
            allow_mouse: (bits & PERM_MOUSE) != 0,
            allow_gamepad: (bits & PERM_GAMEPAD) != 0,
        }
    }

    pub fn short_label(self) -> &'static str {
        match (self.allow_keyboard, self.allow_mouse, self.allow_gamepad) {
            (false, false, false) => "View-Only",
            (true, true, false) => "KB+Mouse",
            (true, true, true) => "KB+Mouse+Pad",
            (true, false, _) => "KB-Only",
            (false, true, _) => "Mouse-Only",
            (false, false, true) => "Pad-Only",
        }
    }
}

/// Mouse buttons supported over the remote input protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MouseButton {
    Left = 1,
    Right = 2,
    Middle = 3,
    Back = 4,
    Forward = 5,
}

impl TryFrom<u8> for MouseButton {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Left),
            2 => Ok(Self::Right),
            3 => Ok(Self::Middle),
            4 => Ok(Self::Back),
            5 => Ok(Self::Forward),
            other => Err(ProtoError::InvalidMouseButton(other)),
        }
    }
}

const MAX_GAMEPAD_SLOTS_CONST: u8 = 4;

/// Maximum virtual Xbox 360 gamepad slots supported per session (`0..4`).
pub const MAX_GAMEPAD_SLOTS: u8 = MAX_GAMEPAD_SLOTS_CONST;

/// XInput/Xbox 360 compatible button bitflags matching ViGEm `XButtons`.
pub mod gamepad_buttons {
    pub const UP: u16 = 0x0001;
    pub const DOWN: u16 = 0x0002;
    pub const LEFT: u16 = 0x0004;
    pub const RIGHT: u16 = 0x0008;
    pub const START: u16 = 0x0010;
    pub const BACK: u16 = 0x0020;
    pub const LTHUMB: u16 = 0x0040;
    pub const RTHUMB: u16 = 0x0080;
    pub const LB: u16 = 0x0100;
    pub const RB: u16 = 0x0200;
    pub const GUIDE: u16 = 0x0400;
    pub const A: u16 = 0x1000;
    pub const B: u16 = 0x2000;
    pub const X: u16 = 0x4000;
    pub const Y: u16 = 0x8000;
}

/// Snapshot of a standard Xbox 360 / XInput gamepad state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GamepadState {
    pub pad_index: u8,
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub thumb_lx: i16,
    pub thumb_ly: i16,
    pub thumb_rx: i16,
    pub thumb_ry: i16,
}

impl GamepadState {
    /// Returns a centered neutral state with all buttons/triggers released.
    pub const fn neutral(pad_index: u8) -> Self {
        Self {
            pad_index,
            buttons: 0,
            left_trigger: 0,
            right_trigger: 0,
            thumb_lx: 0,
            thumb_ly: 0,
            thumb_rx: 0,
            thumb_ry: 0,
        }
    }

    /// Returns `true` when all buttons, triggers, and axes are zeroed.
    pub const fn is_neutral(&self) -> bool {
        self.buttons == 0
            && self.left_trigger == 0
            && self.right_trigger == 0
            && self.thumb_lx == 0
            && self.thumb_ly == 0
            && self.thumb_rx == 0
            && self.thumb_ry == 0
    }
}

/// Remote keyboard, mouse, and gamepad events sent from client to host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    Key {
        scancode: u16,
        extended: bool,
        pressed: bool,
    },
    MouseMoveAbsolute {
        x_norm: u16,
        y_norm: u16,
    },
    MouseMoveRelative {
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
    ReleaseAll,
    GamepadState(GamepadState),
    GamepadDisconnect {
        pad_index: u8,
    },
}

const INPUT_TAG_KEY: u8 = 1;
const INPUT_TAG_MOUSE_ABS: u8 = 2;
const INPUT_TAG_MOUSE_REL: u8 = 3;
const INPUT_TAG_MOUSE_BTN: u8 = 4;
const INPUT_TAG_MOUSE_WHEEL: u8 = 5;
const INPUT_TAG_RELEASE_ALL: u8 = 6;
const INPUT_TAG_GAMEPAD_STATE: u8 = 7;
const INPUT_TAG_GAMEPAD_DISCONNECT: u8 = 8;

/// Appends wire-encoded `event` bytes to `out`.
pub fn encode_input_event(event: &InputEvent, out: &mut Vec<u8>) {
    match *event {
        InputEvent::Key {
            scancode,
            extended,
            pressed,
        } => {
            out.push(INPUT_TAG_KEY);
            out.extend_from_slice(&scancode.to_le_bytes());
            let flags = u8::from(extended) | (u8::from(pressed) << 1);
            out.push(flags);
        }
        InputEvent::MouseMoveAbsolute { x_norm, y_norm } => {
            out.push(INPUT_TAG_MOUSE_ABS);
            out.extend_from_slice(&x_norm.to_le_bytes());
            out.extend_from_slice(&y_norm.to_le_bytes());
        }
        InputEvent::MouseMoveRelative { dx, dy } => {
            out.push(INPUT_TAG_MOUSE_REL);
            out.extend_from_slice(&dx.to_le_bytes());
            out.extend_from_slice(&dy.to_le_bytes());
        }
        InputEvent::MouseButton { button, pressed } => {
            out.push(INPUT_TAG_MOUSE_BTN);
            out.push(button as u8);
            out.push(u8::from(pressed));
        }
        InputEvent::MouseWheel { delta_x, delta_y } => {
            out.push(INPUT_TAG_MOUSE_WHEEL);
            out.extend_from_slice(&delta_x.to_le_bytes());
            out.extend_from_slice(&delta_y.to_le_bytes());
        }
        InputEvent::ReleaseAll => {
            out.push(INPUT_TAG_RELEASE_ALL);
        }
        InputEvent::GamepadState(pad) => {
            out.push(INPUT_TAG_GAMEPAD_STATE);
            out.push(pad.pad_index);
            out.extend_from_slice(&pad.buttons.to_le_bytes());
            out.push(pad.left_trigger);
            out.push(pad.right_trigger);
            out.extend_from_slice(&pad.thumb_lx.to_le_bytes());
            out.extend_from_slice(&pad.thumb_ly.to_le_bytes());
            out.extend_from_slice(&pad.thumb_rx.to_le_bytes());
            out.extend_from_slice(&pad.thumb_ry.to_le_bytes());
        }
        InputEvent::GamepadDisconnect { pad_index } => {
            out.push(INPUT_TAG_GAMEPAD_DISCONNECT);
            out.push(pad_index);
        }
    }
}

/// Decodes a single [`InputEvent`] from `cur`, advancing the slice.
pub fn decode_input_event(cur: &mut &[u8]) -> Result<InputEvent, ProtoError> {
    let tag = read_u8(cur)?;
    match tag {
        INPUT_TAG_KEY => {
            let scancode = read_u16(cur)?;
            let flags = read_u8(cur)?;
            Ok(InputEvent::Key {
                scancode,
                extended: (flags & 1) != 0,
                pressed: (flags & 2) != 0,
            })
        }
        INPUT_TAG_MOUSE_ABS => {
            let x_norm = read_u16(cur)?;
            let y_norm = read_u16(cur)?;
            Ok(InputEvent::MouseMoveAbsolute { x_norm, y_norm })
        }
        INPUT_TAG_MOUSE_REL => {
            let dx = read_i16(cur)?;
            let dy = read_i16(cur)?;
            Ok(InputEvent::MouseMoveRelative { dx, dy })
        }
        INPUT_TAG_MOUSE_BTN => {
            let button = MouseButton::try_from(read_u8(cur)?)?;
            let pressed = read_u8(cur)? != 0;
            Ok(InputEvent::MouseButton { button, pressed })
        }
        INPUT_TAG_MOUSE_WHEEL => {
            let delta_x = read_i16(cur)?;
            let delta_y = read_i16(cur)?;
            Ok(InputEvent::MouseWheel { delta_x, delta_y })
        }
        INPUT_TAG_RELEASE_ALL => Ok(InputEvent::ReleaseAll),
        INPUT_TAG_GAMEPAD_STATE => {
            let pad_index = read_u8(cur)?;
            if pad_index >= MAX_GAMEPAD_SLOTS {
                return Err(ProtoError::InvalidGamepadIndex(pad_index));
            }
            let buttons = read_u16(cur)?;
            let left_trigger = read_u8(cur)?;
            let right_trigger = read_u8(cur)?;
            let thumb_lx = read_i16(cur)?;
            let thumb_ly = read_i16(cur)?;
            let thumb_rx = read_i16(cur)?;
            let thumb_ry = read_i16(cur)?;
            Ok(InputEvent::GamepadState(GamepadState {
                pad_index,
                buttons,
                left_trigger,
                right_trigger,
                thumb_lx,
                thumb_ly,
                thumb_rx,
                thumb_ry,
            }))
        }
        INPUT_TAG_GAMEPAD_DISCONNECT => {
            let pad_index = read_u8(cur)?;
            if pad_index >= MAX_GAMEPAD_SLOTS {
                return Err(ProtoError::InvalidGamepadIndex(pad_index));
            }
            Ok(InputEvent::GamepadDisconnect { pad_index })
        }
        other => Err(ProtoError::InvalidInputTag(other)),
    }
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

fn read_i16(cur: &mut &[u8]) -> Result<i16, ProtoError> {
    let b = read_exact(cur, 2)?;
    Ok(i16::from_le_bytes([b[0], b[1]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permissions_bits_roundtrip() {
        for p in [
            InputPermissions::view_only(),
            InputPermissions::keyboard_mouse(),
            InputPermissions::all(),
            InputPermissions {
                allow_keyboard: true,
                allow_mouse: false,
                allow_gamepad: true,
            },
        ] {
            assert_eq!(InputPermissions::from_bits(p.to_bits()), p);
        }
    }

    #[test]
    fn input_events_roundtrip_and_reject_invalid() {
        let events = [
            InputEvent::Key {
                scancode: 0x11,
                extended: false,
                pressed: true,
            },
            InputEvent::Key {
                scancode: 0x48,
                extended: true,
                pressed: false,
            },
            InputEvent::MouseMoveAbsolute {
                x_norm: 32768,
                y_norm: 65535,
            },
            InputEvent::MouseMoveRelative { dx: -120, dy: 45 },
            InputEvent::MouseButton {
                button: MouseButton::Forward,
                pressed: true,
            },
            InputEvent::MouseWheel {
                delta_x: -120,
                delta_y: 240,
            },
            InputEvent::ReleaseAll,
            InputEvent::GamepadState(GamepadState {
                pad_index: 1,
                buttons: gamepad_buttons::A | gamepad_buttons::RB | gamepad_buttons::UP,
                left_trigger: 120,
                right_trigger: 255,
                thumb_lx: -16384,
                thumb_ly: 32767,
                thumb_rx: 4000,
                thumb_ry: -32768,
            }),
            InputEvent::GamepadDisconnect { pad_index: 1 },
        ];

        for ev in events {
            let mut buf = Vec::new();
            encode_input_event(&ev, &mut buf);
            let mut slice = buf.as_slice();
            let decoded = decode_input_event(&mut slice).expect("decode input");
            assert_eq!(decoded, ev);
            assert!(slice.is_empty());
        }

        let mut bad_tag = &[99u8][..];
        assert_eq!(
            decode_input_event(&mut bad_tag),
            Err(ProtoError::InvalidInputTag(99))
        );

        let mut bad_btn = &[INPUT_TAG_MOUSE_BTN, 42, 1][..];
        assert_eq!(
            decode_input_event(&mut bad_btn),
            Err(ProtoError::InvalidMouseButton(42))
        );

        let mut bad_pad_state = vec![INPUT_TAG_GAMEPAD_STATE, MAX_GAMEPAD_SLOTS];
        bad_pad_state.extend_from_slice(&[0u8; 12]);
        let mut s = bad_pad_state.as_slice();
        assert_eq!(
            decode_input_event(&mut s),
            Err(ProtoError::InvalidGamepadIndex(MAX_GAMEPAD_SLOTS))
        );

        let mut bad_pad_disc = &[INPUT_TAG_GAMEPAD_DISCONNECT, 9][..];
        assert_eq!(
            decode_input_event(&mut bad_pad_disc),
            Err(ProtoError::InvalidGamepadIndex(9))
        );
    }
}
