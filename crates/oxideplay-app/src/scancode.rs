//! Maps `winit::keyboard::KeyCode` to Windows Set 1 hardware scan codes `(scancode, extended)`.

use winit::keyboard::KeyCode;

/// Converts a physical `winit` [`KeyCode`] into `(set1_scancode, extended_flag)`.
///
/// Using hardware scan codes guarantees layout-independent controls (e.g. WASD works even if
/// the client's active keyboard layout is Russian).
pub fn keycode_to_scancode(code: KeyCode) -> Option<(u16, bool)> {
    let pair = match code {
        KeyCode::Escape => (0x01, false),
        KeyCode::Digit1 => (0x02, false),
        KeyCode::Digit2 => (0x03, false),
        KeyCode::Digit3 => (0x04, false),
        KeyCode::Digit4 => (0x05, false),
        KeyCode::Digit5 => (0x06, false),
        KeyCode::Digit6 => (0x07, false),
        KeyCode::Digit7 => (0x08, false),
        KeyCode::Digit8 => (0x09, false),
        KeyCode::Digit9 => (0x0A, false),
        KeyCode::Digit0 => (0x0B, false),
        KeyCode::Minus => (0x0C, false),
        KeyCode::Equal => (0x0D, false),
        KeyCode::Backspace => (0x0E, false),
        KeyCode::Tab => (0x0F, false),

        KeyCode::KeyQ => (0x10, false),
        KeyCode::KeyW => (0x11, false),
        KeyCode::KeyE => (0x12, false),
        KeyCode::KeyR => (0x13, false),
        KeyCode::KeyT => (0x14, false),
        KeyCode::KeyY => (0x15, false),
        KeyCode::KeyU => (0x16, false),
        KeyCode::KeyI => (0x17, false),
        KeyCode::KeyO => (0x18, false),
        KeyCode::KeyP => (0x19, false),
        KeyCode::BracketLeft => (0x1A, false),
        KeyCode::BracketRight => (0x1B, false),
        KeyCode::Enter => (0x1C, false),
        KeyCode::ControlLeft => (0x1D, false),

        KeyCode::KeyA => (0x1E, false),
        KeyCode::KeyS => (0x1F, false),
        KeyCode::KeyD => (0x20, false),
        KeyCode::KeyF => (0x21, false),
        KeyCode::KeyG => (0x22, false),
        KeyCode::KeyH => (0x23, false),
        KeyCode::KeyJ => (0x24, false),
        KeyCode::KeyK => (0x25, false),
        KeyCode::KeyL => (0x26, false),
        KeyCode::Semicolon => (0x27, false),
        KeyCode::Quote => (0x28, false),
        KeyCode::Backquote => (0x29, false),
        KeyCode::ShiftLeft => (0x2A, false),
        KeyCode::Backslash => (0x2B, false),

        KeyCode::KeyZ => (0x2C, false),
        KeyCode::KeyX => (0x2D, false),
        KeyCode::KeyC => (0x2E, false),
        KeyCode::KeyV => (0x2F, false),
        KeyCode::KeyB => (0x30, false),
        KeyCode::KeyN => (0x31, false),
        KeyCode::KeyM => (0x32, false),
        KeyCode::Comma => (0x33, false),
        KeyCode::Period => (0x34, false),
        KeyCode::Slash => (0x35, false),
        KeyCode::ShiftRight => (0x36, false),
        KeyCode::NumpadMultiply => (0x37, false),
        KeyCode::AltLeft => (0x38, false),
        KeyCode::Space => (0x39, false),
        KeyCode::CapsLock => (0x3A, false),

        KeyCode::F1 => (0x3B, false),
        KeyCode::F2 => (0x3C, false),
        KeyCode::F3 => (0x3D, false),
        KeyCode::F4 => (0x3E, false),
        KeyCode::F5 => (0x3F, false),
        KeyCode::F6 => (0x40, false),
        KeyCode::F7 => (0x41, false),
        KeyCode::F8 => (0x42, false),
        KeyCode::F9 => (0x43, false),
        KeyCode::F10 => (0x44, false),
        KeyCode::NumLock => (0x45, false),
        KeyCode::ScrollLock => (0x46, false),

        KeyCode::Numpad7 => (0x47, false),
        KeyCode::Numpad8 => (0x48, false),
        KeyCode::Numpad9 => (0x49, false),
        KeyCode::NumpadSubtract => (0x4A, false),
        KeyCode::Numpad4 => (0x4B, false),
        KeyCode::Numpad5 => (0x4C, false),
        KeyCode::Numpad6 => (0x4D, false),
        KeyCode::NumpadAdd => (0x4E, false),
        KeyCode::Numpad1 => (0x4F, false),
        KeyCode::Numpad2 => (0x50, false),
        KeyCode::Numpad3 => (0x51, false),
        KeyCode::Numpad0 => (0x52, false),
        KeyCode::NumpadDecimal => (0x53, false),
        KeyCode::IntlBackslash => (0x56, false),
        KeyCode::F11 => (0x57, false),
        KeyCode::F12 => (0x58, false),

        // Extended keys (E0 prefix)
        KeyCode::NumpadEnter => (0x1C, true),
        KeyCode::ControlRight => (0x1D, true),
        KeyCode::NumpadDivide => (0x35, true),
        KeyCode::PrintScreen => (0x37, true),
        KeyCode::AltRight => (0x38, true),
        KeyCode::Home => (0x47, true),
        KeyCode::ArrowUp => (0x48, true),
        KeyCode::PageUp => (0x49, true),
        KeyCode::ArrowLeft => (0x4B, true),
        KeyCode::ArrowRight => (0x4D, true),
        KeyCode::End => (0x4F, true),
        KeyCode::ArrowDown => (0x50, true),
        KeyCode::PageDown => (0x51, true),
        KeyCode::Insert => (0x52, true),
        KeyCode::Delete => (0x53, true),
        KeyCode::SuperLeft => (0x5B, true),
        KeyCode::SuperRight => (0x5C, true),
        KeyCode::ContextMenu => (0x5D, true),
        _ => return None,
    };
    Some(pair)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_standard_and_extended_scancodes() {
        assert_eq!(keycode_to_scancode(KeyCode::KeyW), Some((0x11, false)));
        assert_eq!(keycode_to_scancode(KeyCode::KeyA), Some((0x1E, false)));
        assert_eq!(keycode_to_scancode(KeyCode::KeyS), Some((0x1F, false)));
        assert_eq!(keycode_to_scancode(KeyCode::KeyD), Some((0x20, false)));
        assert_eq!(keycode_to_scancode(KeyCode::Space), Some((0x39, false)));
        assert_eq!(keycode_to_scancode(KeyCode::Escape), Some((0x01, false)));
        assert_eq!(keycode_to_scancode(KeyCode::ArrowUp), Some((0x48, true)));
        assert_eq!(keycode_to_scancode(KeyCode::Delete), Some((0x53, true)));
        assert_eq!(keycode_to_scancode(KeyCode::NumpadEnter), Some((0x1C, true)));
    }
}
