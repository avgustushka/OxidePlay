//! Maps Windows Set 1 PS/2 `(scancode, extended)` pairs into Apple Carbon `CGKeyCode` virtual keys.

/// Converts `(set1_scancode, extended_flag)` to a macOS `CGKeyCode` (`u16`).
pub const fn scancode_to_macos_keycode(scancode: u16, extended: bool) -> Option<u16> {
    if extended {
        return match scancode {
            0x1C => Some(0x4C), // NumpadEnter -> kVK_ANSI_KeypadEnter
            0x1D => Some(0x3E), // ControlRight -> kVK_RightControl
            0x35 => Some(0x4B), // NumpadDivide -> kVK_ANSI_KeypadDivide
            0x38 => Some(0x3D), // AltRight -> kVK_RightOption
            0x47 => Some(0x73), // Home -> kVK_Home
            0x48 => Some(0x7E), // ArrowUp -> kVK_UpArrow
            0x49 => Some(0x74), // PageUp -> kVK_PageUp
            0x4B => Some(0x7B), // ArrowLeft -> kVK_LeftArrow
            0x4D => Some(0x7C), // ArrowRight -> kVK_RightArrow
            0x4F => Some(0x77), // End -> kVK_End
            0x50 => Some(0x7D), // ArrowDown -> kVK_DownArrow
            0x51 => Some(0x79), // PageDown -> kVK_PageDown
            0x52 => Some(0x72), // Insert -> kVK_Help
            0x53 => Some(0x75), // Delete -> kVK_ForwardDelete
            0x5B => Some(0x37), // SuperLeft -> kVK_Command
            0x5C => Some(0x36), // SuperRight -> kVK_RightCommand
            _ => None,
        };
    }

    match scancode {
        0x01 => Some(0x35), // Escape -> kVK_Escape
        0x02 => Some(0x12), // Digit1 -> kVK_ANSI_1
        0x03 => Some(0x13), // Digit2 -> kVK_ANSI_2
        0x04 => Some(0x14), // Digit3 -> kVK_ANSI_3
        0x05 => Some(0x15), // Digit4 -> kVK_ANSI_4
        0x06 => Some(0x17), // Digit5 -> kVK_ANSI_5
        0x07 => Some(0x16), // Digit6 -> kVK_ANSI_6
        0x08 => Some(0x1A), // Digit7 -> kVK_ANSI_7
        0x09 => Some(0x1C), // Digit8 -> kVK_ANSI_8
        0x0A => Some(0x19), // Digit9 -> kVK_ANSI_9
        0x0B => Some(0x1D), // Digit0 -> kVK_ANSI_0
        0x0C => Some(0x1B), // Minus -> kVK_ANSI_Minus
        0x0D => Some(0x18), // Equal -> kVK_ANSI_Equal
        0x0E => Some(0x33), // Backspace -> kVK_Delete
        0x0F => Some(0x30), // Tab -> kVK_Tab

        0x10 => Some(0x0C), // KeyQ -> kVK_ANSI_Q
        0x11 => Some(0x0D), // KeyW -> kVK_ANSI_W
        0x12 => Some(0x0E), // KeyE -> kVK_ANSI_E
        0x13 => Some(0x0F), // KeyR -> kVK_ANSI_R
        0x14 => Some(0x11), // KeyT -> kVK_ANSI_T
        0x15 => Some(0x10), // KeyY -> kVK_ANSI_Y
        0x16 => Some(0x20), // KeyU -> kVK_ANSI_U
        0x17 => Some(0x22), // KeyI -> kVK_ANSI_I
        0x18 => Some(0x1F), // KeyO -> kVK_ANSI_O
        0x19 => Some(0x23), // KeyP -> kVK_ANSI_P
        0x1A => Some(0x21), // BracketLeft -> kVK_ANSI_LeftBracket
        0x1B => Some(0x1E), // BracketRight -> kVK_ANSI_RightBracket
        0x1C => Some(0x24), // Enter -> kVK_Return
        0x1D => Some(0x3B), // ControlLeft -> kVK_Control

        0x1E => Some(0x00), // KeyA -> kVK_ANSI_A
        0x1F => Some(0x01), // KeyS -> kVK_ANSI_S
        0x20 => Some(0x02), // KeyD -> kVK_ANSI_D
        0x21 => Some(0x03), // KeyF -> kVK_ANSI_F
        0x22 => Some(0x05), // KeyG -> kVK_ANSI_G
        0x23 => Some(0x04), // KeyH -> kVK_ANSI_H
        0x24 => Some(0x26), // KeyJ -> kVK_ANSI_J
        0x25 => Some(0x28), // KeyK -> kVK_ANSI_K
        0x26 => Some(0x25), // KeyL -> kVK_ANSI_L
        0x27 => Some(0x29), // Semicolon -> kVK_ANSI_Semicolon
        0x28 => Some(0x27), // Quote -> kVK_ANSI_Quote
        0x29 => Some(0x32), // Backquote -> kVK_ANSI_Grave
        0x2A => Some(0x38), // ShiftLeft -> kVK_Shift
        0x2B => Some(0x2A), // Backslash -> kVK_ANSI_Backslash

        0x2C => Some(0x06), // KeyZ -> kVK_ANSI_Z
        0x2D => Some(0x07), // KeyX -> kVK_ANSI_X
        0x2E => Some(0x08), // KeyC -> kVK_ANSI_C
        0x2F => Some(0x09), // KeyV -> kVK_ANSI_V
        0x30 => Some(0x0B), // KeyB -> kVK_ANSI_B
        0x31 => Some(0x2D), // KeyN -> kVK_ANSI_N
        0x32 => Some(0x2E), // KeyM -> kVK_ANSI_M
        0x33 => Some(0x2B), // Comma -> kVK_ANSI_Comma
        0x34 => Some(0x2F), // Period -> kVK_ANSI_Period
        0x35 => Some(0x2C), // Slash -> kVK_ANSI_Slash
        0x36 => Some(0x3C), // ShiftRight -> kVK_RightShift
        0x37 => Some(0x43), // NumpadMultiply -> kVK_ANSI_KeypadMultiply
        0x38 => Some(0x3A), // AltLeft -> kVK_Option
        0x39 => Some(0x31), // Space -> kVK_Space
        0x3A => Some(0x39), // CapsLock -> kVK_CapsLock

        0x3B => Some(0x7A), // F1 -> kVK_F1
        0x3C => Some(0x78), // F2 -> kVK_F2
        0x3D => Some(0x63), // F3 -> kVK_F3
        0x3E => Some(0x76), // F4 -> kVK_F4
        0x3F => Some(0x60), // F5 -> kVK_F5
        0x40 => Some(0x61), // F6 -> kVK_F6
        0x41 => Some(0x62), // F7 -> kVK_F7
        0x42 => Some(0x64), // F8 -> kVK_F8
        0x43 => Some(0x65), // F9 -> kVK_F9
        0x44 => Some(0x6D), // F10 -> kVK_F10
        0x45 => Some(0x47), // NumLock -> kVK_ANSI_KeypadClear

        0x47 => Some(0x59), // Numpad7 -> kVK_ANSI_Keypad7
        0x48 => Some(0x5B), // Numpad8 -> kVK_ANSI_Keypad8
        0x49 => Some(0x5C), // Numpad9 -> kVK_ANSI_Keypad9
        0x4A => Some(0x4E), // NumpadSubtract -> kVK_ANSI_KeypadMinus
        0x4B => Some(0x56), // Numpad4 -> kVK_ANSI_Keypad4
        0x4C => Some(0x57), // Numpad5 -> kVK_ANSI_Keypad5
        0x4D => Some(0x58), // Numpad6 -> kVK_ANSI_Keypad6
        0x4E => Some(0x45), // NumpadAdd -> kVK_ANSI_KeypadPlus
        0x4F => Some(0x53), // Numpad1 -> kVK_ANSI_Keypad1
        0x50 => Some(0x54), // Numpad2 -> kVK_ANSI_Keypad2
        0x51 => Some(0x55), // Numpad3 -> kVK_ANSI_Keypad3
        0x52 => Some(0x52), // Numpad0 -> kVK_ANSI_Keypad0
        0x53 => Some(0x41), // NumpadDecimal -> kVK_ANSI_KeypadDecimal
        0x56 => Some(0x0A), // IntlBackslash -> kVK_ISO_Section
        0x57 => Some(0x67), // F11 -> kVK_F11
        0x58 => Some(0x6F), // F12 -> kVK_F12
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_wasd_arrows_and_modifiers_to_macos_keycodes() {
        assert_eq!(scancode_to_macos_keycode(0x11, false), Some(0x0D)); // W
        assert_eq!(scancode_to_macos_keycode(0x1E, false), Some(0x00)); // A
        assert_eq!(scancode_to_macos_keycode(0x1F, false), Some(0x01)); // S
        assert_eq!(scancode_to_macos_keycode(0x20, false), Some(0x02)); // D
        assert_eq!(scancode_to_macos_keycode(0x39, false), Some(0x31)); // Space
        assert_eq!(scancode_to_macos_keycode(0x1C, false), Some(0x24)); // Enter
        assert_eq!(scancode_to_macos_keycode(0x01, false), Some(0x35)); // Escape
        assert_eq!(scancode_to_macos_keycode(0x48, true), Some(0x7E)); // ArrowUp
        assert_eq!(scancode_to_macos_keycode(0x50, true), Some(0x7D)); // ArrowDown
        assert_eq!(scancode_to_macos_keycode(0x1D, false), Some(0x3B)); // LCtrl
    }
}
