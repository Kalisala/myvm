//! Intel 8042 PS/2 keyboard and mouse controller (ports `0x60` and `0x64`).
//!
//! Matches QEMU `hw/input/pckbd.c` / `ps2.c` and the AT keyboard / PS/2 mouse
//! protocol so OVMF `Ps2KeyboardDxe`, Linux `i8042`/`atkbd`/`psmouse`, and
//! Windows `i8042prt` work out of the box.
//!
//! Register [`I8042::data_port`] at `0x60` (1 byte) and [`I8042::command_port`]
//! at `0x64` (1 byte) separately — port `0x61` belongs to the PIT speaker/gate.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use crate::PioDevice;
use crate::input::{KeyCode, MouseButtons};
use crate::irq::IrqLine;

pub const I8042_DATA_PORT: u16 = 0x60;
pub const I8042_CMD_PORT: u16 = 0x64;
pub const I8042_KBD_IRQ: u8 = 1;
pub const I8042_MOUSE_IRQ: u8 = 12;

// Status register bits (port 0x64 read).
const STAT_OBF: u8 = 1 << 0;
const STAT_SYS: u8 = 1 << 2;
const STAT_A2: u8 = 1 << 3;
const STAT_INH: u8 = 1 << 4;
const STAT_MOBF: u8 = 1 << 5;

// Controller Command Byte (CCB) bits.
const CCB_KBD_INT: u8 = 1 << 0;
const CCB_AUX_INT: u8 = 1 << 1;
const CCB_SYS: u8 = 1 << 2;
const CCB_KBD_DISABLE: u8 = 1 << 4;
const CCB_AUX_DISABLE: u8 = 1 << 5;
const CCB_XLATE: u8 = 1 << 6;

const MAX_QUEUE: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingCmd {
    None,
    WriteCcb,
    WriteOutPort,
    WriteKbdOut,
    WriteAuxOut,
    WriteAuxDev,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KbdExpect {
    None,
    Leds,
    ScancodeSet,
    Typematic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MouseExpect {
    None,
    Resolution,
    SampleRate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OutByte {
    byte: u8,
    aux: bool,
}

#[derive(Default)]
struct Actions {
    pulse_kbd: bool,
    clear_kbd: bool,
    pulse_aux: bool,
    clear_aux: bool,
    reset: bool,
}

struct State {
    ccb: u8,
    out_port: u8,
    last_was_cmd: bool,
    pending: PendingCmd,
    out_buf: VecDeque<OutByte>,
    // Keyboard state.
    kbd_scanning: bool,
    kbd_scancode_set: u8,
    kbd_leds: u8,
    kbd_expect: KbdExpect,
    xlate_break: bool,
    // Mouse state.
    mouse_reporting: bool,
    mouse_stream: bool,
    mouse_scaling_2_1: bool,
    mouse_resolution: u8,
    mouse_sample_rate: u8,
    mouse_id: u8,
    mouse_rate_hist: [u8; 3],
    mouse_expect: MouseExpect,
}

impl State {
    fn new() -> Self {
        Self {
            ccb: CCB_KBD_INT | CCB_SYS | CCB_XLATE,
            out_port: 0x03, // bit 0 = no reset, bit 1 = A20 enabled
            last_was_cmd: false,
            pending: PendingCmd::None,
            out_buf: VecDeque::with_capacity(64),
            kbd_scanning: true,
            kbd_scancode_set: 2,
            kbd_leds: 0,
            kbd_expect: KbdExpect::None,
            xlate_break: false,
            mouse_reporting: false,
            mouse_stream: true,
            mouse_scaling_2_1: false,
            mouse_resolution: 2,
            mouse_sample_rate: 100,
            mouse_id: 0,
            mouse_rate_hist: [0; 3],
            mouse_expect: MouseExpect::None,
        }
    }

    fn status(&self) -> u8 {
        let mut s = STAT_INH;
        if let Some(front) = self.out_buf.front() {
            s |= STAT_OBF;
            if front.aux {
                s |= STAT_MOBF;
            }
        }
        if self.ccb & CCB_SYS != 0 {
            s |= STAT_SYS;
        }
        if self.last_was_cmd {
            s |= STAT_A2;
        }
        s
    }

    fn push_raw(&mut self, byte: u8, aux: bool, act: &mut Actions) {
        if self.out_buf.len() >= MAX_QUEUE {
            return;
        }
        let was_empty = self.out_buf.is_empty();
        self.out_buf.push_back(OutByte { byte, aux });
        if was_empty {
            self.arm_irq_for_front(act);
        }
    }

    /// Push a keyboard byte, translating Set 2 -> Set 1 when CCB XLATE is active.
    fn push_kbd_scancode(&mut self, byte: u8, act: &mut Actions) {
        if self.ccb & CCB_XLATE == 0 || self.kbd_scancode_set != 2 {
            self.push_raw(byte, false, act);
            return;
        }
        if byte == 0xF0 {
            self.xlate_break = true;
            return;
        }
        let mut translated = set2_to_set1(byte);
        if self.xlate_break {
            translated |= 0x80;
            self.xlate_break = false;
        }
        self.push_raw(translated, false, act);
    }

    fn arm_irq_for_front(&self, act: &mut Actions) {
        match self.out_buf.front() {
            Some(OutByte { aux: false, .. }) if self.ccb & CCB_KBD_INT != 0 => {
                act.pulse_kbd = true;
            }
            Some(OutByte { aux: true, .. }) if self.ccb & CCB_AUX_INT != 0 => {
                act.pulse_aux = true;
            }
            _ => {}
        }
    }

    fn read_data(&mut self, act: &mut Actions) -> u8 {
        let Some(entry) = self.out_buf.pop_front() else {
            return 0;
        };
        if entry.aux {
            act.clear_aux = true;
        } else {
            act.clear_kbd = true;
        }
        self.arm_irq_for_front(act);
        entry.byte
    }

    fn write_cmd(&mut self, cmd: u8, act: &mut Actions) {
        self.last_was_cmd = true;
        self.pending = PendingCmd::None;
        match cmd {
            0x20 => {
                let ccb = self.ccb;
                self.push_raw(ccb, false, act);
            }
            0x60 => self.pending = PendingCmd::WriteCcb,
            0xA7 => self.ccb |= CCB_AUX_DISABLE,
            0xA8 => self.ccb &= !CCB_AUX_DISABLE,
            0xA9 => self.push_raw(0x00, false, act), // aux interface test ok
            0xAA => {
                self.ccb |= CCB_SYS;
                self.push_raw(0x55, false, act); // self-test passed
            }
            0xAB => self.push_raw(0x00, false, act), // kbd interface test ok
            0xAD => self.ccb |= CCB_KBD_DISABLE,
            0xAE => self.ccb &= !CCB_KBD_DISABLE,
            0xD0 => {
                let out = self.out_port;
                self.push_raw(out, false, act);
            }
            0xD1 => self.pending = PendingCmd::WriteOutPort,
            0xD2 => self.pending = PendingCmd::WriteKbdOut,
            0xD3 => self.pending = PendingCmd::WriteAuxOut,
            0xD4 => self.pending = PendingCmd::WriteAuxDev,
            0xF0..=0xFF if cmd & 1 == 0 => {
                act.reset = true;
            }
            _ => {
                log::trace!("i8042: ignored controller command {cmd:#04x}");
            }
        }
    }

    fn write_data(&mut self, data: u8, act: &mut Actions) {
        self.last_was_cmd = false;
        match self.pending {
            PendingCmd::WriteCcb => {
                self.pending = PendingCmd::None;
                self.ccb = data;
                self.arm_irq_for_front(act);
            }
            PendingCmd::WriteOutPort => {
                self.pending = PendingCmd::None;
                self.out_port = data;
                if data & 1 == 0 {
                    act.reset = true;
                }
            }
            PendingCmd::WriteKbdOut => {
                self.pending = PendingCmd::None;
                self.push_raw(data, false, act);
            }
            PendingCmd::WriteAuxOut => {
                self.pending = PendingCmd::None;
                self.push_raw(data, true, act);
            }
            PendingCmd::WriteAuxDev => {
                self.pending = PendingCmd::None;
                self.handle_mouse_byte(data, act);
            }
            PendingCmd::None => {
                self.handle_kbd_byte(data, act);
            }
        }
    }

    fn handle_kbd_byte(&mut self, data: u8, act: &mut Actions) {
        match self.kbd_expect {
            KbdExpect::Leds => {
                self.kbd_expect = KbdExpect::None;
                self.kbd_leds = data & 0x07;
                self.push_raw(0xFA, false, act);
            }
            KbdExpect::ScancodeSet => {
                self.kbd_expect = KbdExpect::None;
                self.push_raw(0xFA, false, act);
                match data {
                    0 => {
                        let current = self.kbd_scancode_set;
                        self.push_raw(current, false, act);
                    }
                    1..=3 => self.kbd_scancode_set = data,
                    _ => {}
                }
            }
            KbdExpect::Typematic => {
                self.kbd_expect = KbdExpect::None;
                self.push_raw(0xFA, false, act);
            }
            KbdExpect::None => match data {
                0xED => {
                    self.kbd_expect = KbdExpect::Leds;
                    self.push_raw(0xFA, false, act);
                }
                0xEE => self.push_raw(0xEE, false, act),
                0xF0 => {
                    self.kbd_expect = KbdExpect::ScancodeSet;
                    self.push_raw(0xFA, false, act);
                }
                0xF2 => {
                    self.push_raw(0xFA, false, act);
                    self.push_raw(0xAB, false, act);
                    // With XLATE active, real hardware translates 0x83 -> 0x41.
                    let second = if self.ccb & CCB_XLATE != 0 { 0x41 } else { 0x83 };
                    self.push_raw(second, false, act);
                }
                0xF3 => {
                    self.kbd_expect = KbdExpect::Typematic;
                    self.push_raw(0xFA, false, act);
                }
                0xF4 => {
                    self.kbd_scanning = true;
                    self.push_raw(0xFA, false, act);
                }
                0xF5 => {
                    self.kbd_scanning = false;
                    self.push_raw(0xFA, false, act);
                }
                0xF6 => {
                    self.kbd_scanning = true;
                    self.kbd_scancode_set = 2;
                    self.push_raw(0xFA, false, act);
                }
                0xFF => {
                    self.kbd_scanning = true;
                    self.kbd_scancode_set = 2;
                    self.xlate_break = false;
                    self.out_buf.retain(|e| e.aux);
                    self.push_raw(0xFA, false, act);
                    self.push_raw(0xAA, false, act);
                }
                _ => {
                    self.push_raw(0xFA, false, act);
                }
            },
        }
    }

    fn handle_mouse_byte(&mut self, data: u8, act: &mut Actions) {
        match self.mouse_expect {
            MouseExpect::Resolution => {
                self.mouse_expect = MouseExpect::None;
                self.mouse_resolution = data & 0x03;
                self.push_raw(0xFA, true, act);
            }
            MouseExpect::SampleRate => {
                self.mouse_expect = MouseExpect::None;
                self.mouse_sample_rate = data;
                self.mouse_rate_hist = [self.mouse_rate_hist[1], self.mouse_rate_hist[2], data];
                if self.mouse_rate_hist == [200, 100, 80] {
                    self.mouse_id = 3; // IntelliMouse (4-byte wheel packets)
                }
                self.push_raw(0xFA, true, act);
            }
            MouseExpect::None => match data {
                0xE6 => {
                    self.mouse_scaling_2_1 = false;
                    self.push_raw(0xFA, true, act);
                }
                0xE7 => {
                    self.mouse_scaling_2_1 = true;
                    self.push_raw(0xFA, true, act);
                }
                0xE8 => {
                    self.mouse_expect = MouseExpect::Resolution;
                    self.push_raw(0xFA, true, act);
                }
                0xE9 => {
                    let mut flags = 0u8;
                    if self.mouse_scaling_2_1 {
                        flags |= 1 << 4;
                    }
                    if self.mouse_reporting {
                        flags |= 1 << 5;
                    }
                    if !self.mouse_stream {
                        flags |= 1 << 6;
                    }
                    let res = self.mouse_resolution;
                    let rate = self.mouse_sample_rate;
                    self.push_raw(0xFA, true, act);
                    self.push_raw(flags, true, act);
                    self.push_raw(res, true, act);
                    self.push_raw(rate, true, act);
                }
                0xEA => {
                    self.mouse_stream = true;
                    self.push_raw(0xFA, true, act);
                }
                0xEB => {
                    self.push_raw(0xFA, true, act);
                    self.push_raw(0x08, true, act);
                    self.push_raw(0, true, act);
                    self.push_raw(0, true, act);
                    if self.mouse_id == 3 {
                        self.push_raw(0, true, act);
                    }
                }
                0xF0 => {
                    self.mouse_stream = false;
                    self.push_raw(0xFA, true, act);
                }
                0xF2 => {
                    let id = self.mouse_id;
                    self.push_raw(0xFA, true, act);
                    self.push_raw(id, true, act);
                }
                0xF3 => {
                    self.mouse_expect = MouseExpect::SampleRate;
                    self.push_raw(0xFA, true, act);
                }
                0xF4 => {
                    self.mouse_reporting = true;
                    self.push_raw(0xFA, true, act);
                }
                0xF5 => {
                    self.mouse_reporting = false;
                    self.push_raw(0xFA, true, act);
                }
                0xF6 => {
                    self.mouse_reporting = false;
                    self.mouse_stream = true;
                    self.mouse_scaling_2_1 = false;
                    self.mouse_resolution = 2;
                    self.mouse_sample_rate = 100;
                    self.push_raw(0xFA, true, act);
                }
                0xFF => {
                    self.mouse_reporting = false;
                    self.mouse_stream = true;
                    self.mouse_scaling_2_1 = false;
                    self.mouse_resolution = 2;
                    self.mouse_sample_rate = 100;
                    self.mouse_id = 0;
                    self.mouse_rate_hist = [0; 3];
                    self.out_buf.retain(|e| !e.aux);
                    self.push_raw(0xFA, true, act);
                    self.push_raw(0xAA, true, act);
                    self.push_raw(0x00, true, act);
                }
                _ => {
                    self.push_raw(0xFA, true, act);
                }
            },
        }
    }
}

/// Intel 8042 PS/2 keyboard + mouse controller.
pub struct I8042 {
    state: Mutex<State>,
    kbd_irq: Arc<dyn IrqLine>,
    mouse_irq: Arc<dyn IrqLine>,
    on_reset: Box<dyn Fn() + Send + Sync>,
}

impl I8042 {
    pub fn new(
        kbd_irq: Arc<dyn IrqLine>,
        mouse_irq: Arc<dyn IrqLine>,
        on_reset: Box<dyn Fn() + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::new()),
            kbd_irq,
            mouse_irq,
            on_reset,
        })
    }

    /// Port `0x60` (data) handler.
    pub fn data_port(self: &Arc<Self>) -> Arc<dyn PioDevice> {
        Arc::new(PortView { dev: Arc::clone(self), is_cmd: false })
    }

    /// Port `0x64` (status/command) handler.
    pub fn command_port(self: &Arc<Self>) -> Arc<dyn PioDevice> {
        Arc::new(PortView { dev: Arc::clone(self), is_cmd: true })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run_actions(&self, act: Actions) {
        if act.clear_kbd {
            self.kbd_irq.set_level(false);
        }
        if act.clear_aux {
            self.mouse_irq.set_level(false);
        }
        if act.pulse_kbd {
            self.kbd_irq.set_level(false);
            self.kbd_irq.set_level(true);
        }
        if act.pulse_aux {
            self.mouse_irq.set_level(false);
            self.mouse_irq.set_level(true);
        }
        if act.reset {
            (self.on_reset)();
        }
    }

    /// Number of unread bytes currently queued in the 8042 output buffer.
    pub fn pending_count(&self) -> usize {
        self.lock().out_buf.len()
    }

    /// Inject a host key press or release immediately (raises IRQ1 when enabled).
    pub fn inject_key(&self, key: KeyCode, pressed: bool) {
        let mut act = Actions::default();
        {
            let mut st = self.lock();
            if st.ccb & CCB_KBD_DISABLE != 0 || !st.kbd_scanning {
                return;
            }
            if st.kbd_scancode_set == 1 {
                for b in keycode_to_set1(key, pressed) {
                    st.push_raw(b, false, &mut act);
                }
            } else {
                for &b in keycode_to_set2(key, pressed) {
                    st.push_kbd_scancode(b, &mut act);
                }
            }
        }
        self.run_actions(act);
    }

    /// Inject relative mouse motion and button state (raises IRQ12 when enabled).
    /// `dy` uses screen coordinates (+Y = down); PS/2 Y is inverted (+Y = up).
    pub fn inject_mouse_rel(&self, dx: i16, dy: i16, dz: i8, buttons: MouseButtons) {
        let mut act = Actions::default();
        {
            let mut st = self.lock();
            if st.ccb & CCB_AUX_DISABLE != 0 || !st.mouse_reporting || !st.mouse_stream {
                return;
            }
            let dx = dx.clamp(-255, 255);
            let ps2_dy = (-dy).clamp(-255, 255);
            let mut b0 = 0x08 | buttons.to_hid_mask();
            if dx < 0 {
                b0 |= 0x10;
            }
            if ps2_dy < 0 {
                b0 |= 0x20;
            }
            st.push_raw(b0, true, &mut act);
            st.push_raw((dx & 0xFF) as u8, true, &mut act);
            st.push_raw((ps2_dy & 0xFF) as u8, true, &mut act);
            if st.mouse_id == 3 {
                st.push_raw((-dz) as u8, true, &mut act);
            }
        }
        self.run_actions(act);
    }
}

struct PortView {
    dev: Arc<I8042>,
    is_cmd: bool,
}

impl PioDevice for PortView {
    fn read(&self, _offset: u64, data: &mut [u8]) {
        for byte in data.iter_mut() {
            let mut act = Actions::default();
            *byte = if self.is_cmd {
                self.dev.lock().status()
            } else {
                self.dev.lock().read_data(&mut act)
            };
            self.dev.run_actions(act);
        }
    }

    fn write(&self, _offset: u64, data: &[u8]) {
        for &byte in data {
            let mut act = Actions::default();
            if self.is_cmd {
                self.dev.lock().write_cmd(byte, &mut act);
            } else {
                self.dev.lock().write_data(byte, &mut act);
            }
            self.dev.run_actions(act);
        }
    }
}

/// Hardware 8042 Set 2 -> Set 1 scancode translation table.
fn set2_to_set1(code: u8) -> u8 {
    match code {
        0x01 => 0x43, // F9
        0x03 => 0x3F, // F5
        0x04 => 0x3D, // F3
        0x05 => 0x3B, // F1
        0x06 => 0x3C, // F2
        0x07 => 0x58, // F12
        0x09 => 0x44, // F10
        0x0A => 0x42, // F8
        0x0B => 0x40, // F6
        0x0C => 0x3E, // F4
        0x0D => 0x0F, // Tab
        0x0E => 0x29, // Backquote
        0x11 => 0x38, // AltLeft (E0 11 -> E0 38 AltRight)
        0x12 => 0x2A, // ShiftLeft
        0x14 => 0x1D, // ControlLeft (E0 14 -> E0 1D ControlRight)
        0x15 => 0x10, // Q
        0x16 => 0x02, // 1
        0x1A => 0x2C, // Z
        0x1B => 0x1F, // S
        0x1C => 0x1E, // A
        0x1D => 0x11, // W
        0x1E => 0x03, // 2
        0x1F => 0x5B, // SuperLeft (with E0)
        0x21 => 0x2E, // C
        0x22 => 0x2D, // X
        0x23 => 0x20, // D
        0x24 => 0x12, // E
        0x25 => 0x05, // 4
        0x26 => 0x04, // 3
        0x27 => 0x5C, // SuperRight (with E0)
        0x29 => 0x39, // Space
        0x2A => 0x2F, // V
        0x2B => 0x21, // F
        0x2C => 0x14, // T
        0x2D => 0x13, // R
        0x2E => 0x06, // 5
        0x31 => 0x31, // N
        0x32 => 0x30, // B
        0x33 => 0x23, // H
        0x34 => 0x22, // G
        0x35 => 0x15, // Y
        0x36 => 0x07, // 6
        0x3A => 0x32, // M
        0x3B => 0x24, // J
        0x3C => 0x16, // U
        0x3D => 0x08, // 7
        0x3E => 0x09, // 8
        0x41 => 0x33, // Comma
        0x42 => 0x25, // K
        0x43 => 0x17, // I
        0x44 => 0x18, // O
        0x45 => 0x0B, // 0
        0x46 => 0x0A, // 9
        0x49 => 0x34, // Period
        0x4A => 0x35, // Slash (E0 4A -> E0 35 NumpadDivide)
        0x4B => 0x26, // L
        0x4C => 0x27, // Semicolon
        0x4D => 0x19, // P
        0x4E => 0x0C, // Minus
        0x52 => 0x28, // Quote
        0x54 => 0x1A, // BracketLeft
        0x55 => 0x0D, // Equal
        0x58 => 0x3A, // CapsLock
        0x59 => 0x36, // ShiftRight
        0x5A => 0x1C, // Enter (E0 5A -> E0 1C NumpadEnter)
        0x5B => 0x1B, // BracketRight
        0x5D => 0x2B, // Backslash
        0x66 => 0x0E, // Backspace
        0x69 => 0x4F, // Numpad1 / End
        0x6B => 0x4B, // Numpad4 / ArrowLeft
        0x6C => 0x47, // Numpad7 / Home
        0x70 => 0x52, // Numpad0 / Insert
        0x71 => 0x53, // NumpadDecimal / Delete
        0x72 => 0x50, // Numpad2 / ArrowDown
        0x73 => 0x4C, // Numpad5
        0x74 => 0x4D, // Numpad6 / ArrowRight
        0x75 => 0x48, // Numpad8 / ArrowUp
        0x76 => 0x01, // Escape
        0x77 => 0x45, // NumLock
        0x78 => 0x57, // F11
        0x79 => 0x4E, // NumpadAdd
        0x7A => 0x51, // Numpad3 / PageDown
        0x7B => 0x4A, // NumpadSubtract
        0x7C => 0x37, // NumpadMultiply (E0 7C -> E0 37 PrintScreen)
        0x7D => 0x49, // Numpad9 / PageUp
        0x7E => 0x46, // ScrollLock
        0x83 => 0x41, // F7
        other => other,
    }
}

/// PS/2 Set 2 make/break sequence for each [`KeyCode`].
fn keycode_to_set2(key: KeyCode, pressed: bool) -> &'static [u8] {
    use KeyCode::*;
    match (key, pressed) {
        (Pause, true) => &[0xE1, 0x14, 0x77, 0xE1, 0xF0, 0x14, 0xF0, 0x77],
        (Pause, false) => &[],
        (PrintScreen, true) => &[0xE0, 0x12, 0xE0, 0x7C],
        (PrintScreen, false) => &[0xE0, 0xF0, 0x7C, 0xE0, 0xF0, 0x12],
        // Extended (E0-prefixed) keys.
        (ControlRight, true) => &[0xE0, 0x14],
        (ControlRight, false) => &[0xE0, 0xF0, 0x14],
        (AltRight, true) => &[0xE0, 0x11],
        (AltRight, false) => &[0xE0, 0xF0, 0x11],
        (SuperLeft, true) => &[0xE0, 0x1F],
        (SuperLeft, false) => &[0xE0, 0xF0, 0x1F],
        (SuperRight, true) => &[0xE0, 0x27],
        (SuperRight, false) => &[0xE0, 0xF0, 0x27],
        (Insert, true) => &[0xE0, 0x70],
        (Insert, false) => &[0xE0, 0xF0, 0x70],
        (Delete, true) => &[0xE0, 0x71],
        (Delete, false) => &[0xE0, 0xF0, 0x71],
        (Home, true) => &[0xE0, 0x6C],
        (Home, false) => &[0xE0, 0xF0, 0x6C],
        (End, true) => &[0xE0, 0x69],
        (End, false) => &[0xE0, 0xF0, 0x69],
        (PageUp, true) => &[0xE0, 0x7D],
        (PageUp, false) => &[0xE0, 0xF0, 0x7D],
        (PageDown, true) => &[0xE0, 0x7A],
        (PageDown, false) => &[0xE0, 0xF0, 0x7A],
        (ArrowUp, true) => &[0xE0, 0x75],
        (ArrowUp, false) => &[0xE0, 0xF0, 0x75],
        (ArrowDown, true) => &[0xE0, 0x72],
        (ArrowDown, false) => &[0xE0, 0xF0, 0x72],
        (ArrowLeft, true) => &[0xE0, 0x6B],
        (ArrowLeft, false) => &[0xE0, 0xF0, 0x6B],
        (ArrowRight, true) => &[0xE0, 0x74],
        (ArrowRight, false) => &[0xE0, 0xF0, 0x74],
        (NumpadDivide, true) => &[0xE0, 0x4A],
        (NumpadDivide, false) => &[0xE0, 0xF0, 0x4A],
        (NumpadEnter, true) => &[0xE0, 0x5A],
        (NumpadEnter, false) => &[0xE0, 0xF0, 0x5A],
        // Single-byte Set 2 keys.
        (k, true) => match k {
            KeyA => &[0x1C], KeyB => &[0x32], KeyC => &[0x21], KeyD => &[0x23], KeyE => &[0x24],
            KeyF => &[0x2B], KeyG => &[0x34], KeyH => &[0x33], KeyI => &[0x43], KeyJ => &[0x3B],
            KeyK => &[0x42], KeyL => &[0x4B], KeyM => &[0x3A], KeyN => &[0x31], KeyO => &[0x44],
            KeyP => &[0x4D], KeyQ => &[0x15], KeyR => &[0x2D], KeyS => &[0x1B], KeyT => &[0x2C],
            KeyU => &[0x3C], KeyV => &[0x2A], KeyW => &[0x1D], KeyX => &[0x22], KeyY => &[0x35],
            KeyZ => &[0x1A],
            Digit0 => &[0x45], Digit1 => &[0x16], Digit2 => &[0x1E], Digit3 => &[0x26], Digit4 => &[0x25],
            Digit5 => &[0x2E], Digit6 => &[0x36], Digit7 => &[0x3D], Digit8 => &[0x3E], Digit9 => &[0x46],
            F1 => &[0x05], F2 => &[0x06], F3 => &[0x04], F4 => &[0x0C], F5 => &[0x03], F6 => &[0x0B],
            F7 => &[0x83], F8 => &[0x0A], F9 => &[0x01], F10 => &[0x09], F11 => &[0x78], F12 => &[0x07],
            Escape => &[0x76], Backspace => &[0x66], Tab => &[0x0D], Enter => &[0x5A], Space => &[0x29],
            CapsLock => &[0x58], Minus => &[0x4E], Equal => &[0x55], BracketLeft => &[0x54],
            BracketRight => &[0x5B], Backslash => &[0x5D], Semicolon => &[0x4C], Quote => &[0x52],
            Backquote => &[0x0E], Comma => &[0x41], Period => &[0x49], Slash => &[0x4A],
            ShiftLeft => &[0x12], ShiftRight => &[0x59], ControlLeft => &[0x14], AltLeft => &[0x11],
            ScrollLock => &[0x7E], NumLock => &[0x77],
            Numpad0 => &[0x70], Numpad1 => &[0x69], Numpad2 => &[0x72], Numpad3 => &[0x7A],
            Numpad4 => &[0x6B], Numpad5 => &[0x73], Numpad6 => &[0x74], Numpad7 => &[0x6C],
            Numpad8 => &[0x75], Numpad9 => &[0x7D], NumpadDecimal => &[0x71],
            NumpadMultiply => &[0x7C], NumpadSubtract => &[0x7B], NumpadAdd => &[0x79],
            _ => unreachable!(),
        },
        (k, false) => match k {
            KeyA => &[0xF0, 0x1C], KeyB => &[0xF0, 0x32], KeyC => &[0xF0, 0x21], KeyD => &[0xF0, 0x23],
            KeyE => &[0xF0, 0x24], KeyF => &[0xF0, 0x2B], KeyG => &[0xF0, 0x34], KeyH => &[0xF0, 0x33],
            KeyI => &[0xF0, 0x43], KeyJ => &[0xF0, 0x3B], KeyK => &[0xF0, 0x42], KeyL => &[0xF0, 0x4B],
            KeyM => &[0xF0, 0x3A], KeyN => &[0xF0, 0x31], KeyO => &[0xF0, 0x44], KeyP => &[0xF0, 0x4D],
            KeyQ => &[0xF0, 0x15], KeyR => &[0xF0, 0x2D], KeyS => &[0xF0, 0x1B], KeyT => &[0xF0, 0x2C],
            KeyU => &[0xF0, 0x3C], KeyV => &[0xF0, 0x2A], KeyW => &[0xF0, 0x1D], KeyX => &[0xF0, 0x22],
            KeyY => &[0xF0, 0x35], KeyZ => &[0xF0, 0x1A],
            Digit0 => &[0xF0, 0x45], Digit1 => &[0xF0, 0x16], Digit2 => &[0xF0, 0x1E], Digit3 => &[0xF0, 0x26],
            Digit4 => &[0xF0, 0x25], Digit5 => &[0xF0, 0x2E], Digit6 => &[0xF0, 0x36], Digit7 => &[0xF0, 0x3D],
            Digit8 => &[0xF0, 0x3E], Digit9 => &[0xF0, 0x46],
            F1 => &[0xF0, 0x05], F2 => &[0xF0, 0x06], F3 => &[0xF0, 0x04], F4 => &[0xF0, 0x0C],
            F5 => &[0xF0, 0x03], F6 => &[0xF0, 0x0B], F7 => &[0xF0, 0x83], F8 => &[0xF0, 0x0A],
            F9 => &[0xF0, 0x01], F10 => &[0xF0, 0x09], F11 => &[0xF0, 0x78], F12 => &[0xF0, 0x07],
            Escape => &[0xF0, 0x76], Backspace => &[0xF0, 0x66], Tab => &[0xF0, 0x0D], Enter => &[0xF0, 0x5A],
            Space => &[0xF0, 0x29], CapsLock => &[0xF0, 0x58], Minus => &[0xF0, 0x4E], Equal => &[0xF0, 0x55],
            BracketLeft => &[0xF0, 0x54], BracketRight => &[0xF0, 0x5B], Backslash => &[0xF0, 0x5D],
            Semicolon => &[0xF0, 0x4C], Quote => &[0xF0, 0x52], Backquote => &[0xF0, 0x0E],
            Comma => &[0xF0, 0x41], Period => &[0xF0, 0x49], Slash => &[0xF0, 0x4A],
            ShiftLeft => &[0xF0, 0x12], ShiftRight => &[0xF0, 0x59], ControlLeft => &[0xF0, 0x14],
            AltLeft => &[0xF0, 0x11], ScrollLock => &[0xF0, 0x7E], NumLock => &[0xF0, 0x77],
            Numpad0 => &[0xF0, 0x70], Numpad1 => &[0xF0, 0x69], Numpad2 => &[0xF0, 0x72],
            Numpad3 => &[0xF0, 0x7A], Numpad4 => &[0xF0, 0x6B], Numpad5 => &[0xF0, 0x73],
            Numpad6 => &[0xF0, 0x74], Numpad7 => &[0xF0, 0x6C], Numpad8 => &[0xF0, 0x75],
            Numpad9 => &[0xF0, 0x7D], NumpadDecimal => &[0xF0, 0x71], NumpadMultiply => &[0xF0, 0x7C],
            NumpadSubtract => &[0xF0, 0x7B], NumpadAdd => &[0xF0, 0x79],
            _ => unreachable!(),
        },
    }
}

/// Direct Set 1 sequence when the guest explicitly selected scancode set 1.
fn keycode_to_set1(key: KeyCode, pressed: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut brk = false;
    for &b in keycode_to_set2(key, pressed) {
        if b == 0xF0 {
            brk = true;
            continue;
        }
        let mut t = set2_to_set1(b);
        if brk {
            t |= 0x80;
            brk = false;
        }
        out.push(t);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    struct TestIrq {
        pulses: AtomicUsize,
        level: AtomicBool,
    }

    impl TestIrq {
        fn new() -> Arc<Self> {
            Arc::new(Self { pulses: AtomicUsize::new(0), level: AtomicBool::new(false) })
        }
        fn pulses(&self) -> usize {
            self.pulses.load(Ordering::SeqCst)
        }
    }

    impl IrqLine for TestIrq {
        fn set_level(&self, asserted: bool) {
            let prev = self.level.swap(asserted, Ordering::SeqCst);
            if !prev && asserted {
                self.pulses.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    fn rd(port: &Arc<dyn PioDevice>) -> u8 {
        let mut b = [0u8; 1];
        port.read(0, &mut b);
        b[0]
    }

    fn wr(port: &Arc<dyn PioDevice>, val: u8) {
        port.write(0, &[val]);
    }

    struct Fixture {
        dev: Arc<I8042>,
        data: Arc<dyn PioDevice>,
        cmd: Arc<dyn PioDevice>,
        kbd_irq: Arc<TestIrq>,
        mouse_irq: Arc<TestIrq>,
        resets: Arc<AtomicUsize>,
    }

    fn setup() -> Fixture {
        let kbd_irq = TestIrq::new();
        let mouse_irq = TestIrq::new();
        let resets = Arc::new(AtomicUsize::new(0));
        let r = Arc::clone(&resets);
        let dev = I8042::new(
            Arc::clone(&kbd_irq) as Arc<dyn IrqLine>,
            Arc::clone(&mouse_irq) as Arc<dyn IrqLine>,
            Box::new(move || {
                r.fetch_add(1, Ordering::SeqCst);
            }),
        );
        let data = dev.data_port();
        let cmd = dev.command_port();
        Fixture { dev, data, cmd, kbd_irq, mouse_irq, resets }
    }

    #[test]
    fn self_test_ccb_and_keyboard_identify() {
        let f = setup();
        wr(&f.cmd, 0xAA);
        assert_ne!(rd(&f.cmd) & STAT_OBF, 0);
        assert_eq!(rd(&f.data), 0x55);
        assert_ne!(rd(&f.cmd) & STAT_SYS, 0);

        wr(&f.cmd, 0x20);
        let ccb = rd(&f.data);
        assert_ne!(ccb & CCB_XLATE, 0);

        // Identify with XLATE enabled -> 0xFA, 0xAB, 0x41.
        wr(&f.data, 0xF2);
        assert_eq!(rd(&f.data), 0xFA);
        assert_eq!(rd(&f.data), 0xAB);
        assert_eq!(rd(&f.data), 0x41);

        // Disable XLATE and re-identify -> 0xFA, 0xAB, 0x83.
        wr(&f.cmd, 0x60);
        wr(&f.data, ccb & !CCB_XLATE);
        wr(&f.data, 0xF2);
        assert_eq!(rd(&f.data), 0xFA);
        assert_eq!(rd(&f.data), 0xAB);
        assert_eq!(rd(&f.data), 0x83);
    }

    #[test]
    fn inject_key_translates_set2_to_set1_and_pulses_irq1() {
        let f = setup();
        f.dev.inject_key(KeyCode::KeyA, true);
        f.dev.inject_key(KeyCode::KeyA, false);
        assert_eq!(f.kbd_irq.pulses(), 1);
        assert_eq!(rd(&f.cmd) & (STAT_OBF | STAT_MOBF), STAT_OBF);
        assert_eq!(rd(&f.data), 0x1E, "Set 1 make for A");
        assert_eq!(f.kbd_irq.pulses(), 2, "next queued byte re-pulses IRQ1");
        assert_eq!(rd(&f.data), 0x9E, "Set 1 break for A");
        assert_eq!(rd(&f.cmd) & STAT_OBF, 0);

        // Extended key: ArrowDown make (E0 50) + break (E0 D0).
        f.dev.inject_key(KeyCode::ArrowDown, true);
        f.dev.inject_key(KeyCode::ArrowDown, false);
        assert_eq!([rd(&f.data), rd(&f.data), rd(&f.data), rd(&f.data)], [0xE0, 0x50, 0xE0, 0xD0]);
    }

    #[test]
    fn aux_mouse_intellimouse_sequence_and_packets_pulse_irq12() {
        let f = setup();
        // Enable aux port and aux IRQ.
        wr(&f.cmd, 0xA8);
        wr(&f.cmd, 0x20);
        let ccb = rd(&f.data);
        wr(&f.cmd, 0x60);
        wr(&f.data, ccb | CCB_AUX_INT);

        // IntelliMouse magic sample-rate sequence: 200, 100, 80.
        for rate in [200u8, 100, 80] {
            wr(&f.cmd, 0xD4);
            wr(&f.data, 0xF3);
            assert_eq!(rd(&f.data), 0xFA);
            wr(&f.cmd, 0xD4);
            wr(&f.data, rate);
            assert_eq!(rd(&f.data), 0xFA);
        }
        wr(&f.cmd, 0xD4);
        wr(&f.data, 0xF2);
        assert_eq!(rd(&f.data), 0xFA);
        assert_eq!(rd(&f.data), 0x03, "IntelliMouse ID");

        // Enable reporting and inject motion + wheel.
        wr(&f.cmd, 0xD4);
        wr(&f.data, 0xF4);
        assert_eq!(rd(&f.data), 0xFA);

        let before = f.mouse_irq.pulses();
        f.dev.inject_mouse_rel(10, -5, 1, MouseButtons { left: true, right: false, middle: false });
        assert!(f.mouse_irq.pulses() > before);
        assert_ne!(rd(&f.cmd) & STAT_MOBF, 0, "aux bit set for mouse packet");
        let pkt = [rd(&f.data), rd(&f.data), rd(&f.data), rd(&f.data)];
        assert_eq!(pkt[0], 0x08 | 0x01); // left button, positive dx, positive ps2_dy (+5)
        assert_eq!(pkt[1], 10);
        assert_eq!(pkt[2], 5);
        assert_eq!(pkt[3], (-1i8) as u8);
    }

    #[test]
    fn command_0xfe_triggers_reset_callback_without_deadlock() {
        let f = setup();
        wr(&f.cmd, 0xFE);
        assert_eq!(f.resets.load(Ordering::SeqCst), 1);
    }
}
