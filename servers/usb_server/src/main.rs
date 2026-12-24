#![no_std]
#![no_main]

//! # usb_server — Stratum 1 USB driver (DPL 3)
//!
//! Drives the first xHCI controller and sends keys and mouse moves to `input_server`, as the
//! PS/2 driver does. Without a controller, it only answers that it is there.

use exo_os_drivers::{DeviceHandle, DeviceInfo};
use exo_syscall_abi as syscall;
use exo_usb_hid::push_input_event;
use exo_usb_server::bus::{Bus, News};
use exo_usb_server::descriptors::Role;
use exo_usb_server::hw::{Dma, Hw, PAGE};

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

    fn dma(&mut self, pages: usize) -> Option<Dma> {
        const BOTH_WAYS: u64 = 0;
        let (size, mut memory) = (pages * PAGE, 0u64);
        // SAFETY: the kernel writes the address of the new mapping in `memory`.
        let bus = unsafe {
            syscall::syscall5(syscall::SYS_DMA_ALLOC, size as u64, BOTH_WAYS, &mut memory as *mut u64 as u64, 0, 0)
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

/// Waits for an interrupt, at most `limit_ms`. Returns the number that acknowledges it.
fn wait_for_interrupt(limit_ms: u64) -> Option<u64> {
    let mut message = [0u8; 64];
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
    // An interrupt is a message of 9 bytes: vector, number. Nothing else is expected here.
    (size == 9).then(|| u64::from_le_bytes(core::array::from_fn(|i| message[1 + i])))
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    register();
    syscall::boot_log(b"usb_server: service online\n");
    let Some(mut controller) = find_controller() else {
        syscall::boot_log(b"usb_server: no xHCI controller\n");
        loop {
            wait_for_interrupt(10_000);
        }
    };
    let interrupt = match controller.handle.register_irq(syscall::USB_SERVER_ENDPOINT) {
        Ok(()) => Some(controller.handle.irq),
        Err(_) => None,
    };
    let limit = if interrupt.is_some() { WITH_INTERRUPT_MS } else { WITHOUT_INTERRUPT_MS };
    let mut bus = match Bus::start(controller) {
        Ok(bus) => bus,
        Err(_) => fail(b"usb_server: the controller does not start\n"),
    };
    loop {
        bus.work(&mut push_input_event, &mut tell);
        if bus.usb.is_dead() {
            fail(b"usb_server: the controller stopped\n");
        }
        if let (Some(number), Some(interrupt)) = (wait_for_interrupt(limit), interrupt) {
            // The controller lets go of the line before it is acknowledged.
            bus.usb.poll();
            let _ = interrupt.ack(number, true);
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

exo_syscall_abi::ring1_nostd_panic_handler!(b"usb_server: panic!\n");
