//! # exo-usb-hid - USB HID Boot Protocol Decoder (Keyboard and Mouse) for Exo-OS
//!
//! USB Device Class Definition for Human Interface Devices (HID) v1.11 specification.
//! Decodes raw input frames and generates InputEventWire structures
//! sent to input_server via INPUT_MSG_PUSH.

#![no_std]

// No unnecessary dependencies
use exo_syscall_abi as syscall;

// -- USB HID Modifiers --------------------------------------------------------
pub const HID_MOD_LCTRL: u8  = 1 << 0;
pub const HID_MOD_LSHIFT: u8 = 1 << 1;
pub const HID_MOD_LALT: u8   = 1 << 2;
pub const HID_MOD_LMETA: u8  = 1 << 3;
pub const HID_MOD_RCTRL: u8  = 1 << 4;
pub const HID_MOD_RSHIFT: u8 = 1 << 5;
pub const HID_MOD_RALT: u8   = 1 << 6;
pub const HID_MOD_RMETA: u8  = 1 << 7;

/// Decoder for USB HID Boot Protocol keyboard (8-byte report)
pub struct UsbHidKeyboard {
    prev_report: [u8; 8],
}

impl UsbHidKeyboard {
    pub const fn new() -> Self {
        Self {
            prev_report: [0u8; 8],
        }
    }

    /// Parses an 8-byte HID report:
    /// - byte 0: modifiers (Ctrl, Shift, Alt, Meta)
    /// - byte 1: reserved (0)
    /// - bytes 2..8: up to 6 simultaneously active keys (USB keycodes)
    ///
    /// Invokes callback for each pressed or released key.
    pub fn process_report<F>(&mut self, report: &[u8; 8], mut callback: F)
    where
        F: FnMut(syscall::InputEventWire),
    {
        let modifiers = report[0];
        let shift = (modifiers & (HID_MOD_LSHIFT | HID_MOD_RSHIFT)) != 0;
        let ctrl = (modifiers & (HID_MOD_LCTRL | HID_MOD_RCTRL)) != 0;
        let alt = (modifiers & (HID_MOD_LALT | HID_MOD_RALT)) != 0;
        let meta = (modifiers & (HID_MOD_LMETA | HID_MOD_RMETA)) != 0;

        let mut mod_bits = 0u8;
        if shift { mod_bits |= syscall::INPUT_MOD_SHIFT; }
        if ctrl  { mod_bits |= syscall::INPUT_MOD_CTRL;  }
        if alt   { mod_bits |= syscall::INPUT_MOD_ALT;   }
        if meta  { mod_bits |= syscall::INPUT_MOD_META;  }

        // 1. Detect released keys (present in prev, absent from current)
        for &prev_key in &self.prev_report[2..8] {
            if prev_key != 0 && !report[2..8].contains(&prev_key) {
                let ascii = hid_to_ascii(prev_key, shift);
                callback(syscall::InputEventWire {
                    device: syscall::INPUT_DEVICE_KEYBOARD,
                    state: syscall::INPUT_KEY_RELEASED,
                    code: prev_key as u16,
                    value: 0,
                    ascii,
                    modifiers: mod_bits,
                    _pad: [0; 4],
                });
            }
        }

        // 2. Detect newly pressed keys (present in current, absent from prev)
        for &curr_key in &report[2..8] {
            if curr_key != 0 && !self.prev_report[2..8].contains(&curr_key) {
                let ascii = hid_to_ascii(curr_key, shift);
                callback(syscall::InputEventWire {
                    device: syscall::INPUT_DEVICE_KEYBOARD,
                    state: syscall::INPUT_KEY_PRESSED,
                    code: curr_key as u16,
                    value: 1,
                    ascii,
                    modifiers: mod_bits,
                    _pad: [0; 4],
                });
            }
        }

        self.prev_report = *report;
    }
}

/// Decoder for USB HID Boot Protocol mouse (3- or 4-byte report)
pub struct UsbHidMouse {
    prev_buttons: u8,
}

impl UsbHidMouse {
    pub const fn new() -> Self {
        Self { prev_buttons: 0 }
    }

    /// Parses a mouse report:
    /// - byte 0: buttons (bit 0 = left, bit 1 = right, bit 2 = middle)
    /// - byte 1: signed X displacement (i8)
    /// - byte 2: signed Y displacement (i8)
    /// - byte 3 (optional): scroll wheel (i8)
    pub fn process_report<F>(&mut self, report: &[u8], mut callback: F)
    where
        F: FnMut(syscall::InputEventWire),
    {
        if report.len() < 3 {
            return;
        }

        let buttons = report[0];
        let dx = report[1] as i8;
        let dy = report[2] as i8;

        // Left button
        let left_pressed = (buttons & 1) != 0;
        let prev_left = (self.prev_buttons & 1) != 0;
        if left_pressed != prev_left {
            callback(syscall::InputEventWire {
                device: syscall::INPUT_DEVICE_MOUSE,
                state: if left_pressed { syscall::INPUT_KEY_PRESSED } else { syscall::INPUT_KEY_RELEASED },
                code: 1, // Button 1 (Left)
                value: if left_pressed { 1 } else { 0 },
                ascii: 0,
                modifiers: 0,
                _pad: [0; 4],
            });
        }

        // Mouse movement
        if dx != 0 || dy != 0 {
            callback(syscall::InputEventWire {
                device: syscall::INPUT_DEVICE_MOUSE,
                state: syscall::INPUT_KEY_PRESSED,
                code: 0, // Movement
                value: dx as i16,
                ascii: dy as u8,
                modifiers: 0,
                _pad: [0; 4],
            });
        }

        self.prev_buttons = buttons;
    }
}

/// Sends an InputEventWire structure to input_server via INPUT_MSG_PUSH.
pub fn push_input_event(event: syscall::InputEventWire) {
    let req = syscall::InputRequest {
        sender_pid: 0,
        msg_type: syscall::INPUT_MSG_PUSH,
        reply_endpoint: 0,
        event,
    };
    unsafe {
        let _ = syscall::syscall6(
            syscall::SYS_IPC_SEND,
            syscall::INPUT_SERVER_ENDPOINT,
            &req as *const syscall::InputRequest as u64,
            core::mem::size_of::<syscall::InputRequest>() as u64,
            0,
            0,
            0,
        );
    }
}

/// Converts a USB HID usage code to its standard ASCII character.
pub fn hid_to_ascii(usage: u8, shift: bool) -> u8 {
    match usage {
        // Letters a-z / A-Z
        0x04..=0x1D => {
            let base = if shift { b'A' } else { b'a' };
            base + (usage - 0x04)
        }
        // Digits 1-9
        0x1E..=0x26 => {
            if shift {
                match usage {
                    0x1E => b'!',
                    0x1F => b'@',
                    0x20 => b'#',
                    0x21 => b'$',
                    0x22 => b'%',
                    0x23 => b'^',
                    0x24 => b'&',
                    0x25 => b'*',
                    0x26 => b'(',
                    _ => 0,
                }
            } else {
                b'1' + (usage - 0x1E)
            }
        }
        // Digit 0
        0x27 => if shift { b')' } else { b'0' },
        0x28 => b'\n',   // Enter
        0x29 => 27,      // Escape
        0x2A => 0x08,    // Backspace
        0x2B => b'\t',   // Tab
        0x2C => b' ',    // Space
        0x2D => if shift { b'_' } else { b'-' },
        0x2E => if shift { b'+' } else { b'=' },
        0x2F => if shift { b'{' } else { b'[' },
        0x30 => if shift { b'}' } else { b']' },
        0x31 => if shift { b'|' } else { b'\\' },
        0x33 => if shift { b':' } else { b';' },
        0x34 => if shift { b'"' } else { b'\'' },
        0x35 => if shift { b'~' } else { b'`' },
        0x36 => if shift { b'<' } else { b',' },
        0x37 => if shift { b'>' } else { b'.' },
        0x38 => if shift { b'?' } else { b'/' },
        _ => 0,
    }
}
