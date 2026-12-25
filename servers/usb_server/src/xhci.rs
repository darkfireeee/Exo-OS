//! xHCI controller (specification 1.2): commands, control transfers and events.
//!
//! One command or control transfer at a time, with a time limit. Everything read from the
//! controller is checked before it is used as an index.

use crate::hw::{Dma, Hw, PAGE};
use crate::ring::{EventRing, Ring, Trb};

/// Slots used on the controller: devices plugged in at the same time.
pub const MAX_SLOTS: usize = 32;
/// Pages of memory for one device: context, control ring, control data, four endpoint rings
/// and their reports.
const SLOT_PAGES: usize = 8;
const MAX_SCRATCHPADS: usize = 256;

// Operational registers.
const USBCMD: usize = 0x00;
const USBSTS: usize = 0x04;
const CRCR: usize = 0x18;
const DCBAAP: usize = 0x30;
const CONFIG: usize = 0x38;
const PORTSC: usize = 0x400;
const RUN: u32 = 1;
const RESET: u32 = 1 << 1;
const INTERRUPTS: u32 = 1 << 2;
const HALTED: u32 = 1;
const HOST_ERROR: u32 = 1 << 2;
const EVENT_INTERRUPT: u32 = 1 << 3;
const NOT_READY: u32 = 1 << 11;

// Bits of a port.
const CONNECTED: u32 = 1;
const ENABLED: u32 = 1 << 1;
const PORT_RESET: u32 = 1 << 4;
const POWER: u32 = 1 << 9;
const PLUGGED: u32 = 1 << 17;
/// Connection, enable, warm reset, over-current, reset, link and configuration changes.
const CHANGES: u32 = 0x7F << 17;
/// Bits that keep their value when written back. The others would act.
const KEPT: u32 = POWER | 3 << 14 | 7 << 25;

// Interrupter 0.
const IMAN: usize = 0x20;
const ERSTSZ: usize = 0x28;
const ERSTBA: usize = 0x30;
const ERDP: usize = 0x38;
const HANDLER_BUSY: u64 = 1 << 3;

const TRB_NORMAL: u32 = 1 << 10;
const TRB_SETUP: u32 = 2 << 10;
const TRB_DATA: u32 = 3 << 10;
const TRB_STATUS: u32 = 4 << 10;
const EVENT_TRANSFER: u32 = 32;
const EVENT_COMMAND: u32 = 33;
const EVENT_PORT: u32 = 34;
const ON_COMPLETION: u32 = 1 << 5;
const ON_SHORT: u32 = 1 << 2;
const IMMEDIATE: u32 = 1 << 6;
const INPUT: u32 = 1 << 16;

const CODE_SUCCESS: u8 = 1;
const CODE_SHORT: u8 = 13;

const COMMAND_LIMIT_MS: u64 = 2000;
const TRANSFER_LIMIT_MS: u64 = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbError {
    NoMemory,
    /// Registers that make no sense, or a controller this driver does not know.
    Unsupported,
    Timeout,
    /// Completion code of the controller.
    Failed(u8),
    /// The device answered less than asked, or nonsense.
    BadAnswer,
    /// It is not there any more.
    Unplugged,
}

#[derive(Clone, Copy)]
#[repr(u32)]
pub enum Command {
    EnableSlot = 9,
    DisableSlot = 10,
    AddressDevice = 11,
    ConfigureEndpoint = 12,
    EvaluateContext = 13,
    ResetEndpoint = 14,
    StopEndpoint = 15,
    SetDequeue = 16,
}

/// What has to be written in the input context for one endpoint.
#[derive(Clone, Copy, Debug)]
pub struct EndpointSetup {
    /// Device context index: twice the endpoint number, plus one for input.
    pub index: usize,
    pub kind: u32,
    pub max_packet: u16,
    pub interval: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlotSetup {
    pub route: u32,
    pub speed: u32,
    pub root_port: u8,
    /// Number of ports if this is a hub.
    pub hub_ports: u8,
    /// Slot and port of the high-speed hub that translates for a slow device.
    pub translator: Option<(u8, u8)>,
}

/// Endpoints that move files: they never wait for a report.
pub const BULK_OUT: u32 = 2;
pub const BULK_IN: u32 = 6;

/// Rings of one device.
struct Slot {
    memory: Dma,
    control: Ring,
    endpoints: [Option<Endpoint>; 4],
}

struct Endpoint {
    index: usize,
    ring: Ring,
    report: Dma,
    size: usize,
    waiting: u64,
    done: Option<(u8, usize)>,
}

pub struct Xhci<H: Hw> {
    pub hw: H,
    operational: usize,
    runtime: usize,
    doorbells: usize,
    context_size: usize,
    pub ports: u8,
    contexts: Dma,
    input: Dma,
    commands: Ring,
    events: EventRing,
    memory: [Option<Dma>; MAX_SLOTS + 1],
    slots: [Option<Slot>; MAX_SLOTS + 1],
    answer: Option<(u64, u8, u8)>,
    control_done: Option<(u64, u8, usize)>,
    changed_ports: [u64; 4],
}

impl<H: Hw> Xhci<H> {
    pub fn start(mut hw: H) -> Result<Self, UsbError> {
        let window = hw.size();
        let capabilities = hw.read32(0);
        let operational = (capabilities & 0xFF) as usize;
        let [params1, params2, _, features, doorbells, runtime] = core::array::from_fn(|i| hw.read32(4 + i * 4));
        let (doorbells, runtime) = ((doorbells & !3) as usize, (runtime & !0x1F) as usize);
        let (slots, ports) = ((params1 & 0xFF) as usize, (params1 >> 24) as u8);
        if capabilities == u32::MAX
            || operational < 0x20
            || slots == 0
            || ports == 0
            || operational + PORTSC + usize::from(ports) * 16 > window
            || doorbells.saturating_add((MAX_SLOTS + 1) * 4) > window
            || runtime.saturating_add(0x40) > window
        {
            return Err(UsbError::Unsupported);
        }
        take_from_firmware(&mut hw, (features >> 16) as usize * 4);

        let op = operational;
        let command = hw.read32(op + USBCMD);
        hw.write32(op + USBCMD, command & !(RUN | INTERRUPTS));
        wait(&hw, 100, |hw| hw.read32(op + USBSTS) & HALTED != 0)?;
        hw.write32(op + USBCMD, RESET);
        wait(&hw, 1000, |hw| hw.read32(op + USBCMD) & RESET == 0 && hw.read32(op + USBSTS) & NOT_READY == 0)?;
        if !hw.start_dma() {
            return Err(UsbError::Unsupported);
        }

        let scratchpads = (params2 >> 27 | params2 >> 16 & 0x3E0) as usize;
        if scratchpads > MAX_SCRATCHPADS {
            return Err(UsbError::Unsupported);
        }
        let memory = hw.dma(5).ok_or(UsbError::NoMemory)?;
        let contexts = memory.pages(0, 1);
        let events = EventRing::new(memory.pages(1, 1));
        let commands = Ring::new(memory.pages(2, 1));
        let input = memory.pages(3, 1);
        // The segment table of the event ring, then the list of scratch pages.
        let table = memory.pages(4, 1);
        table.write64(0, events.position());
        table.write32(8, EventRing::ENTRIES as u32);
        if scratchpads > 0 {
            let pages = hw.dma(scratchpads).ok_or(UsbError::NoMemory)?;
            for i in 0..scratchpads {
                table.write64(1024 + i * 8, pages.bus() + (i * PAGE) as u64);
            }
            contexts.write64(0, table.bus() + 1024);
        }

        let mut usb = Self {
            hw,
            operational,
            runtime,
            doorbells,
            context_size: if features & 4 != 0 { 64 } else { 32 },
            ports,
            contexts,
            input,
            commands,
            events,
            memory: [None; MAX_SLOTS + 1],
            slots: [const { None }; MAX_SLOTS + 1],
            answer: None,
            control_done: None,
            changed_ports: [0; 4],
        };
        usb.hw.write32(op + CONFIG, slots.min(MAX_SLOTS) as u32);
        usb.write64(op + DCBAAP, usb.contexts.bus());
        usb.write64(op + CRCR, usb.commands.position());
        usb.hw.write32(runtime + ERSTSZ, 1);
        usb.write64(runtime + ERDP, usb.events.position());
        usb.write64(runtime + ERSTBA, table.bus());
        usb.hw.write32(runtime + IMAN, 0b11);
        usb.hw.write32(op + USBCMD, RUN | INTERRUPTS);
        wait(&usb.hw, 100, |hw| hw.read32(op + USBSTS) & HALTED == 0)?;
        Ok(usb)
    }

    fn write64(&mut self, offset: usize, value: u64) {
        self.hw.write32(offset, value as u32);
        self.hw.write32(offset + 4, (value >> 32) as u32);
    }

    /// True if the controller stopped on an error, or is gone.
    pub fn is_dead(&self) -> bool {
        self.hw.read32(self.operational + USBSTS) & (HOST_ERROR | HALTED) != 0
    }

    /// Reads all the events there are, and lets the next interrupt in.
    pub fn poll(&mut self) {
        self.hw.write32(self.operational + USBSTS, EVENT_INTERRUPT);
        self.hw.write32(self.runtime + IMAN, 0b11);
        // A controller that never stops must not keep the server here.
        for _ in 0..4 * EventRing::ENTRIES {
            let Some(event) = self.events.pop() else { break };
            self.note(event);
        }
        self.write64(self.runtime + ERDP, self.events.position() | HANDLER_BUSY);
    }

    fn note(&mut self, event: Trb) {
        let address = u64::from(event[0]) | u64::from(event[1]) << 32;
        let (code, slot) = ((event[2] >> 24) as u8, (event[3] >> 24) as u8);
        let left = (event[2] & 0xFF_FFFF) as usize;
        match event[3] >> 10 & 0x3F {
            EVENT_COMMAND => self.answer = Some((address, code, slot)),
            EVENT_PORT => {
                let port = event[0] >> 24;
                self.changed_ports[port as usize / 64] |= 1 << (port % 64);
            }
            EVENT_TRANSFER => {
                let index = (event[3] >> 16 & 0x1F) as usize;
                if index == 1 {
                    self.control_done = Some((address, code, left));
                } else if let Some(Some(device)) = self.slots.get_mut(usize::from(slot)) {
                    let endpoint = device.endpoints.iter_mut().flatten().find(|e| e.index == index);
                    if let Some(endpoint) = endpoint.filter(|e| e.waiting == address || code != CODE_SUCCESS) {
                        endpoint.done = Some((code, left));
                    }
                }
            }
            _ => {}
        }
    }

    /// Takes one port whose state changed.
    pub fn next_changed_port(&mut self) -> Option<u8> {
        (1..=self.ports).find(|&port| {
            let (word, bit) = (usize::from(port / 64), 1u64 << (port % 64));
            let changed = self.changed_ports[word] & bit != 0;
            self.changed_ports[word] &= !bit;
            changed
        })
    }

    pub fn command(&mut self, command: Command, slot: u8, address: u64, extra: u32) -> Result<u8, UsbError> {
        self.answer = None;
        let trb = [address as u32, (address >> 32) as u32, 0, (command as u32) << 10 | extra | u32::from(slot) << 24];
        let sent = self.commands.push(trb);
        self.hw.write32(self.doorbells, 0);
        let end = self.hw.now_ms() + COMMAND_LIMIT_MS;
        loop {
            self.poll();
            match self.answer.take() {
                Some((address, CODE_SUCCESS, slot)) if address == sent => return Ok(slot),
                Some((address, code, _)) if address == sent => return Err(UsbError::Failed(code)),
                _ if self.hw.now_ms() > end => return Err(UsbError::Timeout),
                _ => self.hw.pause_ms(1),
            }
        }
    }

    /// Reserves a slot and its memory for a new device.
    pub fn new_slot(&mut self) -> Result<u8, UsbError> {
        let slot = self.command(Command::EnableSlot, 0, 0, 0)?;
        let index = usize::from(slot);
        if index == 0 || index > MAX_SLOTS {
            return Err(UsbError::BadAnswer);
        }
        // Kept for the next device in this slot: plugging and unplugging takes no more memory.
        let memory = match self.memory[index] {
            Some(memory) => memory,
            None => *self.memory[index].insert(self.hw.dma(SLOT_PAGES).ok_or(UsbError::NoMemory)?),
        };
        memory.clear();
        self.contexts.write64(index * 8, memory.bus());
        self.slots[index] =
            Some(Slot { memory, control: Ring::new(memory.pages(1, 1)), endpoints: [const { None }; 4] });
        Ok(slot)
    }

    pub fn free_slot(&mut self, slot: u8) {
        let _ = self.command(Command::DisableSlot, slot, 0, 0);
        self.slots[usize::from(slot)] = None;
        self.contexts.write64(usize::from(slot) * 8, 0);
    }

    /// Fills the input context: the slot, and the endpoints in `add`.
    fn fill_input(&mut self, slot: u8, setup: &SlotSetup, add: &[EndpointSetup]) -> u64 {
        let size = self.context_size;
        self.input.clear();
        let last = add.iter().map(|e| e.index).max().unwrap_or(1).max(1);
        let flags = add.iter().fold(1, |flags, e| flags | 1u32 << e.index);
        self.input.write32(4, flags);
        let hub = u32::from(setup.hub_ports != 0) << 26;
        self.input.write32(size, setup.route | setup.speed << 20 | hub | (last as u32) << 27);
        self.input.write32(size + 4, u32::from(setup.root_port) << 16 | u32::from(setup.hub_ports) << 24);
        let (hub_slot, hub_port) = setup.translator.unwrap_or_default();
        self.input.write32(size + 8, u32::from(hub_slot) | u32::from(hub_port) << 8);
        for endpoint in add {
            let at = size * (endpoint.index + 1);
            let device = self.slots[usize::from(slot)].as_ref();
            let ring = device.and_then(|device| match endpoint.index {
                1 => Some(&device.control),
                index => device.endpoints.iter().flatten().find(|e| e.index == index).map(|e| &e.ring),
            });
            const RETRIES: u32 = 3 << 1;
            let packet = u32::from(endpoint.max_packet);
            // Usual size of a transfer, and what an interrupt endpoint needs every time.
            let load = match endpoint.kind {
                BULK_OUT | BULK_IN => 3072,
                _ if endpoint.index == 1 => 8,
                _ => packet | packet << 16,
            };
            self.input.write32(at, u32::from(endpoint.interval) << 16);
            self.input.write32(at + 4, RETRIES | endpoint.kind << 3 | packet << 16);
            self.input.write64(at + 8, ring.map_or(0, Ring::position));
            self.input.write32(at + 16, load);
        }
        self.input.bus()
    }

    /// Lets a device answer on its control endpoint. Without `give_address`, it stays at the
    /// address 0 of a device that was just reset.
    pub fn address(&mut self, slot: u8, setup: &SlotSetup, max_packet: u16, give_address: bool) -> Result<(), UsbError> {
        const NO_ADDRESS: u32 = 1 << 9;
        let input = self.fill_input(slot, setup, &[EndpointSetup { index: 1, kind: 4, max_packet, interval: 0 }]);
        self.command(Command::AddressDevice, slot, input, if give_address { 0 } else { NO_ADDRESS }).map(drop)
    }

    /// Tells the controller the real packet size of the control endpoint.
    pub fn set_control_packet(&mut self, slot: u8, setup: &SlotSetup, max_packet: u16) -> Result<(), UsbError> {
        let input = self.fill_input(slot, setup, &[EndpointSetup { index: 1, kind: 4, max_packet, interval: 0 }]);
        self.input.write32(4, 1 << 1);
        self.command(Command::EvaluateContext, slot, input, 0).map(drop)
    }

    pub fn configure(&mut self, slot: u8, setup: &SlotSetup, endpoints: &[EndpointSetup]) -> Result<(), UsbError> {
        let device = self.slots[usize::from(slot)].as_mut().ok_or(UsbError::BadAnswer)?;
        for (i, (place, endpoint)) in device.endpoints.iter_mut().zip(endpoints).enumerate() {
            *place = Some(Endpoint {
                index: endpoint.index,
                ring: Ring::new(device.memory.pages(3 + i, 1)),
                report: device.memory.pages(7, 1),
                size: usize::from(endpoint.max_packet).min(PAGE / 4),
                waiting: 0,
                done: None,
            });
        }
        let input = self.fill_input(slot, setup, endpoints);
        self.command(Command::ConfigureEndpoint, slot, input, 0).map(drop)
    }

    /// Asks for the next report of the endpoint `number` (its place in `configure`).
    pub fn listen(&mut self, slot: u8, number: usize) {
        let Some(endpoint) = self.slots[usize::from(slot)].as_mut().and_then(|d| d.endpoints[number].as_mut()) else {
            return;
        };
        let address = endpoint.report.bus() + (number * PAGE / 4) as u64;
        endpoint.done = None;
        endpoint.waiting = endpoint.ring.push([
            address as u32,
            (address >> 32) as u32,
            endpoint.size as u32,
            TRB_NORMAL | ON_COMPLETION | ON_SHORT,
        ]);
        let index = endpoint.index as u32;
        self.hw.write32(self.doorbells + usize::from(slot) * 4, index);
    }

    /// Starts a transfer of `size` bytes at `address`, on the bus. They do not cross a multiple of 64 KiB.
    pub fn start_bulk(&mut self, slot: u8, number: usize, address: u64, size: usize) -> Result<(), UsbError> {
        let device = self.slots[usize::from(slot)].as_mut().ok_or(UsbError::Unplugged)?;
        let endpoint = device.endpoints[number].as_mut().ok_or(UsbError::Unplugged)?;
        endpoint.done = None;
        endpoint.size = size;
        endpoint.waiting =
            endpoint.ring.push([address as u32, (address >> 32) as u32, size as u32, TRB_NORMAL | ON_COMPLETION | ON_SHORT]);
        let index = endpoint.index as u32;
        self.hw.write32(self.doorbells + usize::from(slot) * 4, index);
        Ok(())
    }

    /// How many bytes were moved by the transfer that [`Self::start_bulk`] started, once it is over.
    pub fn bulk_result(&mut self, slot: u8, number: usize) -> Option<Result<usize, UsbError>> {
        let Some(endpoint) = self.slots[usize::from(slot)].as_mut().and_then(|slot| slot.endpoints[number].as_mut()) else {
            return Some(Err(UsbError::Unplugged));
        };
        let (code, left) = endpoint.done.take()?;
        Some(match code {
            CODE_SUCCESS | CODE_SHORT => Ok(endpoint.size.saturating_sub(left)),
            code => Err(UsbError::Failed(code)),
        })
    }

    /// Gives up a transfer that does not end.
    pub fn stop_bulk(&mut self, slot: u8, number: usize) {
        self.restart_endpoint(slot, number, Command::StopEndpoint);
    }

    /// The report received by the endpoint `number`, if there is one.
    pub fn report(&mut self, slot: u8, number: usize, out: &mut [u8]) -> Option<Result<usize, UsbError>> {
        let endpoint = self.slots[usize::from(slot)].as_mut()?.endpoints[number].as_mut()?;
        let (code, left) = endpoint.done.take()?;
        if !matches!(code, CODE_SUCCESS | CODE_SHORT) {
            return Some(Err(UsbError::Failed(code)));
        }
        let size = endpoint.size.saturating_sub(left).min(out.len());
        endpoint.report.copy_out(number * PAGE / 4, &mut out[..size]);
        Some(Ok(size))
    }

    /// A control transfer. `data` is filled by the device; returns how much.
    pub fn control(&mut self, slot: u8, request: [u8; 8], data: &mut [u8]) -> Result<usize, UsbError> {
        let device = self.slots[usize::from(slot)].as_mut().ok_or(UsbError::BadAnswer)?;
        let length = data.len().min(PAGE);
        let [a, b, c, d, e, f, _, _] = request;
        let input = a & 0x80 != 0 && length > 0;
        let kind = if input { 3 << 16 } else { 0 };
        let buffer = device.memory.pages(2, 1);
        device.control.push([
            u32::from_le_bytes([a, b, c, d]),
            u32::from(u16::from_le_bytes([e, f])) | (length as u32) << 16,
            8,
            TRB_SETUP | IMMEDIATE | kind,
        ]);
        let mut data_trb = 0;
        if input {
            let address = buffer.bus();
            data_trb =
                device.control.push([address as u32, (address >> 32) as u32, length as u32, TRB_DATA | ON_SHORT | INPUT]);
        }
        let status = TRB_STATUS | ON_COMPLETION | if input { 0 } else { INPUT };
        let last = device.control.push([0, 0, 0, status]);
        self.control_done = None;
        self.hw.write32(self.doorbells + usize::from(slot) * 4, 1);

        let (mut received, end) = (length, self.hw.now_ms() + TRANSFER_LIMIT_MS);
        loop {
            self.poll();
            match self.control_done.take() {
                // The data ends early: the status still comes.
                Some((address, CODE_SHORT, left)) if address == data_trb => received = length.saturating_sub(left),
                Some((address, CODE_SUCCESS, _)) if address == last => {
                    buffer.copy_out(0, &mut data[..received]);
                    return Ok(received);
                }
                Some((_, code, _)) if !matches!(code, CODE_SUCCESS | CODE_SHORT) => {
                    self.recover(slot, Command::ResetEndpoint);
                    return Err(UsbError::Failed(code));
                }
                _ if self.hw.now_ms() > end => {
                    self.recover(slot, Command::StopEndpoint);
                    return Err(UsbError::Timeout);
                }
                Some(_) => {}
                None => self.hw.pause_ms(1),
            }
        }
    }

    /// Makes an endpoint usable again after an error.
    pub fn revive(&mut self, slot: u8, number: usize) {
        self.restart_endpoint(slot, number, Command::ResetEndpoint);
    }

    fn restart_endpoint(&mut self, slot: u8, number: usize, how: Command) {
        let endpoint = |usb: &Self| {
            let endpoint = usb.slots[usize::from(slot)].as_ref()?.endpoints[number].as_ref()?;
            Some((endpoint.index as u32, endpoint.ring.position()))
        };
        if let Some((index, position)) = endpoint(self) {
            let _ = self.command(how, slot, 0, index << 16);
            let _ = self.command(Command::SetDequeue, slot, position, index << 16);
        }
    }

    /// Makes the control endpoint usable again after an error.
    fn recover(&mut self, slot: u8, how: Command) {
        const CONTROL: u32 = 1;
        let _ = self.command(how, slot, 0, CONTROL << 16);
        if let Some(position) = self.slots[usize::from(slot)].as_ref().map(|device| device.control.position()) {
            let _ = self.command(Command::SetDequeue, slot, position, CONTROL << 16);
        }
    }

    fn port(&self, port: u8) -> usize {
        self.operational + PORTSC + (usize::from(port) - 1) * 16
    }

    pub fn has_device(&self, port: u8) -> bool {
        self.hw.read32(self.port(port)) & CONNECTED != 0
    }

    /// True if something was plugged in or out of a root port, or if the port gave up: our own
    /// resets are events too. Forgets the other changes.
    pub fn has_moved(&mut self, port: u8, in_use: bool) -> bool {
        const MOVED: u32 = 0b11 << 17;
        let register = self.port(port);
        let state = self.hw.read32(register);
        if state & MOVED != 0 || in_use && state & (CONNECTED | ENABLED) != CONNECTED | ENABLED {
            return true;
        }
        self.hw.write32(register, state & (KEPT | CHANGES));
        false
    }

    /// Speed of the device on a root port, after a reset if it needs one or if `again`.
    /// `None`: no device.
    pub fn open_port(&mut self, port: u8, again: bool) -> Option<u32> {
        let register = self.port(port);
        if self.hw.read32(register) & POWER == 0 {
            // Some controllers cut the power at reset, and see nothing until it is back.
            let state = self.hw.read32(register);
            self.hw.write32(register, state & KEPT | POWER);
            self.hw.pause_ms(20);
        }
        // Only the changes that are there: some of these bits must stay 0 on a USB 2 port.
        let state = self.hw.read32(register);
        self.hw.write32(register, state & (KEPT | CHANGES));
        if state & CONNECTED == 0 {
            return None;
        }
        // The plug bounces for a while.
        self.hw.pause_ms(100);
        if self.hw.read32(register) & (CONNECTED | ENABLED) == CONNECTED || again {
            let state = self.hw.read32(register);
            self.hw.write32(register, state & KEPT | PORT_RESET);
            let _ = wait(&self.hw, 500, |hw| hw.read32(register) & PORT_RESET == 0);
            self.hw.pause_ms(20);
            // Another plug or unplug meanwhile has to be seen.
            let state = self.hw.read32(register);
            self.hw.write32(register, state & (KEPT | CHANGES & !PLUGGED));
        }
        let state = self.hw.read32(register);
        (state & (CONNECTED | ENABLED) == CONNECTED | ENABLED).then_some(state >> 10 & 0xF)
    }
}

fn wait<H: Hw>(hw: &H, limit_ms: u64, done: impl Fn(&H) -> bool) -> Result<(), UsbError> {
    let end = hw.now_ms() + limit_ms;
    while !done(hw) {
        if hw.now_ms() > end {
            return Err(UsbError::Timeout);
        }
        hw.pause_ms(1);
    }
    Ok(())
}

/// Asks the firmware to let the controller go: it uses it to offer a USB keyboard to old systems.
fn take_from_firmware<H: Hw>(hw: &mut H, mut at: usize) {
    const LEGACY_SUPPORT: u32 = 1;
    const FIRMWARE: u32 = 1 << 16;
    const SYSTEM: u32 = 1 << 24;
    for _ in 0..64 {
        if at < 0x20 || at + 8 > hw.size() {
            return;
        }
        let capability = hw.read32(at);
        if capability & 0xFF == LEGACY_SUPPORT {
            hw.write32(at, capability | SYSTEM);
            let _ = wait(hw, 1000, |hw| hw.read32(at) & FIRMWARE == 0);
            // No more management interrupts; clear the pending ones.
            let control = hw.read32(at + 4);
            hw.write32(at + 4, control & 0x1F_1FEE | 0xE000_0000);
            return;
        }
        match (capability >> 8 & 0xFF) as usize * 4 {
            0 => return,
            next => at += next,
        }
    }
}
