use crate::buf_pool::{NetBufPool, RX_POOL_SIZE};

#[derive(Clone, Copy)]
pub struct NetBufRef {
    pub pool_idx: u16,
    pub len: u16,
}

impl NetBufRef {
    pub const fn empty() -> Self {
        Self {
            pool_idx: 0,
            len: 0,
        }
    }
}

pub struct PacketRing {
    slots: [NetBufRef; 128],
    head: usize,
    tail: usize,
    count: usize,
}

impl PacketRing {
    pub const fn new() -> Self {
        Self {
            slots: [NetBufRef::empty(); 128],
            head: 0,
            tail: 0,
            count: 0,
        }
    }

    pub fn push(&mut self, item: NetBufRef) -> bool {
        if self.count == self.slots.len() {
            return false;
        }
        self.slots[self.tail & (self.slots.len() - 1)] = item;
        self.tail = self.tail.wrapping_add(1);
        self.count += 1;
        true
    }

    pub fn pop(&mut self) -> Option<NetBufRef> {
        if self.count == 0 {
            return None;
        }
        let item = self.slots[self.head & (self.slots.len() - 1)];
        self.head = self.head.wrapping_add(1);
        self.count -= 1;
        Some(item)
    }

    fn first(&self) -> Option<NetBufRef> {
        (self.count != 0).then(|| self.slots[self.head & (self.slots.len() - 1)])
    }

    pub const fn len(&self) -> usize {
        self.count
    }
}

pub struct ExoNetDevice {
    rx_ring: PacketRing,
    tx_ring: PacketRing,
    released_buf: [u16; 256],
    released_count: usize,
    pub dropped_rx: u64,
    pub dropped_tx: u64,
    pub dropped_rx_tx_token: u64,
}

impl ExoNetDevice {
    pub const fn new() -> Self {
        Self {
            rx_ring: PacketRing::new(),
            tx_ring: PacketRing::new(),
            released_buf: [0; 256],
            released_count: 0,
            dropped_rx: 0,
            dropped_tx: 0,
            dropped_rx_tx_token: 0,
        }
    }

    pub fn push_rx_from_driver(&mut self, pool_idx: u16, len: u16) -> bool {
        if (pool_idx as usize) >= RX_POOL_SIZE {
            self.dropped_rx = self.dropped_rx.saturating_add(1);
            return false;
        }
        if self.rx_ring.push(NetBufRef { pool_idx, len }) {
            true
        } else {
            self.dropped_rx = self.dropped_rx.saturating_add(1);
            self.release_rx(pool_idx);
            false
        }
    }

    pub fn poll_ingress_single(&mut self, _pool: &NetBufPool) -> bool {
        let Some(buf) = self.rx_ring.pop() else {
            return false;
        };
        self.release_rx(buf.pool_idx);
        true
    }

    /// What `pop_rx_for_stack` will give.
    pub fn peek_rx_for_stack(&self) -> Option<NetBufRef> {
        self.rx_ring.first()
    }

    pub fn pop_rx_for_stack(&mut self) -> Option<NetBufRef> {
        self.rx_ring.pop()
    }

    pub fn submit_tx(&mut self, pool: &NetBufPool, len: usize) -> Result<u16, i64> {
        let Some(idx) = pool.tx_alloc() else {
            self.dropped_tx = self.dropped_tx.saturating_add(1);
            return Err(exo_syscall_abi::ENOBUFS);
        };
        if pool.ready() {
            // SAFETY: `idx` was exclusively allocated from `pool` and `hdr_size <= PAGE_SIZE`.
            unsafe {
                core::ptr::write_bytes(pool.tx_header_ptr_mut(idx as usize), 0, pool.hdr_size());
            }
        }
        if !self.tx_ring.push(NetBufRef {
            pool_idx: idx,
            len: len.min(u16::MAX as usize) as u16,
        }) {
            pool.tx_free(idx);
            self.dropped_tx = self.dropped_tx.saturating_add(1);
            return Err(exo_syscall_abi::ENOBUFS);
        }
        Ok(idx)
    }

    /// The next packet to send, that stays there until [`Self::pass_tx`].
    pub fn first_tx(&self) -> Option<NetBufRef> {
        self.tx_ring.first()
    }

    pub fn pass_tx(&mut self) {
        self.tx_ring.pop();
    }

    /// Buffers that the card can fill again, in order.
    pub fn released(&self) -> &[u16] {
        &self.released_buf[..self.released_count]
    }

    /// The first `count` of them have been given back.
    pub fn pass_released(&mut self, count: usize) {
        self.released_buf.copy_within(count..self.released_count, 0);
        self.released_count -= count;
    }

    /// There is no driver: what is for it is lost.
    pub fn drop_all(&mut self, pool: &NetBufPool) {
        while let Some(packet) = self.tx_ring.pop() {
            self.dropped_tx = self.dropped_tx.saturating_add(1);
            pool.tx_free(packet.pool_idx);
        }
        self.released_count = 0;
    }

    pub fn queue_tx_idx(&mut self, pool_idx: u16, len: usize) -> Result<(), i64> {
        if !self.tx_ring.push(NetBufRef {
            pool_idx,
            len: len.min(u16::MAX as usize) as u16,
        }) {
            self.dropped_tx = self.dropped_tx.saturating_add(1);
            return Err(exo_syscall_abi::ENOBUFS);
        }
        Ok(())
    }

    pub fn release_rx(&mut self, pool_idx: u16) {
        if self.released_count < self.released_buf.len() {
            self.released_buf[self.released_count] = pool_idx;
            self.released_count += 1;
        } else {
            self.dropped_rx = self.dropped_rx.saturating_add(1);
        }
    }

    /// Forgets the packets exchanged with a driver that died: the next one starts with every
    /// buffer. TCP sends again what was lost.
    pub fn forget_driver(&mut self, pool: &NetBufPool) {
        self.rx_ring = PacketRing::new();
        self.tx_ring = PacketRing::new();
        self.released_count = 0;
        pool.tx_free_all();
    }

    pub fn rx_depth(&self) -> usize {
        self.rx_ring.len()
    }

    pub fn tx_depth(&self) -> usize {
        self.tx_ring.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buf_pool::TX_POOL_SIZE;

    #[test]
    fn a_new_driver_starts_with_every_buffer() {
        let pool = NetBufPool::empty();
        let mut device = ExoNetDevice::new();
        // Buffers queued here, and buffers that the dead driver never gave back.
        for _ in 0..TX_POOL_SIZE {
            let idx = pool.tx_alloc().expect("free buffer");
            let _ = device.queue_tx_idx(idx, 60);
        }
        assert!(device.push_rx_from_driver(3, 60));
        device.release_rx(4);
        assert_eq!(pool.tx_alloc(), None);

        device.forget_driver(&pool);
        assert_eq!((device.rx_depth(), device.tx_depth(), device.released_count), (0, 0, 0));
        let free = core::iter::from_fn(|| pool.tx_alloc()).count();
        assert_eq!(free, TX_POOL_SIZE);
    }
}
