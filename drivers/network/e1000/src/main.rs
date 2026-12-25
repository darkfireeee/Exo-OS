#![no_std]
#![no_main]
#![allow(dead_code, static_mut_refs)]


use exo_syscall_abi as syscall;

mod grant_adapter;
mod interrupt;
mod mac;
mod pci;
mod realtek;
mod regs;
mod rx;
mod tx;

use grant_adapter::E1000GrantAdapter;
use realtek::Realtek;
use rx::{RxRing, RX_RING_SIZE};
use tx::{TxRing, TX_RING_SIZE};

const ENDPOINT_ID: u64 = 21;
const NETWORK_ENDPOINT_ID: u64 = 7;
const PAGE_SIZE: usize = 4096;

use syscall::{
    DriverCtrlMsg as NetCtrlEnvelope, DriverInitMsg, MacReplyMsg, RxPacketRef, RxReadyMsg,
    RxReleaseMsg, TxCompleteMsg, TxSubmitMsg, NET_CTRL_DRIVER_INIT, NET_CTRL_MAC_QUERY,
    NET_CTRL_MAC_REPLY, NET_CTRL_RX_READY, NET_CTRL_RX_RELEASE, NET_CTRL_TX_COMPLETE,
    NET_CTRL_TX_SUBMIT,
};
// Must stay EVEN (bit 0 = IPC_FLAG_TIMEOUT)
const IPC_RECV_TIMEOUT_MS: u64 = 4;

struct DmaRegion {
    virt: u64,
    iova: u64,
}

struct E1000Driver {
    mmio: *mut u8,
    bdf_raw: u32,
    irq_line: u8,
    irq_reg_id: u64,
    mac: [u8; 6],
    rx: RxRing,
    tx: TxRing,
    rx_released: [bool; RX_RING_SIZE],
    rx_tail: usize,
    rx_base_iova: u64,
    tx_base_iova: u64,
    hdr_size: usize,
    pool_count: usize,
    online: bool,
    pool_ready: bool,
    saw_tx: bool,
    saw_rx: bool,
    grant_adapter: E1000GrantAdapter,
}

impl E1000Driver {
    const fn new() -> Self {
        Self {
            mmio: core::ptr::null_mut(),
            bdf_raw: 0,
            irq_line: 0,
            irq_reg_id: 0,
            mac: mac::DEFAULT_MAC,
            rx: RxRing::empty(),
            tx: TxRing::empty(),
            rx_released: [false; RX_RING_SIZE],
            rx_tail: 0,
            rx_base_iova: 0,
            tx_base_iova: 0,
            hdr_size: 10,
            pool_count: 0,
            online: false,
            pool_ready: false,
            saw_tx: false,
            saw_rx: false,
            grant_adapter: E1000GrantAdapter::new(),
        }
    }

    fn init_hardware(&mut self) -> Result<(), i64> {
        let pci = pci::discover_and_map()?;
        self.mmio = pci.bar0_virt;
        self.bdf_raw = pci.bdf_raw;
        self.irq_line = pci.irq_line;
        debug_write(b"e1000_driver: pci mapped\n");

        unsafe {
            self.reset_device()?;
        }
        pci::start_dma()?;
        let rx_mem = dma_alloc(core::mem::size_of::<rx::RxDesc>() * RX_RING_SIZE)?;
        let tx_mem = dma_alloc(core::mem::size_of::<tx::TxDesc>() * TX_RING_SIZE)?;
        debug_write(b"e1000_driver: rings mapped\n");

        unsafe {
            interrupt::disable(self.mmio);
            self.rx.init(rx_mem.virt, rx_mem.iova);
            self.tx.init(tx_mem.virt, tx_mem.iova);
            debug_write(b"e1000_driver: rings initialized\n");
            self.program_rings();
            self.mac = mac::read_mac(self.mmio);
            self.program_tx();
            self.clear_multicast_table();
            self.irq_reg_id =
                interrupt::register_irq(self.irq_line, ENDPOINT_ID, self.bdf_raw).unwrap_or(0);
        }
        self.online = true;
        Ok(())
    }

    unsafe fn reset_device(&self) -> Result<(), i64> {
        let ctrl = unsafe { read32(self.mmio, regs::CTRL) };
        unsafe { write32(self.mmio, regs::CTRL, ctrl | regs::CTRL_RST) };

        let mut spins = 0usize;
        while spins < 1_000_000 {
            if unsafe { read32(self.mmio, regs::CTRL) } & regs::CTRL_RST == 0 {
                let ctrl = unsafe { read32(self.mmio, regs::CTRL) };
                unsafe {
                    write32(self.mmio, regs::CTRL, ctrl | regs::CTRL_SLU);
                    interrupt::disable(self.mmio);
                    let _ = interrupt::read_cause(self.mmio);
                }
                debug_write(b"e1000_driver: reset ready\n");
                return Ok(());
            }
            core::hint::spin_loop();
            spins += 1;
        }
        Err(syscall::EAGAIN)
    }

    unsafe fn program_rings(&self) {
        unsafe {
            write32(self.mmio, regs::RDBAL, self.rx.iova as u32);
            write32(self.mmio, regs::RDBAH, (self.rx.iova >> 32) as u32);
            write32(
                self.mmio,
                regs::RDLEN,
                (core::mem::size_of::<rx::RxDesc>() * RX_RING_SIZE) as u32,
            );
            write32(self.mmio, regs::RDH, 0);
            write32(self.mmio, regs::RDT, 0);

            write32(self.mmio, regs::TDBAL, self.tx.iova as u32);
            write32(self.mmio, regs::TDBAH, (self.tx.iova >> 32) as u32);
            write32(
                self.mmio,
                regs::TDLEN,
                (core::mem::size_of::<tx::TxDesc>() * TX_RING_SIZE) as u32,
            );
            write32(self.mmio, regs::TDH, 0);
            write32(self.mmio, regs::TDT, 0);
        }
    }

    unsafe fn program_tx(&self) {
        let tctl = regs::TCTL_EN
            | regs::TCTL_PSP
            | (0x0f << regs::TCTL_CT_SHIFT)
            | (0x40 << regs::TCTL_COLD_SHIFT);
        unsafe {
            write32(self.mmio, regs::TCTL, tctl);
            write32(self.mmio, regs::TIPG, 0x0060_2006);
        }
    }

    unsafe fn program_rx(&self) {
        let rctl = regs::RCTL_EN
            | regs::RCTL_MPE
            | regs::RCTL_BAM
            | regs::RCTL_BSIZE_2048
            | regs::RCTL_SECRC;
        unsafe { write32(self.mmio, regs::RCTL, rctl) };
    }

    unsafe fn clear_multicast_table(&self) {
        let mut idx = 0usize;
        while idx < 128 {
            unsafe { write32(self.mmio, regs::MTA + idx * 4, 0) };
            idx += 1;
        }
    }

    fn apply_driver_init(&mut self, init: DriverInitMsg) {
        if init.opcode != NET_CTRL_DRIVER_INIT || !self.online {
            return;
        }
        // T12-002: Validation of provided IOVA addresses
        let ring_len = (init.pool_count as usize).min(RX_RING_SIZE) & !7;
        if init.rx_base_iova == 0
            || init.tx_base_iova == 0
            || init.rx_base_iova % PAGE_SIZE as u64 != 0
            || init.tx_base_iova % PAGE_SIZE as u64 != 0
            || ring_len < 8
        {
            return;
        }
        self.pool_ready = false;
        // Quiesce RX hardware before rewriting descriptors or rebinding a new NetBufPool
        // (e.g., after network_server cold respawn in ExoPhoenix).
        // SAFETY: `self.mmio` is valid BAR0 MMIO mapped during `init_hardware`.
        unsafe {
            interrupt::disable(self.mmio);
            write32(self.mmio, regs::RCTL, 0);
            let _ = read32(self.mmio, regs::STATUS);
            let _ = interrupt::read_cause(self.mmio);
            write32(
                self.mmio,
                regs::RDLEN,
                (core::mem::size_of::<rx::RxDesc>() * ring_len) as u32,
            );
            write32(self.mmio, regs::RDH, 0);
            write32(self.mmio, regs::RDT, 0);
            self.rx.reset(ring_len);
        }
        self.rx_released = [false; RX_RING_SIZE];
        self.rx_base_iova = init.rx_base_iova;
        self.tx_base_iova = init.tx_base_iova;
        self.hdr_size = init.hdr_size as usize;
        self.pool_count = ring_len;
        let mut idx = 0usize;
        while idx < self.pool_count {
            // SAFETY: `idx < self.pool_count == self.rx.len`; writes volatile descriptor + Release fence.
            unsafe {
                self.rx
                    .set_buffer(idx, self.rx_iova(idx).saturating_add(self.hdr_size as u64));
            }
            idx += 1;
        }
        self.rx_tail = self.pool_count.saturating_sub(1);
        self.pool_ready = true;
        debug_write(b"e1000_driver: pool ready\n");
        // SAFETY: RX descriptors are published with Release fence before programming RDT & RCTL.
        unsafe {
            write32(self.mmio, regs::RDT, self.rx_tail as u32);
            self.program_rx();
            interrupt::enable_basic(self.mmio);
        }
        self.send_mac_reply();
    }

    fn process_rx_releases(&mut self, msg: RxReleaseMsg) {
        if msg.opcode != NET_CTRL_RX_RELEASE || !self.online || !self.pool_ready || self.pool_count == 0
        {
            return;
        }
        let count = (msg.count as usize).min(msg.pool_idx.len());
        let mut i = 0usize;
        while i < count {
            let idx = msg.pool_idx[i] as usize;
            if idx < self.pool_count {
                // SAFETY: `idx < self.pool_count`; refills descriptor with volatile write + Release fence.
                unsafe {
                    self.rx
                        .set_buffer(idx, self.rx_iova(idx).saturating_add(self.hdr_size as u64));
                }
                self.rx_released[idx] = true;
            }
            i += 1;
        }
        let mut advanced = false;
        loop {
            let next = (self.rx_tail + 1) % self.pool_count;
            if !self.rx_released[next] {
                break;
            }
            self.rx_released[next] = false;
            self.rx_tail = next;
            advanced = true;
        }
        if advanced {
            // SAFETY: contiguous prefix of released RX descriptors was published before updating RDT.
            unsafe {
                write32(self.mmio, regs::RDT, self.rx_tail as u32);
            }
        }
    }

    fn process_tx_submit(&mut self, msg: TxSubmitMsg) {
        if msg.opcode != NET_CTRL_TX_SUBMIT {
            return;
        }
        let idx = msg.pool_idx as usize;
        if !self.online || !self.pool_ready || idx >= TX_RING_SIZE || msg.len == 0 {
            send_tx_complete(msg.pool_idx);
            return;
        }
        let addr = self.tx_iova(idx).saturating_add(self.hdr_size as u64);
        unsafe {
            if let Some(desc_idx) = self.tx.prepare(addr, msg.len) {
                if !self.saw_tx {
                    self.saw_tx = true;
                }
                write32(self.mmio, regs::TDT, self.tx.tail as u32);
                let mut spins = 0usize;
                while spins < 100_000 {
                    if self.tx.completed(desc_idx) {
                        break;
                    }
                    core::hint::spin_loop();
                    spins += 1;
                }
            }
        }
        send_tx_complete(msg.pool_idx);
    }

    fn poll_rx(&mut self) {
        if !self.online || !self.pool_ready {
            return;
        }
        unsafe {
            let _ = interrupt::read_cause(self.mmio);
        }
        let mut packets = RxPackets::new();
        loop {
            let Some((pool_idx, len)) = (unsafe { self.rx.poll_one() }) else {
                break;
            };
            if !self.saw_rx {
                self.saw_rx = true;
            }
            packets.push(pool_idx, len);
        }
        packets.send();
    }

    fn send_mac_reply(&self) {
        send_mac(self.mac);
    }

    #[inline]
    fn rx_iova(&self, idx: usize) -> u64 {
        self.rx_base_iova + (idx * PAGE_SIZE) as u64
    }

    #[inline]
    fn tx_iova(&self, idx: usize) -> u64 {
        self.tx_base_iova + (idx * PAGE_SIZE) as u64
    }
}

fn send_tx_complete(buffer: u16) {
    let mut complete = TxCompleteMsg { opcode: NET_CTRL_TX_COMPLETE, count: 1, pool_idx: [0; 20] };
    complete.pool_idx[0] = buffer;
    send_message(NET_CTRL_TX_COMPLETE, &complete);
}

static mut DRIVER: E1000Driver = E1000Driver::new();

#[no_mangle]
pub extern "C" fn _start() -> ! {
    register_service_endpoint();
    debug_write(b"e1000_driver: boot\n");
    unsafe {
        match DRIVER.init_hardware() {
            Ok(()) => {
                register_transport_endpoint();
                debug_write(b"e1000_driver: hardware ready\n");
            }
            Err(err) if err == syscall::ENOENT => {
                debug_write(b"e1000_driver: hardware absent\n");
            }
            Err(err) => debug_errno(b"e1000_driver: hardware unavailable errno ", err),
        }
    }
    // This process drives one card: one of Realtek if there is none of Intel.
    // SAFETY: only this thread uses the driver.
    let has_intel = unsafe { DRIVER.online };
    let mut realtek = if has_intel { None } else { find_realtek() };

    let mut request = NetCtrlEnvelope::zeroed();
    loop {
        let rc = recv(&mut request);
        if let Some(card) = realtek.as_mut() {
            serve(card, rc, &request);
            continue;
        }
        if rc == 9 {
            // SAFETY: `request` is at least 9 bytes (NetCtrlEnvelope); single-threaded driver loop.
            unsafe {
                let raw = core::slice::from_raw_parts(
                    &request as *const NetCtrlEnvelope as *const u8,
                    9,
                );
                let wave_gen = u64::from_le_bytes([
                    raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7], raw[8],
                ]);
                if DRIVER.irq_reg_id != 0 {
                    // Lets go of the line, even if there is nowhere to put packets yet:
                    // otherwise the interrupt comes back for ever.
                    let _ = interrupt::read_cause(DRIVER.mmio);
                }
                DRIVER.poll_rx();
                if DRIVER.irq_reg_id != 0 {
                    let _ = interrupt::ack_irq(
                        DRIVER.irq_line,
                        DRIVER.irq_reg_id,
                        0,
                        wave_gen,
                        true,
                    );
                }
            }
            continue;
        }
        if rc > 0 {
            unsafe {
                match request.msg_type {
                    NET_CTRL_DRIVER_INIT => {
                        let init = core::ptr::read_unaligned(
                            request.payload.as_ptr() as *const DriverInitMsg
                        );
                        DRIVER.apply_driver_init(init);
                    }
                    NET_CTRL_RX_RELEASE => {
                        let msg = core::ptr::read_unaligned(
                            request.payload.as_ptr() as *const RxReleaseMsg
                        );
                        DRIVER.process_rx_releases(msg);
                    }
                    NET_CTRL_MAC_QUERY => DRIVER.send_mac_reply(),
                    NET_CTRL_TX_SUBMIT => {
                        let msg = core::ptr::read_unaligned(
                            request.payload.as_ptr() as *const TxSubmitMsg
                        );
                        DRIVER.process_tx_submit(msg);
                    }
                    _ => {}
                }
                DRIVER.poll_rx();
            }
        } else {
            unsafe {
                DRIVER.poll_rx();
            }
        }
    }
}

fn find_realtek() -> Option<Realtek> {
    match Realtek::find() {
        Ok(card) => {
            register_transport_endpoint();
            Some(card)
        }
        Err(errno) => {
            if errno != syscall::ENOENT {
                debug_errno(b"realtek_driver: hardware unavailable errno ", errno);
            }
            None
        }
    }
}

/// One turn of the loop, with a card of Realtek. `received` is what `recv` has returned.
fn serve(card: &mut Realtek, received: i64, request: &NetCtrlEnvelope) {
    /// Vector, then number of the wave to acknowledge.
    const INTERRUPT: i64 = 9;
    if received == INTERRUPT {
        // SAFETY: `NetCtrlEnvelope` is larger than nine bytes, and made of plain numbers.
        let bytes: [u8; 9] = unsafe { (request as *const NetCtrlEnvelope).cast::<[u8; 9]>().read() };
        let mut wave = [0; 8];
        wave.copy_from_slice(&bytes[1..]);
        // The card lets go of the line first: otherwise the interrupt comes back for ever.
        card.causes();
        card.poll();
        if card.irq_reg_id != 0 {
            let _ = interrupt::ack_irq(card.irq_line, card.irq_reg_id, 0, u64::from_le_bytes(wave), true);
        }
        return;
    }
    if received > 0 {
        let payload = request.payload.as_ptr();
        // SAFETY: each message is made of plain numbers, and fits in the payload.
        unsafe {
            match request.msg_type {
                NET_CTRL_DRIVER_INIT => card.use_pool(payload.cast::<DriverInitMsg>().read_unaligned()),
                NET_CTRL_RX_RELEASE => card.release(payload.cast::<RxReleaseMsg>().read_unaligned()),
                NET_CTRL_TX_SUBMIT => card.send(payload.cast::<TxSubmitMsg>().read_unaligned()),
                NET_CTRL_MAC_QUERY => card.tell_address(),
                _ => {}
            }
        }
    }
    card.poll();
}

/// Packets for the network server, several in a message.
struct RxPackets(RxReadyMsg);

impl RxPackets {
    fn new() -> Self {
        Self(RxReadyMsg { opcode: NET_CTRL_RX_READY, count: 0, entries: [RxPacketRef { pool_idx: 0, len: 0 }; 20] })
    }

    fn push(&mut self, buffer: u16, size: u16) {
        self.0.entries[self.0.count as usize] = RxPacketRef { pool_idx: buffer, len: size };
        self.0.count += 1;
        if self.0.count as usize == self.0.entries.len() {
            self.send();
        }
    }

    fn send(&mut self) {
        if self.0.count != 0 {
            send_message(NET_CTRL_RX_READY, &self.0);
            self.0.count = 0;
        }
    }
}

/// `message` is made of plain numbers, without a hole.
fn send_message<T>(kind: u32, message: &T) {
    // SAFETY: the bytes of `message`, that lives during the call.
    let bytes = unsafe { core::slice::from_raw_parts((message as *const T).cast(), size_of::<T>()) };
    send_ctrl(NETWORK_ENDPOINT_ID, kind, bytes);
}

fn send_mac(mac: [u8; 6]) {
    send_message(NET_CTRL_MAC_REPLY, &MacReplyMsg { opcode: NET_CTRL_MAC_REPLY, mac, _pad: [0; 2] });
}

fn register_service_endpoint() {
    register_endpoint_name(b"e1000_driver");
}

fn register_transport_endpoint() {
    register_endpoint_name(b"e1000_net");
}

fn register_endpoint_name(name: &[u8]) {
    let _ = unsafe {
        syscall::syscall3(
            syscall::SYS_IPC_REGISTER,
            name.as_ptr() as u64,
            name.len() as u64,
            ENDPOINT_ID,
        )
    };
}

fn recv(request: &mut NetCtrlEnvelope) -> i64 {
    unsafe {
        syscall::syscall4(
            syscall::SYS_IPC_RECV,
            ENDPOINT_ID,
            request as *mut NetCtrlEnvelope as u64,
            core::mem::size_of::<NetCtrlEnvelope>() as u64,
            syscall::IPC_FLAG_TIMEOUT | IPC_RECV_TIMEOUT_MS,
        )
    }
}

fn send_ctrl(endpoint: u64, msg_type: u32, payload: &[u8]) {
    let pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) }.max(0) as u32;
    let mut msg = NetCtrlEnvelope {
        sender_pid: pid,
        msg_type,
        payload: [0; syscall::IPC_INLINE_PAYLOAD_SIZE],
    };
    let n = payload.len().min(msg.payload.len());
    msg.payload[..n].copy_from_slice(&payload[..n]);
    let _ = unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            endpoint,
            &msg as *const NetCtrlEnvelope as u64,
            core::mem::size_of::<NetCtrlEnvelope>() as u64,
            syscall::IPC_FLAG_INJECT_SRC_PID,
            0,
            0,
        )
    };
}

fn dma_alloc(size: usize) -> Result<DmaRegion, i64> {
    let mut virt = 0u64;
    let iova = unsafe {
        syscall::syscall5(
            syscall::SYS_DMA_ALLOC,
            size as u64,
            syscall::DMA_BOTH_WAYS,
            &mut virt as *mut u64 as u64,
            0,
            0,
        )
    };
    if iova < 0 {
        Err(iova)
    } else {
        Ok(DmaRegion {
            virt,
            iova: iova as u64,
        })
    }
}

#[inline]
unsafe fn read32(mmio: *mut u8, reg: usize) -> u32 {
    unsafe { core::ptr::read_volatile(mmio.add(reg) as *const u32) }
}

#[inline]
unsafe fn write32(mmio: *mut u8, reg: usize, value: u32) {
    unsafe { core::ptr::write_volatile(mmio.add(reg) as *mut u32, value) };
}

fn debug_write(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    unsafe {
        let _ = syscall::syscall3(
            syscall::SYS_EXO_LOG,
            bytes.as_ptr() as u64,
            bytes.len() as u64,
            1,
        );
    }
}

fn debug_errno(prefix: &[u8], err: i64) {
    debug_write(prefix);
    let negative = err < 0;
    let mut value = if negative {
        err.wrapping_neg() as u64
    } else {
        err as u64
    };
    if negative {
        debug_write(b"-");
    }
    let mut digits = [0u8; 20];
    let mut pos = digits.len();
    if value == 0 {
        pos -= 1;
        digits[pos] = b'0';
    } else {
        while value != 0 {
            pos -= 1;
            digits[pos] = b'0' + (value % 10) as u8;
            value /= 10;
        }
    }
    debug_write(&digits[pos..]);
    debug_write(b"\n");
}

exo_syscall_abi::ring1_nostd_panic_handler!(b"");
