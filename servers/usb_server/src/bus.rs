//! The devices: how they are found, set up, listened to and forgotten.

use crate::descriptors::{parse_configuration, Listener, Role, Storage, MAX_CONFIGURATION};
use crate::hw::{Dma, Hw, PAGE};
use crate::xhci::{EndpointSetup, SlotSetup, UsbError, Xhci, BULK_IN, BULK_OUT, MAX_SLOTS};
use exo_syscall_abi::InputEventWire;
use exo_usb_hid::{UsbHidKeyboard, UsbHidMouse};

/// Hubs behind hubs: the specification allows five.
const MAX_DEPTH: u8 = 5;
/// Ports used on a hub: a route has four bits for each.
const MAX_HUB_PORTS: u8 = 15;

const SPEED_FULL: u32 = 1;
const SPEED_LOW: u32 = 2;
const SPEED_HIGH: u32 = 3;
const SPEED_SUPER: u32 = 4;

const GET_STATUS: u8 = 0;
const CLEAR_FEATURE: u8 = 1;
const SET_FEATURE: u8 = 3;
const GET_DESCRIPTOR: u8 = 6;
const SET_CONFIGURATION: u8 = 9;
const HID_SET_IDLE: u8 = 0x0A;
const HID_SET_PROTOCOL: u8 = 0x0B;

const PORT_RESET: u8 = 4;
const PORT_POWER: u8 = 8;

enum Driver {
    Keyboard(UsbHidKeyboard),
    Mouse(UsbHidMouse),
    /// Which ports changed, as a bitmap.
    Hub,
}

struct Device {
    setup: SlotSetup,
    /// Slot of the hub it is plugged into, 0 for the controller, and its port there.
    parent: (u8, u8),
    depth: u8,
    drivers: [Option<Driver>; 4],
    errors: u8,
    storage: Option<Storage>,
    /// Never the same twice: another device can get the same slot.
    number: u64,
}

/// A stick, for as long as it stays plugged in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StickId {
    slot: u8,
    number: u64,
}

pub struct Bus<H: Hw> {
    pub usb: Xhci<H>,
    devices: [Option<Device>; MAX_SLOTS + 1],
    started: bool,
    plugged: u64,
    /// Where the blocks of the sticks pass. Taken when the first one comes.
    transfer: Option<Dma>,
}

impl StickId {
    pub const fn number(self) -> u64 {
        self.number
    }
}

/// Places of the endpoints of a stick in `Xhci::configure`.
const STICK_INPUT: usize = 0;
const STICK_OUTPUT: usize = 1;
/// Largest transfer: a controller cannot cross a multiple of 64 KiB.
pub const TRANSFER: usize = 64 * 1024;

/// What happened, for the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum News {
    Found(Role),
    Stick(StickId),
    /// A device without a driver here.
    Ignored { class: u8 },
    Gone,
    Failed(UsbError),
}

impl<H: Hw> Bus<H> {
    pub fn start(hw: H) -> Result<Self, UsbError> {
        Ok(Self { usb: Xhci::start(hw)?, devices: [const { None }; MAX_SLOTS + 1], started: false, plugged: 0, transfer: None })
    }

    /// Handles everything that happened since the last call.
    pub fn work(&mut self, input: &mut dyn FnMut(InputEventWire), news: &mut dyn FnMut(News)) {
        if !self.started {
            self.started = true;
            for port in 1..=self.usb.ports {
                self.restart_root_port(port, input, news);
            }
        }
        self.usb.poll();
        while let Some(port) = self.usb.next_changed_port() {
            if self.usb.has_moved(port, self.is_known((0, port))) {
                self.restart_root_port(port, input, news);
            }
        }
        for slot in 1..=MAX_SLOTS as u8 {
            for number in 0..4 {
                self.read_report(slot, number, input, news);
            }
        }
    }

    // ── Sticks ───────────────────────────────────────────────────────────────

    fn stick(&self, stick: StickId) -> Result<Storage, UsbError> {
        let device = self.devices[usize::from(stick.slot)].as_ref().filter(|device| device.number == stick.number);
        device.and_then(|device| device.storage).ok_or(UsbError::Unplugged)
    }

    pub fn is_plugged(&self, stick: StickId) -> bool {
        self.stick(stick).is_ok()
    }

    /// 64 KiB that start at a multiple of 64 KiB.
    fn transfer_memory(&mut self) -> Result<Dma, UsbError> {
        if self.transfer.is_none() {
            const PAGES: usize = TRANSFER / PAGE;
            let area = self.usb.hw.dma(2 * PAGES).ok_or(UsbError::NoMemory)?;
            let skipped = (area.bus().next_multiple_of(TRANSFER as u64) - area.bus()) as usize / PAGE;
            self.transfer = Some(area.pages(skipped, PAGES));
        }
        self.transfer.ok_or(UsbError::NoMemory)
    }

    /// Moves at most [`TRANSFER`] bytes. The keyboards and the mice are still heard meanwhile.
    fn bulk(&mut self, stick: StickId, number: usize, size: usize, input: &mut dyn FnMut(InputEventWire)) -> Result<usize, UsbError> {
        /// A stick that writes can keep its answer for seconds.
        const LIMIT_MS: u64 = 20_000;
        const LOOKS_BEFORE_A_PAUSE: u32 = 200;
        self.stick(stick)?;
        let memory = self.transfer_memory()?;
        self.usb.start_bulk(stick.slot, number, memory.bus(), size)?;
        let (end, mut looks) = (self.usb.hw.now_ms() + LIMIT_MS, 0);
        loop {
            self.usb.poll();
            if let Some(result) = self.usb.bulk_result(stick.slot, number) {
                return result;
            }
            if self.usb.is_dead() {
                return Err(UsbError::Unplugged);
            }
            looks += 1;
            if looks < LOOKS_BEFORE_A_PAUSE {
                core::hint::spin_loop();
                continue;
            }
            for slot in 1..=MAX_SLOTS as u8 {
                if self.devices[usize::from(slot)].as_ref().is_some_and(|device| device.setup.hub_ports == 0 && device.storage.is_none()) {
                    (0..4).for_each(|number| self.read_report(slot, number, input, &mut |_| ()));
                }
            }
            // Unplugged: its port says so, and no answer will come.
            let root_port = self.devices[usize::from(stick.slot)].as_ref().map_or(0, |device| device.setup.root_port);
            if root_port == 0 || !self.usb.has_device(root_port) || self.usb.hw.now_ms() > end {
                self.usb.stop_bulk(stick.slot, number);
                return Err(UsbError::Timeout);
            }
            self.usb.hw.pause_ms(1);
        }
    }

    pub fn send(&mut self, stick: StickId, data: &[u8], input: &mut dyn FnMut(InputEventWire)) -> Result<(), UsbError> {
        self.transfer_memory()?.copy_in(0, data);
        let sent = self.bulk(stick, STICK_OUTPUT, data.len(), input)?;
        if sent == data.len() { Ok(()) } else { Err(UsbError::BadAnswer) }
    }

    pub fn receive(&mut self, stick: StickId, out: &mut [u8], input: &mut dyn FnMut(InputEventWire)) -> Result<usize, UsbError> {
        let got = self.bulk(stick, STICK_INPUT, out.len(), input)?.min(out.len());
        self.transfer_memory()?.copy_out(0, &mut out[..got]);
        Ok(got)
    }

    /// Both sides forget that an endpoint has refused.
    pub fn unblock(&mut self, stick: StickId, is_input: bool) -> Result<(), UsbError> {
        const ENDPOINT: u8 = 0x02;
        const HALT: u8 = 0;
        let storage = self.stick(stick)?;
        let (number, endpoint) = if is_input { (STICK_INPUT, 0x80 | storage.input.0) } else { (STICK_OUTPUT, storage.output.0) };
        self.usb.revive(stick.slot, number);
        self.usb.control(stick.slot, [ENDPOINT, CLEAR_FEATURE, HALT, 0, endpoint, 0, 0, 0], &mut []).map(drop)
    }

    /// "Reset recovery" of the specification.
    pub fn reset_stick(&mut self, stick: StickId) -> Result<(), UsbError> {
        const RESET: u8 = 0xFF;
        let storage = self.stick(stick)?;
        let reset = self.usb.control(stick.slot, [0x21, RESET, 0, 0, storage.interface, 0, 0, 0], &mut []);
        self.unblock(stick, true)?;
        self.unblock(stick, false)?;
        reset.map(drop)
    }

    /// Number of the last unit of a card reader. Many sticks refuse the question: they have one.
    pub fn last_unit(&mut self, stick: StickId) -> u8 {
        const LAST_UNIT: u8 = 0xFE;
        let Ok(storage) = self.stick(stick) else { return 0 };
        let mut last = [0u8; 1];
        let answer = self.usb.control(stick.slot, [0xA1, LAST_UNIT, 0, 0, storage.interface, 0, 0, 0], &mut last);
        if answer == Ok(1) { last[0] } else { 0 }
    }

    fn restart_root_port(&mut self, port: u8, input: &mut dyn FnMut(InputEventWire), news: &mut dyn FnMut(News)) {
        self.forget((0, port), input, news);
        let describe = |speed| SlotSetup { speed, root_port: port, ..Default::default() };
        self.start_device((0, port), 0, describe, news);
    }

    /// Starts the device plugged at `place`, if there is one.
    fn start_device(
        &mut self,
        place: (u8, u8),
        depth: u8,
        describe: impl Fn(u32) -> SlotSetup,
        news: &mut dyn FnMut(News),
    ) {
        const ATTEMPTS: u8 = 3;
        for attempt in 1..=ATTEMPTS {
            match self.try_device(place, depth, attempt, &describe, news) {
                Ok(()) => return,
                Err(error) if attempt == ATTEMPTS => news(News::Failed(error)),
                Err(_) => {}
            }
        }
    }

    fn try_device(
        &mut self,
        place: (u8, u8),
        depth: u8,
        attempt: u8,
        describe: &impl Fn(u32) -> SlotSetup,
        news: &mut dyn FnMut(News),
    ) -> Result<(), UsbError> {
        let Some(speed) = self.reset_place(place, attempt > 1)? else { return Ok(()) };
        let setup = describe(speed);
        // Many devices only know the sequence of Windows: a first question, then another reset.
        if speed < SPEED_SUPER && attempt != 2 {
            self.first_question(&setup);
            if self.reset_place(place, true)?.is_none() {
                return Ok(());
            }
        }
        let slot = self.usb.new_slot()?;
        let kept = self.set_up(slot, setup, place, depth, news);
        if kept != Ok(true) {
            self.devices[usize::from(slot)] = None;
            self.usb.free_slot(slot);
        }
        kept.map(drop)
    }

    fn reset_place(&mut self, (hub, port): (u8, u8), again: bool) -> Result<Option<u32>, UsbError> {
        match self.devices[usize::from(hub)].as_ref().map(|hub| hub.setup.speed) {
            Some(hub_speed) => self.open_hub_port(hub, port, hub_speed),
            None if hub == 0 => Ok(self.usb.open_port(port, again)),
            None => Ok(None),
        }
    }

    /// Whatever the answer is, it does not matter.
    fn first_question(&mut self, setup: &SlotSetup) {
        let size = if setup.speed == SPEED_LOW { 8 } else { 64 };
        if let Ok(slot) = self.usb.new_slot() {
            if self.usb.address(slot, setup, size, false).is_ok() {
                let _ = self.usb.control(slot, [0x80, GET_DESCRIPTOR, 0, 1, 0, 0, 0, 0], &mut [0; 64][..size.into()]);
            }
            self.usb.free_slot(slot);
        }
    }

    fn set_up(
        &mut self,
        slot: u8,
        mut setup: SlotSetup,
        parent: (u8, u8),
        depth: u8,
        news: &mut dyn FnMut(News),
    ) -> Result<bool, UsbError> {
        let guess = match setup.speed {
            SPEED_LOW | SPEED_FULL => 8,
            SPEED_HIGH => 64,
            _ => 512,
        };
        self.usb.address(slot, &setup, guess, true)?;
        self.usb.hw.pause_ms(10);
        let mut device = [0u8; 18];
        self.read_descriptor(slot, 1, &mut device[..8])?;
        if setup.speed == SPEED_FULL && device[7] != 8 {
            let size = device[7];
            if !matches!(size, 16 | 32 | 64) {
                return Err(UsbError::BadAnswer);
            }
            self.usb.set_control_packet(slot, &setup, size.into())?;
        }
        self.read_descriptor(slot, 1, &mut device)?;

        let mut bytes = [0u8; MAX_CONFIGURATION];
        self.read_descriptor(slot, 2, &mut bytes[..9])?;
        let total = usize::from(u16::from_le_bytes([bytes[2], bytes[3]])).clamp(9, MAX_CONFIGURATION);
        let read = self.usb.control(slot, [0x80, GET_DESCRIPTOR, 0, 2, 0, 0, 0, 0], &mut bytes[..total])?;
        let class = device[4];
        let configuration = parse_configuration(&bytes[..read], class).ok_or(UsbError::BadAnswer)?;
        if configuration.listeners[0].is_none() && configuration.storage.is_none() {
            news(News::Ignored { class: if class == 0 { bytes[14] } else { class } });
            return Ok(false);
        }
        self.usb.control(slot, [0, SET_CONFIGURATION, configuration.value, 0, 0, 0, 0, 0], &mut [])?;

        let is_hub = configuration.listeners.iter().flatten().any(|l| l.role == Role::Hub);
        if is_hub {
            if depth >= MAX_DEPTH {
                return Err(UsbError::Unsupported);
            }
            setup.hub_ports = self.hub_ports(slot, setup.speed)?;
        }
        let mut endpoints = [EndpointSetup { index: 0, kind: 7, max_packet: 0, interval: 0 }; 4];
        let mut count = 0;
        let mut drivers = [const { None }; 4];
        for listener in configuration.listeners.iter().flatten() {
            endpoints[count] = EndpointSetup {
                index: usize::from(listener.endpoint) * 2 + 1,
                kind: 7,
                max_packet: listener.max_packet,
                interval: interval(setup.speed, listener.interval),
            };
            drivers[count] = Some(self.driver_for(slot, listener));
            count += 1;
        }
        // A device that is a stick and a keyboard at once is a trap more often than a product: the stick only.
        let storage = configuration.storage;
        if let Some(storage) = storage {
            let bulk = |(endpoint, max_packet): (u8, u16), is_input: bool| EndpointSetup {
                index: usize::from(endpoint) * 2 + usize::from(is_input),
                kind: if is_input { BULK_IN } else { BULK_OUT },
                max_packet,
                interval: 0,
            };
            endpoints[STICK_INPUT] = bulk(storage.input, true);
            endpoints[STICK_OUTPUT] = bulk(storage.output, false);
            (drivers, count) = ([const { None }; 4], 2);
        }
        self.usb.configure(slot, &setup, &endpoints[..count])?;
        self.plugged += 1;
        let number = self.plugged;
        self.devices[usize::from(slot)] = Some(Device { setup, parent, depth, drivers, errors: 0, storage, number });
        if storage.is_some() {
            news(News::Stick(StickId { slot, number }));
            return Ok(true);
        }
        for (number, listener) in configuration.listeners.iter().flatten().enumerate() {
            self.usb.listen(slot, number);
            news(News::Found(listener.role));
        }
        if is_hub {
            for port in 1..=setup.hub_ports {
                self.hub_request(slot, SET_FEATURE, PORT_POWER, port)?;
            }
            self.usb.hw.pause_ms(200);
            for port in 1..=setup.hub_ports {
                self.restart_hub_port(slot, port, &mut |_| (), news);
            }
        }
        Ok(true)
    }

    fn driver_for(&mut self, slot: u8, listener: &Listener) -> Driver {
        if listener.role != Role::Hub {
            // Reports of the fixed format of the specification, and only when something changes.
            // Some devices refuse the second one, or both.
            let _ = self.usb.control(slot, [0x21, HID_SET_PROTOCOL, 0, 0, listener.interface, 0, 0, 0], &mut []);
            let _ = self.usb.control(slot, [0x21, HID_SET_IDLE, 0, 0, listener.interface, 0, 0, 0], &mut []);
        }
        match listener.role {
            Role::Keyboard => Driver::Keyboard(UsbHidKeyboard::new()),
            Role::Mouse => Driver::Mouse(UsbHidMouse::new()),
            Role::Hub => Driver::Hub,
        }
    }

    fn read_descriptor(&mut self, slot: u8, kind: u8, out: &mut [u8]) -> Result<(), UsbError> {
        let read = self.usb.control(slot, [0x80, GET_DESCRIPTOR, 0, kind, 0, 0, 0, 0], out)?;
        (read == out.len() && out[1] == kind).then_some(()).ok_or(UsbError::BadAnswer)
    }

    fn hub_ports(&mut self, slot: u8, speed: u32) -> Result<u8, UsbError> {
        let kind = if speed >= SPEED_SUPER { 0x2A } else { 0x29 };
        let mut hub = [0u8; 7];
        if speed >= SPEED_SUPER {
            const SET_HUB_DEPTH: u8 = 12;
            let depth = 0;
            self.usb.control(slot, [0x20, SET_HUB_DEPTH, depth, 0, 0, 0, 0, 0], &mut [])?;
        }
        let read = self.usb.control(slot, [0xA0, GET_DESCRIPTOR, 0, kind, 0, 0, 0, 0], &mut hub)?;
        if read < 3 || hub[2] == 0 {
            return Err(UsbError::BadAnswer);
        }
        Ok(hub[2].min(MAX_HUB_PORTS))
    }

    fn hub_request(&mut self, slot: u8, request: u8, feature: u8, port: u8) -> Result<(), UsbError> {
        self.usb.control(slot, [0x23, request, feature, 0, port, 0, 0, 0], &mut []).map(drop)
    }

    /// State and changes of a hub port.
    fn hub_status(&mut self, slot: u8, port: u8) -> Result<(u16, u16), UsbError> {
        let mut status = [0u8; 4];
        let read = self.usb.control(slot, [0xA3, GET_STATUS, 0, 0, port, 0, 0, 0], &mut status)?;
        let [a, b, c, d] = status;
        (read == 4).then_some((u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d]))).ok_or(UsbError::BadAnswer)
    }

    fn look_at_hub_port(
        &mut self,
        hub: u8,
        port: u8,
        input: &mut dyn FnMut(InputEventWire),
        news: &mut dyn FnMut(News),
    ) {
        let (state, changes) = match self.hub_status(hub, port) {
            Ok(status) => status,
            Err(error) => return news(News::Failed(error)),
        };
        if changes & 0b11 != 0 || self.is_known((hub, port)) && state & 0b11 != 0b11 {
            self.restart_hub_port(hub, port, input, news);
        } else {
            // The end of our own reset, for example.
            self.clear_hub_changes(hub, port, changes);
        }
    }

    fn restart_hub_port(
        &mut self,
        hub: u8,
        port: u8,
        input: &mut dyn FnMut(InputEventWire),
        news: &mut dyn FnMut(News),
    ) {
        self.forget((hub, port), input, news);
        let Some((parent, depth)) = self.devices[usize::from(hub)].as_ref().map(|d| (d.setup, d.depth)) else {
            return;
        };
        let describe = |speed| {
            let slow = matches!(speed, SPEED_LOW | SPEED_FULL);
            let translator = match (slow, parent.speed) {
                (true, SPEED_HIGH) => Some((hub, port)),
                (true, _) => parent.translator,
                _ => None,
            };
            let route = parent.route | u32::from(port) << (4 * depth);
            SlotSetup { route, speed, root_port: parent.root_port, hub_ports: 0, translator }
        };
        self.start_device((hub, port), depth + 1, describe, news);
    }

    fn clear_hub_changes(&mut self, hub: u8, port: u8, changes: u16) {
        /// `C_PORT_CONNECTION`, and the features after it up to `C_PORT_RESET`.
        const FIRST_CHANGE: u8 = 16;
        for bit in (0..5).filter(|bit| changes >> bit & 1 != 0) {
            // A hub that is gone does not answer. Its own port says so.
            let _ = self.hub_request(hub, CLEAR_FEATURE, FIRST_CHANGE + bit, port);
        }
    }

    /// Resets the device on a hub port and returns its speed. `None`: no device.
    fn open_hub_port(&mut self, hub: u8, port: u8, hub_speed: u32) -> Result<Option<u32>, UsbError> {
        const CONNECTED: u16 = 1;
        const ENABLED: u16 = 1 << 1;
        const RESETTING: u16 = 1 << 4;
        let (state, changes) = self.hub_status(hub, port)?;
        self.clear_hub_changes(hub, port, changes);
        if state & CONNECTED == 0 {
            return Ok(None);
        }
        self.usb.hw.pause_ms(100);
        self.hub_request(hub, SET_FEATURE, PORT_RESET, port)?;
        for _ in 0..50 {
            self.usb.hw.pause_ms(10);
            let (state, _) = self.hub_status(hub, port)?;
            if state & RESETTING == 0 && state & ENABLED != 0 {
                self.clear_hub_changes(hub, port, 1 << 4);
                self.usb.hw.pause_ms(20);
                return Ok(Some(match (hub_speed, state >> 9 & 3) {
                    (SPEED_SUPER.., _) => hub_speed,
                    (_, 0) => SPEED_FULL,
                    (_, 1) => SPEED_LOW,
                    _ => SPEED_HIGH,
                }));
            }
        }
        Err(UsbError::Timeout)
    }

    fn is_known(&self, place: (u8, u8)) -> bool {
        self.devices.iter().flatten().any(|device| device.parent == place)
    }

    /// Forgets the device plugged at `place`, and everything behind it.
    fn forget(&mut self, place: (u8, u8), input: &mut dyn FnMut(InputEventWire), news: &mut dyn FnMut(News)) {
        for slot in 1..=MAX_SLOTS as u8 {
            if self.devices[usize::from(slot)].as_ref().is_none_or(|device| device.parent != place) {
                continue;
            }
            let Some(device) = self.devices[usize::from(slot)].take() else { continue };
            for port in 1..=device.setup.hub_ports {
                self.forget((slot, port), input, news);
            }
            // No key stays down after the keyboard is gone.
            for driver in device.drivers.into_iter().flatten() {
                match driver {
                    Driver::Keyboard(mut keyboard) => keyboard.process_report(&[0; 8], &mut *input),
                    Driver::Mouse(mut mouse) => mouse.process_report(&[0; 3], &mut *input),
                    Driver::Hub => {}
                }
            }
            self.usb.free_slot(slot);
            news(News::Gone);
        }
    }

    fn read_report(&mut self, slot: u8, number: usize, input: &mut dyn FnMut(InputEventWire), news: &mut dyn FnMut(News)) {
        const MAX_ERRORS: u8 = 3;
        let mut report = [0u8; 64];
        let Some(result) = self.usb.report(slot, number, &mut report) else { return };
        let Some(device) = self.devices[usize::from(slot)].as_mut() else { return };
        let size = match result {
            Ok(size) => size,
            Err(error) => {
                // An unplugged device fails first, then its port changes.
                device.errors += 1;
                if device.errors <= MAX_ERRORS {
                    news(News::Failed(error));
                    self.usb.revive(slot, number);
                    self.usb.listen(slot, number);
                }
                return;
            }
        };
        device.errors = 0;
        let mut changed_ports = 0;
        match device.drivers[number].as_mut() {
            Some(Driver::Keyboard(keyboard)) => {
                if let Some(keys) = report[..size].first_chunk() {
                    keyboard.process_report(keys, &mut *input);
                }
            }
            Some(Driver::Mouse(mouse)) => mouse.process_report(&report[..size], &mut *input),
            Some(Driver::Hub) => {
                changed_ports = u16::from(report[0]) | if size > 1 { u16::from(report[1]) << 8 } else { 0 };
            }
            None => {}
        }
        let ports = device.setup.hub_ports;
        for port in (1..=ports).filter(|port| changed_ports >> port & 1 != 0) {
            self.look_at_hub_port(slot, port, input, news);
        }
        self.usb.listen(slot, number);
    }
}

/// Interval between two reports, as a power of two of 125 µs.
fn interval(speed: u32, asked: u8) -> u8 {
    match speed {
        // In milliseconds.
        SPEED_LOW | SPEED_FULL => (u32::from(asked.max(1)) * 8).ilog2().clamp(3, 10) as u8,
        _ => asked.clamp(1, 16) - 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intervals_stay_in_the_range_of_the_controller() {
        assert_eq!(interval(SPEED_FULL, 10), 6); // 8 ms, not more than asked
        assert_eq!(interval(SPEED_LOW, 255), 10);
        assert_eq!(interval(SPEED_FULL, 0), 3);
        assert_eq!(interval(SPEED_HIGH, 0), 0);
        assert_eq!(interval(SPEED_HIGH, 7), 6);
        assert_eq!(interval(SPEED_SUPER, 255), 15);
    }
}
