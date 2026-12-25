pub use crate::syscall::{
    DriverInitMsg, NET_CTRL_DRIVER_INIT, NET_CTRL_MAC_QUERY, NET_CTRL_MAC_REPLY,
};
pub const RX_POOL_SIZE: usize = 256;
pub const VIRTIO_NET_F_MRG_RXBUF: u64 = 1u64 << 15;

/// Which receive buffers the card has.
pub struct VirtioNet {
    rx_submitted: [bool; RX_POOL_SIZE],
}

impl VirtioNet {
    pub const fn new() -> Self {
        Self { rx_submitted: [false; RX_POOL_SIZE] }
    }

    /// It has them all.
    pub fn start(&mut self) {
        self.rx_submitted = [true; RX_POOL_SIZE];
    }

    /// The card has filled a buffer. `false`: it did not have it.
    pub fn take_filled(&mut self, buffer: u16) -> bool {
        self.rx_submitted.get_mut(usize::from(buffer)).is_some_and(|has_it| core::mem::replace(has_it, false))
    }

    /// `network_server` gives a buffer back. `false`: the card has it already.
    pub fn give(&mut self, buffer: u16) -> bool {
        self.rx_submitted.get_mut(usize::from(buffer)).is_some_and(|has_it| !core::mem::replace(has_it, true))
    }
}

pub const fn negotiate_hdr_size(features: u64) -> usize {
    if features & VIRTIO_NET_F_MRG_RXBUF != 0 {
        12
    } else {
        12
    }
}
