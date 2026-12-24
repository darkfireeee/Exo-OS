#![cfg_attr(target_os = "none", no_std)]
#![no_main]

//! # usb_server — Stratum 1 USB driver (DPL 3)
//!
//! Drives the first xHCI controller. Keys and mouse moves go to `input_server`, as the PS/2 driver
//! does. The files of sticks are shown in `/mnt/usb` by the kernel, that asks for them here. Without a
//! controller, this server only answers that it is there.

extern crate alloc;

use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;

use exo_os_drivers::{DeviceHandle, DeviceInfo};
use exo_syscall_abi as syscall;
use exo_usb_hid::push_input_event;
use exo_fat::Volume;
use exo_usb_server::bus::{Bus, News, StickId, TRANSFER};
use exo_usb_server::descriptors::Role;
use exo_usb_server::files::Files;
use exo_usb_server::hw::{Dma, Hw, PAGE};
use exo_usb_server::storage::{Pipe, Stick};
use exo_usb_server::xhci::UsbError;
use syscall::{FilesReply, FilesRequest, FILES_WINDOW_SIZE};

/// The allocator of the programs of this system.
use exo_alloc as _;

/// How often the events are read if the interrupt does not come, or there is none.
const WITH_INTERRUPT_MS: u64 = 250;
const WITHOUT_INTERRUPT_MS: u64 = 8;

struct Controller {
    handle: DeviceHandle,
}

impl Hw for Controller {
    fn size(&self) -> usize {
        self.handle.mmio.size
    }

    fn read32(&self, offset: usize) -> u32 {
        // SAFETY: the registers claimed by this process; `MmioRegion` checks the offset.
        unsafe { self.handle.mmio.read32(offset) }
    }

    fn write32(&mut self, offset: usize, value: u32) {
        // SAFETY: as in `read32`.
        unsafe { self.handle.mmio.write32(offset, value) }
    }

    fn start_dma(&mut self) -> bool {
        self.handle.start_dma().is_ok()
    }

    fn dma(&mut self, pages: usize) -> Option<Dma> {
        let (size, mut memory) = (pages * PAGE, 0u64);
        // SAFETY: the kernel writes the address of the new mapping in `memory`.
        let bus = unsafe {
            syscall::syscall5(syscall::SYS_DMA_ALLOC, size as u64, syscall::DMA_BOTH_WAYS, &mut memory as *mut u64 as u64, 0, 0)
        };
        if bus < 0 || memory == 0 {
            return None;
        }
        // SAFETY: a new mapping of `size` bytes, that only this value uses.
        let area = unsafe { Dma::new(bus as u64, memory as *mut u8, size) };
        area.clear();
        Some(area)
    }

    fn now_ms(&self) -> u64 {
        const MONOTONIC: u64 = 1;
        let mut time = [0u64; 2];
        // SAFETY: `time` has the layout of a `timespec`.
        unsafe { syscall::syscall2(syscall::SYS_CLOCK_GETTIME, MONOTONIC, time.as_mut_ptr() as u64) };
        time[0] * 1000 + time[1] / 1_000_000
    }

    fn pause_ms(&self, ms: u64) {
        let time = [ms / 1000, ms % 1000 * 1_000_000];
        // SAFETY: as above.
        unsafe { syscall::syscall2(syscall::SYS_NANOSLEEP, time.as_ptr() as u64, 0) };
    }
}

fn find_controller() -> Option<Controller> {
    const SERIAL_BUS: u64 = 0x0C;
    const USB: u64 = 0x03;
    const XHCI: u8 = 0x30;
    for index in 0..8u64 {
        let mut found = syscall::PciDeviceInfo::default();
        let to = &mut found as *mut syscall::PciDeviceInfo as u64;
        // SAFETY: the kernel fills `found`.
        let rc = unsafe { syscall::syscall6(syscall::SYS_PCI_FIND_DEVICE, 0, 0, SERIAL_BUS, USB, index, to) };
        if rc < 0 {
            return None;
        }
        if found.prog_if != XHCI || found.bar0_kind != 0 || found.bar0_phys == 0 {
            continue;
        }
        let info = DeviceInfo {
            vendor_id: found.vendor_id,
            device_id: found.device_id,
            class: found.class_code,
            subclass: found.subclass,
            bdf_raw: u32::from(found.bus) << 8 | u32::from(found.device) << 3 | u32::from(found.function),
            bar0_phys: found.bar0_phys,
            bar0_size: found.bar0_size,
            irq_line: found.irq_line,
        };
        if let Ok(handle) = DeviceHandle::claim_and_map(info) {
            return Some(Controller { handle });
        }
    }
    None
}

fn tell(news: News) {
    syscall::boot_log(match news {
        News::Found(Role::Keyboard) => b"usb_server: keyboard\n",
        News::Found(Role::Mouse) => b"usb_server: mouse\n",
        News::Found(Role::Hub) => b"usb_server: hub\n",
        News::Stick(_) => b"usb_server: stick\n",
        News::Ignored { .. } => b"usb_server: device without a driver\n",
        News::Gone => b"usb_server: device unplugged\n",
        News::Failed(_) => b"usb_server: device does not answer\n",
    });
}

fn register() {
    let name = b"usb_server";
    // SAFETY: `name` lives through the call.
    unsafe {
        syscall::syscall3(
            syscall::SYS_IPC_REGISTER,
            name.as_ptr() as u64,
            name.len() as u64,
            syscall::USB_SERVER_ENDPOINT,
        )
    };
}

/// The two endpoints of one stick.
struct Wire {
    bus: Rc<RefCell<Bus<Controller>>>,
    stick: StickId,
}

impl Pipe for Wire {
    fn send(&mut self, data: &[u8]) -> Result<(), UsbError> {
        self.bus.borrow_mut().send(self.stick, data, &mut push_input_event)
    }

    fn receive(&mut self, out: &mut [u8]) -> Result<usize, UsbError> {
        self.bus.borrow_mut().receive(self.stick, out, &mut push_input_event)
    }

    fn unblock(&mut self, input: bool) -> Result<(), UsbError> {
        self.bus.borrow_mut().unblock(self.stick, input)
    }

    fn reset(&mut self) -> Result<(), UsbError> {
        self.bus.borrow_mut().reset_stick(self.stick)
    }

    fn pause_ms(&mut self, ms: u64) {
        self.bus.borrow().usb.hw.pause_ms(ms);
    }

    fn most(&self) -> usize {
        TRANSFER
    }
}

/// Paths and contents pass here: the kernel reads and writes it while it waits for an answer, never else.
#[repr(C, align(4096))]
struct Window([u8; FILES_WINDOW_SIZE]);

/// Finds the volume of a new stick, and tells the kernel.
fn add_stick(bus: &Rc<RefCell<Bus<Controller>>>, stick: StickId, files: &mut Files<Stick<Wire>>, window: *const Window) {
    let last_unit = bus.borrow_mut().last_unit(stick);
    let Ok(disk) = Stick::open(Wire { bus: Rc::clone(bus), stick }, last_unit) else {
        return syscall::boot_log(b"usb_server: the stick does not answer\n");
    };
    let mut volume = match Volume::mount(disk) {
        Ok(volume) => volume,
        Err((exo_fat::Error::Unknown, _)) => return syscall::boot_log(b"usb_server: no FAT nor exFAT volume on the stick\n"),
        Err(_) => return syscall::boot_log(b"usb_server: the volume of the stick is damaged\n"),
    };
    let number = stick.number();
    // SAFETY: the kernel checks who asks, and that the window is memory of this process.
    let place = unsafe { syscall::syscall3(syscall::SYS_VOLUME_SET, number, window as u64, FILES_WINDOW_SIZE as u64) };
    if place < 0 {
        return syscall::boot_log(if place == syscall::ENOSPC { b"usb_server: no room for another stick\n" } else { b"usb_server: the kernel refuses the stick\n" });
    }
    const NAMES: [&[u8]; 4] = [b" in /mnt/usb\n", b" in /mnt/usb2\n", b" in /mnt/usb3\n", b" in /mnt/usb4\n"];
    let state: &[u8] = match (exo_fat::Disk::is_read_only(volume.disk()), volume.was_dirty()) {
        (true, _) => b" (read only)",
        (_, true) => b" (it was pulled out while in use: to be checked)",
        _ => b"",
    };
    syscall::boot_log(&[b"usb_server: ", volume.kind().as_bytes(), state, NAMES[place as usize % 4]].concat());
    files.add(number, volume);
}

enum Message {
    Nothing,
    /// The number that acknowledges it.
    Interrupt(u64),
    Question { request: FilesRequest, cookie: u64, reply_to: u64 },
}

/// Waits for an interrupt or a question of the kernel, at most `limit_ms`.
fn wait(limit_ms: u64) -> Message {
    const HEADER: usize = 24;
    const QUESTION: usize = HEADER + size_of::<FilesRequest>();
    let mut message = [0u8; syscall::IPC_ENVELOPE_SIZE];
    // SAFETY: `message` lives through the call.
    let size = unsafe {
        syscall::syscall4(
            syscall::SYS_IPC_RECV,
            syscall::USB_SERVER_ENDPOINT,
            message.as_mut_ptr() as u64,
            message.len() as u64,
            syscall::IPC_FLAG_TIMEOUT | limit_ms,
        )
    };
    let word = |at: usize| u64::from_le_bytes(core::array::from_fn(|i| message[at + i]));
    match usize::try_from(size) {
        // An interrupt is a message of 9 bytes: vector, number.
        Ok(9) => Message::Interrupt(word(1)),
        Ok(QUESTION) if word(0) == u64::from(syscall::NET_CALL_MAGIC) | (size_of::<FilesRequest>() as u64) << 32 => {
            // SAFETY: `message` holds as many bytes as the structure has, and any value of them is good.
            let request = unsafe { message[HEADER..].as_ptr().cast::<FilesRequest>().read_unaligned() };
            Message::Question { request, cookie: word(8), reply_to: word(16) }
        }
        _ => Message::Nothing,
    }
}

fn answer(reply: &FilesReply, cookie: u64, reply_to: u64) {
    const SIZE: usize = size_of::<FilesReply>();
    let mut message = [0u8; 24 + SIZE];
    message[..4].copy_from_slice(&syscall::NET_CALL_MAGIC.to_le_bytes());
    message[4..8].copy_from_slice(&(SIZE as u32).to_le_bytes());
    message[8..16].copy_from_slice(&cookie.to_le_bytes());
    message[16..24].copy_from_slice(&reply_to.to_le_bytes());
    // SAFETY: a structure of integers without padding, read as bytes.
    message[24..].copy_from_slice(unsafe { core::slice::from_raw_parts((reply as *const FilesReply).cast::<u8>(), SIZE) });
    // SAFETY: `message` lives through the call. If the program that asked is gone, so is the question.
    unsafe {
        syscall::syscall6(syscall::SYS_IPC_SEND, reply_to, message.as_ptr() as u64, message.len() as u64, 0, 0, 0);
    }
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    static mut WINDOW: Window = Window([0; FILES_WINDOW_SIZE]);
    let window = &raw mut WINDOW;
    for page in (0..FILES_WINDOW_SIZE).step_by(4096) {
        // The kernel only uses pages that exist: a first write makes them.
        // SAFETY: inside of `WINDOW`, that nothing else uses yet.
        unsafe { window.cast::<u8>().add(page).write_volatile(0) };
    }
    register();
    syscall::boot_log(b"usb_server: service online\n");
    let Some(mut controller) = find_controller() else {
        syscall::boot_log(b"usb_server: no xHCI controller\n");
        loop {
            wait(10_000);
        }
    };
    let interrupt = match controller.handle.register_irq(syscall::USB_SERVER_ENDPOINT) {
        Ok(()) => Some(controller.handle.irq),
        Err(_) => None,
    };
    let limit = if interrupt.is_some() { WITH_INTERRUPT_MS } else { WITHOUT_INTERRUPT_MS };
    let bus = match Bus::start(controller) {
        Ok(bus) => Rc::new(RefCell::new(bus)),
        Err(_) => fail(b"usb_server: the controller does not start\n"),
    };
    let (mut files, mut sticks) = (Files::default(), Vec::new());
    loop {
        let mut new = Vec::new();
        bus.borrow_mut().work(&mut push_input_event, &mut |news| {
            if let News::Stick(stick) = news {
                new.push(stick);
            }
            tell(news);
        });
        if bus.borrow().usb.is_dead() {
            fail(b"usb_server: the controller stopped\n");
        }
        sticks.retain(|stick: &StickId| {
            let is_there = bus.borrow().is_plugged(*stick);
            if !is_there {
                files.volumes.retain(|mounted| mounted.number != stick.number());
                // SAFETY: no pointer.
                unsafe { syscall::syscall3(syscall::SYS_VOLUME_SET, stick.number(), 0, 0) };
            }
            is_there
        });
        for stick in new {
            add_stick(&bus, stick, &mut files, window);
            sticks.push(stick);
        }
        let now = bus.borrow().usb.hw.now_ms();
        files.rest(now);
        match wait(limit) {
            Message::Nothing => {}
            Message::Interrupt(number) => {
                if let Some(interrupt) = interrupt {
                    // The controller lets go of the line before it is acknowledged.
                    bus.borrow_mut().usb.poll();
                    let _ = interrupt.ack(number, true);
                }
            }
            Message::Question { request, cookie, reply_to } => {
                // SAFETY: only this thread uses the window, and the kernel does not touch it until the answer.
                let window = unsafe { &mut (*window).0 };
                let reply = files.answer(&request, window, now);
                answer(&reply, cookie, reply_to);
            }
        }
    }
}

/// Ends the server: `init_server` starts it again, with a controller reset from nothing.
fn fail(why: &[u8]) -> ! {
    syscall::boot_log(why);
    // SAFETY: ends this process.
    unsafe { syscall::syscall1(syscall::SYS_EXIT_GROUP, 1) };
    loop {
        core::hint::spin_loop();
    }
}

#[cfg(target_os = "none")]
exo_syscall_abi::ring1_nostd_panic_handler!(b"usb_server: panic!\n");
