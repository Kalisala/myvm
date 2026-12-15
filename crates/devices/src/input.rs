//! Shared keyboard and mouse input types used by device models and the frontend.

/// Physical US-104 keyboard keys, independent of host OS scan codes or layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyCode {
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    Escape,
    Backspace,
    Tab,
    Enter,
    Space,
    CapsLock,
    Minus,
    Equal,
    BracketLeft,
    BracketRight,
    Backslash,
    Semicolon,
    Quote,
    Backquote,
    Comma,
    Period,
    Slash,
    ShiftLeft,
    ShiftRight,
    ControlLeft,
    ControlRight,
    AltLeft,
    AltRight,
    SuperLeft,
    SuperRight,
    Insert,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    PrintScreen,
    ScrollLock,
    Pause,
    NumLock,
    Numpad0,
    Numpad1,
    Numpad2,
    Numpad3,
    Numpad4,
    Numpad5,
    Numpad6,
    Numpad7,
    Numpad8,
    Numpad9,
    NumpadDecimal,
    NumpadDivide,
    NumpadMultiply,
    NumpadSubtract,
    NumpadAdd,
    NumpadEnter,
}

/// Standard three-button pointer state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MouseButtons {
    pub left: bool,
    pub right: bool,
    pub middle: bool,
}

impl MouseButtons {
    /// Encode as a USB HID / PS/2 button bitmask (bit 0 = left, 1 = right, 2 = middle).
    pub const fn to_hid_mask(self) -> u8 {
        (self.left as u8) | ((self.right as u8) << 1) | ((self.middle as u8) << 2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_buttons_hid_mask_encodes_each_bit() {
        assert_eq!(MouseButtons::default().to_hid_mask(), 0);
        assert_eq!(MouseButtons { left: true, right: false, middle: false }.to_hid_mask(), 0b001);
        assert_eq!(MouseButtons { left: false, right: true, middle: false }.to_hid_mask(), 0b010);
        assert_eq!(MouseButtons { left: false, right: false, middle: true }.to_hid_mask(), 0b100);
        assert_eq!(MouseButtons { left: true, right: true, middle: true }.to_hid_mask(), 0b111);
    }
}
