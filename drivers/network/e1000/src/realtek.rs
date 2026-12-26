//! The cards of Realtek, for the network server. The card itself is in the crate `exo_realtek`.

use crate::{debug_write, dma_alloc, interrupt, pci, send_mac, send_packets, ENDPOINT_ID};
use core::ptr::NonNull;
use exo_realtek::{Card, CardError, Family, Pool, Registers, Ring, Sending, RING_BYTES};
use exo_syscall_abi as syscall;
use syscall::{DriverInitMsg, Outbox, PacketsMsg, Waiting, NET_CTRL_TX_SUBMIT};

const VENDOR: u16 = 0x10EC;

/// The registers claimed by this process.
struct Window {
    base: NonNull<u8>,
    size: usize,
}

impl Window {
    fn at<T>(&self, offset: usize) -> *mut T {
        assert!(offset % size_of::<T>() == 0 && offset + size_of::<T>() <= self.size);
        // SAFETY: inside the window (checked above).
        unsafe { self.base.as_ptr().add(offset).cast() }
    }
}

impl Registers for Window {
    fn read8(&self, at: usize) -> u8 {
        // SAFETY: a register of the card.
        unsafe { self.at::<u8>(at).read_volatile() }
    }
    fn read16(&self, at: usize) -> u16 {
        // SAFETY: as above.
        unsafe { self.at::<u16>(at).read_volatile() }
    }
    fn read32(&self, at: usize) -> u32 {
        // SAFETY: as above.
        unsafe { self.at::<u32>(at).read_volatile() }
    }
    fn write8(&self, at: usize, value: u8) {
        // SAFETY: as above.
        unsafe { self.at::<u8>(at).write_volatile(value) }
    }
    fn write16(&self, at: usize, value: u16) {
        // SAFETY: as above.
        unsafe { self.at::<u16>(at).write_volatile(value) }
    }
    fn write32(&self, at: usize, value: u32) {
        // SAFETY: as above.
        unsafe { self.at::<u32>(at).write_volatile(value) }
    }
    fn pause_us(&self, us: u32) {
        let time = [0u64, u64::from(us) * 1000];
        // SAFETY: `time` has the layout of a `timespec`.
        unsafe { syscall::syscall2(syscall::SYS_NANOSLEEP, time.as_ptr() as u64, 0) };
    }
}

pub struct Realtek {
    card: Card<Window>,
    is_ready: bool,
    pub irq_line: u8,
    pub irq_reg_id: u64,
    outbox: Outbox,
    waiting: Waiting,
}

/// A ring in memory of its own, that the card reaches.
fn ring() -> Result<Ring, i64> {
    let memory = dma_alloc(RING_BYTES)?;
    let at = NonNull::new(memory.virt as *mut u8).ok_or(syscall::ENOMEM)?;
    // SAFETY: a new mapping of at least a page, aligned on a page, never given back.
    Ok(unsafe { Ring::new(at, memory.iova) })
}

impl Realtek {
    /// The first card of this kind. `ENOENT` without any.
    pub fn find() -> Result<Self, i64> {
        let known = |info: &syscall::PciDeviceInfo| Family::of(info.device_id, info.revision);
        let ((family, window), info) = pci::find_card(VENDOR, known).ok_or(syscall::ENOENT)?;
        let device = pci::claim_and_map(&info, info.bars[window])?;
        const REGISTERS: u64 = 256;
        if device.bar0_size < REGISTERS {
            return Err(syscall::ENODEV);
        }
        let base = NonNull::new(device.bar0_virt).ok_or(syscall::ENODEV)?;
        let failed = |error| match error {
            CardError::Stuck => syscall::EIO,
            CardError::NoAddress => syscall::ENODEV,
        };
        let stopped = Card::reset(Window { base, size: device.bar0_size as usize }, family).map_err(failed)?;
        pci::start_dma()?;
        let card = stopped.start(ring()?, ring()?).map_err(failed)?;
        debug_write(match family {
            Family::Fast => b"realtek_driver: RTL8139C+ ready\n",
            Family::Gigabit => b"realtek_driver: gigabit card ready\n",
        });
        let irq_reg_id = interrupt::register_irq(device.irq_line, ENDPOINT_ID, device.bdf_raw).unwrap_or(0);
        Ok(Self {
            card,
            is_ready: false,
            irq_line: device.irq_line,
            irq_reg_id,
            outbox: Outbox::new(),
            waiting: Waiting::new(),
        })
    }
}

impl crate::Card for Realtek {
    fn interrupt(&self) -> Option<(u8, u64)> {
        (self.irq_reg_id != 0).then_some((self.irq_line, self.irq_reg_id))
    }

    fn quiet(&self) {
        self.card.causes();
    }

    fn use_pool(&mut self, init: DriverInitMsg) {
        const PAGE: u64 = 4096;
        let pool = Pool {
            received: init.rx_base_iova,
            sent: init.tx_base_iova,
            offset: init.hdr_size.into(),
            count: init.pool_count as usize,
        };
        let is_right = |base: u64| base != 0 && base % PAGE == 0;
        if !is_right(pool.received) || !is_right(pool.sent) || pool.offset % 8 != 0 || pool.offset > 1024 || pool.count < 8 {
            debug_write(b"realtek_driver: wrong pool\n");
            return;
        }
        self.outbox.forget();
        self.waiting.forget();
        self.card.use_pool(pool);
        self.is_ready = true;
        debug_write(b"realtek_driver: pool ready\n");
        self.tell_address();
    }

    fn tell_address(&self) {
        send_mac(self.card.address());
    }

    fn serve(&mut self, message: &PacketsMsg) {
        if message.opcode != NET_CTRL_TX_SUBMIT || !self.is_ready {
            return;
        }
        for &buffer in message.free() {
            if !self.card.release(buffer) {
                // Nothing to give back: the card keeps what it has.
                debug_write(b"realtek_driver: not a buffer of the network server\n");
            }
        }
        for &packet in message.packets() {
            if !self.waiting.add(packet) {
                self.outbox.free(packet.buffer, send_packets);
            }
        }
        self.go_on();
    }

    fn poll(&mut self) {
        if !self.is_ready {
            return;
        }
        while let Some((buffer, size)) = self.card.receive() {
            self.outbox.packet(buffer, size, send_packets);
        }
        self.go_on();
    }

    fn go_on(&mut self) {
        while let Some(buffer) = self.card.sent() {
            self.outbox.free(buffer, send_packets);
        }
        while let Some(packet) = self.waiting.first() {
            match self.card.send(packet.buffer, packet.len) {
                Sending::Started => {}
                Sending::Full => break,
                // Lost: whoever sent it finds out, as with a cable.
                Sending::Refused => self.outbox.free(packet.buffer, send_packets),
            }
            self.waiting.pass();
        }
    }

    fn flush(&mut self) {
        self.outbox.flush(send_packets);
    }
}
