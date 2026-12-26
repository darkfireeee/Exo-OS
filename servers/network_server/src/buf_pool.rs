use core::sync::atomic::{AtomicU8, Ordering};

use exo_syscall_abi as syscall;

pub const PAGE_SIZE: usize = 4096;
pub const RX_POOL_SIZE: usize = 256;
pub const TX_POOL_SIZE: usize = 256;
/// Where a packet starts in its page: the cards of Realtek want a multiple of 8, and VirtIO puts a header of
/// 12 bytes just before.
pub const PACKET_OFFSET: usize = 16;

/// Who has a transmit buffer: nobody, this server, or the driver.
const FREE: u8 = 0;
const OURS: u8 = 1;
const LENT: u8 = 2;

pub struct NetBufPool {
    rx_base_virt: u64,
    rx_base_iova: u64,
    tx_base_virt: u64,
    tx_base_iova: u64,
    hdr_size: usize,
    ready: bool,
    tx_state: [AtomicU8; TX_POOL_SIZE],
}

impl NetBufPool {
    pub const fn empty() -> Self {
        Self {
            rx_base_virt: 0,
            rx_base_iova: 0,
            tx_base_virt: 0,
            tx_base_iova: 0,
            hdr_size: PACKET_OFFSET,
            ready: false,
            tx_state: [const { AtomicU8::new(FREE) }; TX_POOL_SIZE],
        }
    }

    pub fn init(hdr_size: usize) -> Result<Self, i64> {
        let mut rx_virt = 0u64;
        let rx_iova = unsafe {
            syscall::syscall5(
                syscall::SYS_DMA_ALLOC,
                (RX_POOL_SIZE * PAGE_SIZE) as u64,
                syscall::DMA_FROM_DEVICE,
                &mut rx_virt as *mut u64 as u64,
                0,
                0,
            )
        };
        if rx_iova < 0 {
            return Err(rx_iova);
        }

        let mut tx_virt = 0u64;
        let tx_iova = unsafe {
            syscall::syscall5(
                syscall::SYS_DMA_ALLOC,
                (TX_POOL_SIZE * PAGE_SIZE) as u64,
                syscall::DMA_TO_DEVICE,
                &mut tx_virt as *mut u64 as u64,
                0,
                0,
            )
        };
        if tx_iova < 0 {
            unsafe {
                let _ = syscall::syscall3(
                    syscall::SYS_DMA_FREE,
                    rx_iova as u64,
                    (RX_POOL_SIZE * PAGE_SIZE) as u64,
                    0,
                );
            }
            return Err(tx_iova);
        }

        Ok(Self {
            rx_base_virt: rx_virt,
            rx_base_iova: rx_iova as u64,
            tx_base_virt: tx_virt,
            tx_base_iova: tx_iova as u64,
            hdr_size,
            ready: true,
            tx_state: [const { AtomicU8::new(FREE) }; TX_POOL_SIZE],
        })
    }

    pub const fn ready(&self) -> bool {
        self.ready
    }

    pub const fn hdr_size(&self) -> usize {
        self.hdr_size
    }

    pub const fn rx_base_iova(&self) -> u64 {
        self.rx_base_iova
    }

    pub const fn tx_base_iova(&self) -> u64 {
        self.tx_base_iova
    }

    pub fn rx_payload_ptr_mut(&self, idx: usize) -> *mut u8 {
        (self.rx_base_virt + (idx * PAGE_SIZE + self.hdr_size) as u64) as *mut u8
    }

    pub fn tx_payload_ptr_mut(&self, idx: usize) -> *mut u8 {
        (self.tx_base_virt + (idx * PAGE_SIZE + self.hdr_size) as u64) as *mut u8
    }

    pub fn tx_header_ptr_mut(&self, idx: usize) -> *mut u8 {
        (self.tx_base_virt + (idx * PAGE_SIZE) as u64) as *mut u8
    }

    pub fn tx_iova(&self, idx: usize) -> u64 {
        self.tx_base_iova + (idx * PAGE_SIZE) as u64
    }

    pub fn tx_alloc(&self) -> Option<u16> {
        self.tx_state.iter().position(|state| {
            state.compare_exchange(FREE, OURS, Ordering::AcqRel, Ordering::Relaxed).is_ok()
        }).map(|buffer| buffer as u16)
    }

    /// The driver has it from now on.
    pub fn tx_lend(&self, buffer: u16) {
        if let Some(state) = self.tx_state.get(usize::from(buffer)) {
            state.store(LENT, Ordering::Release);
        }
    }

    /// The driver gives it back. One that it does not have is still in use here: nothing changes.
    pub fn tx_return(&self, buffer: u16) {
        if let Some(state) = self.tx_state.get(usize::from(buffer)) {
            // An error: it was not lent.
            let _is_returned = state.compare_exchange(LENT, FREE, Ordering::AcqRel, Ordering::Relaxed).is_ok();
        }
    }

    /// Takes back every transmit buffer, those given to the driver included.
    pub fn tx_free_all(&self) {
        self.tx_state.iter().for_each(|state| state.store(FREE, Ordering::Release));
    }

    pub fn tx_free(&self, buffer: u16) {
        if let Some(state) = self.tx_state.get(usize::from(buffer)) {
            state.store(FREE, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A driver that lies cannot make two packets share a buffer.
    #[test]
    fn a_driver_only_gives_back_what_it_has() {
        let pool = NetBufPool::empty();
        let (ours, lent) = (pool.tx_alloc().unwrap(), pool.tx_alloc().unwrap());
        pool.tx_lend(lent);
        for buffer in [ours, lent, lent, TX_POOL_SIZE as u16, u16::MAX] {
            pool.tx_return(buffer);
        }
        assert_eq!((pool.tx_alloc(), pool.tx_alloc()), (Some(lent), Some(lent + 1)));
        pool.tx_free(ours);
        assert_eq!(pool.tx_alloc(), Some(ours));
    }
}
