//! Translation from host keyboard codes (`winit` and Win32 virtual keys) to
//! physical US-104 [`devices::input::KeyCode`].

use devices::input::KeyCode;
use winit::keyboard::KeyCode as WinitKey;

/// Map a `winit` physical key code to our US-104 [`KeyCode`].
pub fn from_winit(code: WinitKey) -> Option<KeyCode> {
    Some(match code {
        WinitKey::KeyA => KeyCode::KeyA,
        WinitKey::KeyB => KeyCode::KeyB,
        WinitKey::KeyC => KeyCode::KeyC,
        WinitKey::KeyD => KeyCode::KeyD,
        WinitKey::KeyE => KeyCode::KeyE,
        WinitKey::KeyF => KeyCode::KeyF,
        WinitKey::KeyG => KeyCode::KeyG,
        WinitKey::KeyH => KeyCode::KeyH,
        WinitKey::KeyI => KeyCode::KeyI,
        WinitKey::KeyJ => KeyCode::KeyJ,
        WinitKey::KeyK => KeyCode::KeyK,
        WinitKey::KeyL => KeyCode::KeyL,
        WinitKey::KeyM => KeyCode::KeyM,
        WinitKey::KeyN => KeyCode::KeyN,
        WinitKey::KeyO => KeyCode::KeyO,
        WinitKey::KeyP => KeyCode::KeyP,
        WinitKey::KeyQ => KeyCode::KeyQ,
        WinitKey::KeyR => KeyCode::KeyR,
        WinitKey::KeyS => KeyCode::KeyS,
        WinitKey::KeyT => KeyCode::KeyT,
        WinitKey::KeyU => KeyCode::KeyU,
        WinitKey::KeyV => KeyCode::KeyV,
        WinitKey::KeyW => KeyCode::KeyW,
        WinitKey::KeyX => KeyCode::KeyX,
        WinitKey::KeyY => KeyCode::KeyY,
        WinitKey::KeyZ => KeyCode::KeyZ,
        WinitKey::Digit0 => KeyCode::Digit0,
        WinitKey::Digit1 => KeyCode::Digit1,
        WinitKey::Digit2 => KeyCode::Digit2,
        WinitKey::Digit3 => KeyCode::Digit3,
        WinitKey::Digit4 => KeyCode::Digit4,
        WinitKey::Digit5 => KeyCode::Digit5,
        WinitKey::Digit6 => KeyCode::Digit6,
        WinitKey::Digit7 => KeyCode::Digit7,
        WinitKey::Digit8 => KeyCode::Digit8,
        WinitKey::Digit9 => KeyCode::Digit9,
        WinitKey::F1 => KeyCode::F1,
        WinitKey::F2 => KeyCode::F2,
        WinitKey::F3 => KeyCode::F3,
        WinitKey::F4 => KeyCode::F4,
        WinitKey::F5 => KeyCode::F5,
        WinitKey::F6 => KeyCode::F6,
        WinitKey::F7 => KeyCode::F7,
        WinitKey::F8 => KeyCode::F8,
        WinitKey::F9 => KeyCode::F9,
        WinitKey::F10 => KeyCode::F10,
        WinitKey::F11 => KeyCode::F11,
        WinitKey::F12 => KeyCode::F12,
        WinitKey::Escape => KeyCode::Escape,
        WinitKey::Backspace => KeyCode::Backspace,
        WinitKey::Tab => KeyCode::Tab,
        WinitKey::Enter => KeyCode::Enter,
        WinitKey::Space => KeyCode::Space,
        WinitKey::CapsLock => KeyCode::CapsLock,
        WinitKey::Minus => KeyCode::Minus,
        WinitKey::Equal => KeyCode::Equal,
        WinitKey::BracketLeft => KeyCode::BracketLeft,
        WinitKey::BracketRight => KeyCode::BracketRight,
        WinitKey::Backslash => KeyCode::Backslash,
        WinitKey::Semicolon => KeyCode::Semicolon,
        WinitKey::Quote => KeyCode::Quote,
        WinitKey::Backquote => KeyCode::Backquote,
        WinitKey::Comma => KeyCode::Comma,
        WinitKey::Period => KeyCode::Period,
        WinitKey::Slash => KeyCode::Slash,
        WinitKey::ShiftLeft => KeyCode::ShiftLeft,
        WinitKey::ShiftRight => KeyCode::ShiftRight,
        WinitKey::ControlLeft => KeyCode::ControlLeft,
        WinitKey::ControlRight => KeyCode::ControlRight,
        WinitKey::AltLeft => KeyCode::AltLeft,
        WinitKey::AltRight => KeyCode::AltRight,
        WinitKey::SuperLeft => KeyCode::SuperLeft,
        WinitKey::SuperRight => KeyCode::SuperRight,
        WinitKey::Insert => KeyCode::Insert,
        WinitKey::Delete => KeyCode::Delete,
        WinitKey::Home => KeyCode::Home,
        WinitKey::End => KeyCode::End,
        WinitKey::PageUp => KeyCode::PageUp,
        WinitKey::PageDown => KeyCode::PageDown,
        WinitKey::ArrowUp => KeyCode::ArrowUp,
        WinitKey::ArrowDown => KeyCode::ArrowDown,
        WinitKey::ArrowLeft => KeyCode::ArrowLeft,
        WinitKey::ArrowRight => KeyCode::ArrowRight,
        WinitKey::PrintScreen => KeyCode::PrintScreen,
        WinitKey::ScrollLock => KeyCode::ScrollLock,
        WinitKey::Pause => KeyCode::Pause,
        WinitKey::NumLock => KeyCode::NumLock,
        WinitKey::Numpad0 => KeyCode::Numpad0,
        WinitKey::Numpad1 => KeyCode::Numpad1,
        WinitKey::Numpad2 => KeyCode::Numpad2,
        WinitKey::Numpad3 => KeyCode::Numpad3,
        WinitKey::Numpad4 => KeyCode::Numpad4,
        WinitKey::Numpad5 => KeyCode::Numpad5,
        WinitKey::Numpad6 => KeyCode::Numpad6,
        WinitKey::Numpad7 => KeyCode::Numpad7,
        WinitKey::Numpad8 => KeyCode::Numpad8,
        WinitKey::Numpad9 => KeyCode::Numpad9,
        WinitKey::NumpadDecimal => KeyCode::NumpadDecimal,
        WinitKey::NumpadDivide => KeyCode::NumpadDivide,
        WinitKey::NumpadMultiply => KeyCode::NumpadMultiply,
        WinitKey::NumpadSubtract => KeyCode::NumpadSubtract,
        WinitKey::NumpadAdd => KeyCode::NumpadAdd,
        WinitKey::NumpadEnter => KeyCode::NumpadEnter,
        _ => return None,
    })
}

/// Map a Windows virtual-key code (`KBDLLHOOKSTRUCT::vkCode`) plus extended
/// flag (`LLKHF_EXTENDED`) to a [`KeyCode`].
///
/// Used by the low-level Windows keyboard hook to forward intercepted system
/// keys (`Win`, `Alt+Tab`, `Ctrl+Esc`, `Alt+Esc`, etc.) directly to the guest.
pub fn from_windows_vk(vk: u32, extended: bool) -> Option<KeyCode> {
    Some(match vk {
        0x08 => KeyCode::Backspace,
        0x09 => KeyCode::Tab,
        0x0D => {
            if extended {
                KeyCode::NumpadEnter
            } else {
                KeyCode::Enter
            }
        }
        0x13 => KeyCode::Pause,
        0x14 => KeyCode::CapsLock,
        0x1B => KeyCode::Escape,
        0x20 => KeyCode::Space,
        0x21 => KeyCode::PageUp,
        0x22 => KeyCode::PageDown,
        0x23 => KeyCode::End,
        0x24 => KeyCode::Home,
        0x25 => KeyCode::ArrowLeft,
        0x26 => KeyCode::ArrowUp,
        0x27 => KeyCode::ArrowRight,
        0x28 => KeyCode::ArrowDown,
        0x2C => KeyCode::PrintScreen,
        0x2D => KeyCode::Insert,
        0x2E => KeyCode::Delete,
        0x30 => KeyCode::Digit0,
        0x31 => KeyCode::Digit1,
        0x32 => KeyCode::Digit2,
        0x33 => KeyCode::Digit3,
        0x34 => KeyCode::Digit4,
        0x35 => KeyCode::Digit5,
        0x36 => KeyCode::Digit6,
        0x37 => KeyCode::Digit7,
        0x38 => KeyCode::Digit8,
        0x39 => KeyCode::Digit9,
        0x41 => KeyCode::KeyA,
        0x42 => KeyCode::KeyB,
        0x43 => KeyCode::KeyC,
        0x44 => KeyCode::KeyD,
        0x45 => KeyCode::KeyE,
        0x46 => KeyCode::KeyF,
        0x47 => KeyCode::KeyG,
        0x48 => KeyCode::KeyH,
        0x49 => KeyCode::KeyI,
        0x4A => KeyCode::KeyJ,
        0x4B => KeyCode::KeyK,
        0x4C => KeyCode::KeyL,
        0x4D => KeyCode::KeyM,
        0x4E => KeyCode::KeyN,
        0x4F => KeyCode::KeyO,
        0x50 => KeyCode::KeyP,
        0x51 => KeyCode::KeyQ,
        0x52 => KeyCode::KeyR,
        0x53 => KeyCode::KeyS,
        0x54 => KeyCode::KeyT,
        0x55 => KeyCode::KeyU,
        0x56 => KeyCode::KeyV,
        0x57 => KeyCode::KeyW,
        0x58 => KeyCode::KeyX,
        0x59 => KeyCode::KeyY,
        0x5A => KeyCode::KeyZ,
        0x5B => KeyCode::SuperLeft,
        0x5C => KeyCode::SuperRight,
        0x60 => KeyCode::Numpad0,
        0x61 => KeyCode::Numpad1,
        0x62 => KeyCode::Numpad2,
        0x63 => KeyCode::Numpad3,
        0x64 => KeyCode::Numpad4,
        0x65 => KeyCode::Numpad5,
        0x66 => KeyCode::Numpad6,
        0x67 => KeyCode::Numpad7,
        0x68 => KeyCode::Numpad8,
        0x69 => KeyCode::Numpad9,
        0x6A => KeyCode::NumpadMultiply,
        0x6B => KeyCode::NumpadAdd,
        0x6D => KeyCode::NumpadSubtract,
        0x6E => KeyCode::NumpadDecimal,
        0x6F => KeyCode::NumpadDivide,
        0x70 => KeyCode::F1,
        0x71 => KeyCode::F2,
        0x72 => KeyCode::F3,
        0x73 => KeyCode::F4,
        0x74 => KeyCode::F5,
        0x75 => KeyCode::F6,
        0x76 => KeyCode::F7,
        0x77 => KeyCode::F8,
        0x78 => KeyCode::F9,
        0x79 => KeyCode::F10,
        0x7A => KeyCode::F11,
        0x7B => KeyCode::F12,
        0x90 => KeyCode::NumLock,
        0x91 => KeyCode::ScrollLock,
        0xA0 => KeyCode::ShiftLeft,
        0xA1 => KeyCode::ShiftRight,
        0xA2 => KeyCode::ControlLeft,
        0xA3 => KeyCode::ControlRight,
        0xA4 => KeyCode::AltLeft,
        0xA5 => KeyCode::AltRight,
        0xBA => KeyCode::Semicolon,
        0xBB => KeyCode::Equal,
        0xBC => KeyCode::Comma,
        0xBD => KeyCode::Minus,
        0xBE => KeyCode::Period,
        0xBF => KeyCode::Slash,
        0xC0 => KeyCode::Backquote,
        0xDB => KeyCode::BracketLeft,
        0xDC => KeyCode::Backslash,
        0xDD => KeyCode::BracketRight,
        0xDE => KeyCode::Quote,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winit_maps_core_navigation_and_system_keys() {
        assert_eq!(from_winit(WinitKey::Enter), Some(KeyCode::Enter));
        assert_eq!(from_winit(WinitKey::Escape), Some(KeyCode::Escape));
        assert_eq!(from_winit(WinitKey::ArrowUp), Some(KeyCode::ArrowUp));
        assert_eq!(from_winit(WinitKey::F2), Some(KeyCode::F2));
        assert_eq!(from_winit(WinitKey::ControlRight), Some(KeyCode::ControlRight));
        assert_eq!(from_winit(WinitKey::SuperLeft), Some(KeyCode::SuperLeft));
    }

    #[test]
    fn windows_vk_maps_system_grab_keys_and_extended_enter() {
        assert_eq!(from_windows_vk(0x5B, true), Some(KeyCode::SuperLeft));
        assert_eq!(from_windows_vk(0x5C, true), Some(KeyCode::SuperRight));
        assert_eq!(from_windows_vk(0x09, false), Some(KeyCode::Tab));
        assert_eq!(from_windows_vk(0x1B, false), Some(KeyCode::Escape));
        assert_eq!(from_windows_vk(0xA3, true), Some(KeyCode::ControlRight));
        assert_eq!(from_windows_vk(0x0D, false), Some(KeyCode::Enter));
        assert_eq!(from_windows_vk(0x0D, true), Some(KeyCode::NumpadEnter));
        assert_eq!(from_windows_vk(0xFF, false), None);
    }
}
