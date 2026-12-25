//! # exo-usb-hid - USB HID Boot Protocol Decoder (Keyboard and Mouse) for Exo-OS
//!
//! USB Device Class Definition for Human Interface Devices (HID) v1.11 specification.
//! Decodes raw input frames and generates InputEventWire structures
//! sent to input_server via INPUT_MSG_PUSH.

#![no_std]

use exo_ps2_input::keyboard::hid_to_ascii;
use exo_ps2_input::mouse::{MOUSE_DX, MOUSE_DY, MOUSE_LEFT, MOUSE_MIDDLE, MOUSE_RIGHT, MOUSE_WHEEL};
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

impl Default for UsbHidKeyboard {
    fn default() -> Self {
        Self::new()
    }
}

/// First key code of the modifiers: left Ctrl. The bits of byte 0 follow in order.
const FIRST_MODIFIER: u8 = 0xE0;

impl UsbHidKeyboard {
    pub const fn new() -> Self {
        Self { prev_report: [0u8; 8] }
    }

    /// Parses an 8-byte HID report:
    /// - byte 0: modifiers (Ctrl, Shift, Alt, Meta)
    /// - byte 1: reserved (0)
    /// - bytes 2..8: up to 6 simultaneously active keys (USB keycodes)
    ///
    /// Gives the same events as the PS/2 driver, modifiers included.
    pub fn process_report(&mut self, report: &[u8; 8], mut callback: impl FnMut(syscall::InputEventWire)) {
        // Too many keys at once: the keyboard no longer knows which ones, nothing has changed.
        if report[2..].iter().any(|key| (1..=3).contains(key)) {
            return;
        }
        let modifiers = report[0];
        let has = |bits: u8| modifiers & bits != 0;
        let (shift, ctrl) = (has(HID_MOD_LSHIFT | HID_MOD_RSHIFT), has(HID_MOD_LCTRL | HID_MOD_RCTRL));
        let mut mod_bits = 0u8;
        for (held, bit) in [
            (shift, syscall::INPUT_MOD_SHIFT),
            (ctrl, syscall::INPUT_MOD_CTRL),
            (has(HID_MOD_LALT | HID_MOD_RALT), syscall::INPUT_MOD_ALT),
            (has(HID_MOD_LMETA | HID_MOD_RMETA), syscall::INPUT_MOD_META),
        ] {
            mod_bits |= if held { bit } else { 0 };
        }
        let mut send = |key: u8, pressed: bool| {
            let code = u16::from(key);
            callback(syscall::InputEventWire {
                device: syscall::INPUT_DEVICE_KEYBOARD,
                state: if pressed { syscall::INPUT_KEY_PRESSED } else { syscall::INPUT_KEY_RELEASED },
                code,
                value: pressed.into(),
                ascii: if pressed { hid_to_ascii(code, shift, ctrl) } else { 0 },
                modifiers: mod_bits,
                _pad: [0; 4],
            });
        };

        let old = self.prev_report;
        for bit in (0..8).filter(|bit| (old[0] ^ modifiers) >> bit & 1 != 0) {
            send(FIRST_MODIFIER + bit, modifiers >> bit & 1 != 0);
        }
        for &key in old[2..].iter().filter(|key| **key != 0 && !report[2..].contains(key)) {
            send(key, false);
        }
        for (i, &key) in report[2..].iter().enumerate() {
            // A key given twice is one key.
            if key != 0 && !old[2..].contains(&key) && !report[2..2 + i].contains(&key) {
                send(key, true);
            }
        }
        self.prev_report = *report;
    }
}

/// Decoder for USB HID Boot Protocol mouse (3- or 4-byte report)
#[derive(Default)]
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
    /// - byte 2: signed Y displacement (i8), down is positive
    /// - byte 3 (optional): scroll wheel (i8), away from the user is positive
    ///
    /// Gives the same events as the PS/2 driver, where the wheel turns the other way.
    pub fn process_report(&mut self, report: &[u8], mut callback: impl FnMut(syscall::InputEventWire)) {
        let &[buttons, dx, dy, ref rest @ ..] = report else { return };
        let mut send = |code: u16, value: i16| {
            callback(syscall::InputEventWire {
                device: syscall::INPUT_DEVICE_MOUSE,
                state: if value == 0 { syscall::INPUT_KEY_RELEASED } else { syscall::INPUT_KEY_PRESSED },
                code,
                value,
                ascii: 0,
                modifiers: 0,
                _pad: [0; 4],
            });
        };
        let wheel = rest.first().map_or(0, |&dz| -i16::from(dz as i8));
        for (code, moved) in [(MOUSE_DX, i16::from(dx as i8)), (MOUSE_DY, i16::from(dy as i8)), (MOUSE_WHEEL, wheel)] {
            if moved != 0 {
                send(code, moved);
            }
        }
        for (bit, code) in [MOUSE_LEFT, MOUSE_RIGHT, MOUSE_MIDDLE].into_iter().enumerate() {
            if (self.prev_buttons ^ buttons) >> bit & 1 != 0 {
                send(code, i16::from(buttons >> bit & 1));
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    fn keys(keyboard: &mut UsbHidKeyboard, report: [u8; 8]) -> Vec<(u16, i16, u8)> {
        let mut events = Vec::new();
        keyboard.process_report(&report, |e| events.push((e.code, e.value, e.ascii)));
        events
    }

    #[test]
    fn typing_shift_a_then_ctrl_c() {
        let mut keyboard = UsbHidKeyboard::new();
        assert_eq!(keys(&mut keyboard, [HID_MOD_LSHIFT, 0, 4, 0, 0, 0, 0, 0]), [(0xE1, 1, 0), (4, 1, b'A')]);
        assert_eq!(keys(&mut keyboard, [HID_MOD_LSHIFT, 0, 4, 0, 0, 0, 0, 0]), []);
        assert_eq!(keys(&mut keyboard, [0; 8]), [(0xE1, 0, 0), (4, 0, 0)]);
        assert_eq!(keys(&mut keyboard, [HID_MOD_LCTRL, 0, 6, 0, 0, 0, 0, 0]), [(0xE0, 1, 0), (6, 1, 3)]);
    }

    #[test]
    fn a_full_or_confused_keyboard_does_not_invent_keys() {
        let mut keyboard = UsbHidKeyboard::new();
        assert_eq!(keys(&mut keyboard, [0, 0, 4, 5, 6, 7, 8, 9]).len(), 6);
        // Error roll-over: nothing is pressed or released.
        assert_eq!(keys(&mut keyboard, [0, 0, 1, 1, 1, 1, 1, 1]), []);
        assert_eq!(keys(&mut keyboard, [0, 0, 4, 5, 6, 7, 8, 9]), []);
        assert_eq!(keys(&mut keyboard, [0, 0, 10, 10, 10, 0, 0, 0]).iter().filter(|k| k.1 == 1).count(), 1);
    }

    #[test]
    fn a_mouse_moves_clicks_and_scrolls() {
        let mut mouse = UsbHidMouse::new();
        let mut events = |report: &[u8]| {
            let mut events = Vec::new();
            mouse.process_report(report, |e| events.push((e.code, e.value)));
            events
        };
        assert_eq!(events(&[1, 5, 0xFF, 1]), [(MOUSE_DX, 5), (MOUSE_DY, -1), (MOUSE_WHEEL, -1), (MOUSE_LEFT, 1)]);
        assert_eq!(events(&[1, 0, 0]), []);
        assert_eq!(events(&[2, 0x80, 0]), [(MOUSE_DX, -128), (MOUSE_LEFT, 0), (MOUSE_RIGHT, 1)]);
        assert_eq!(events(&[0, 1]), [], "too short");
    }
}
