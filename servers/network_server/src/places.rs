//! Which buffers each TCP connection has. Those of the first connections with other computers are large: what can be on
//! its way at a time decides how fast a far computer can send. The others are smaller, so that computers that send to
//! programs that do not read cannot fill the memory of the machine.

use exo_syscall_abi::link::{Buffers, LARGE_LINKS, LINKS};

/// The connection that has each large pair of buffers.
pub struct Places {
    large: [Option<usize>; LARGE_LINKS],
}

impl Places {
    pub const fn new() -> Self {
        Self { large: [None; LARGE_LINKS] }
    }

    fn large_of(&self, slot: usize) -> Option<usize> {
        self.large.iter().position(|&owner| owner == Some(slot))
    }

    pub fn is_large(&self, slot: usize) -> bool {
        self.large_of(slot).is_some()
    }

    /// The buffers of the connection `slot`.
    pub fn of(&self, slot: usize) -> Buffers {
        self.large_of(slot).map_or(Buffers::usual(slot), Buffers::large)
    }

    /// Gives large buffers to a connection that has not started. `false`: there are none left, or it has them.
    pub fn enlarge(&mut self, slot: usize) -> bool {
        debug_assert!(slot < LINKS);
        let free = self.large.iter().position(Option::is_none).filter(|_| self.large_of(slot).is_none());
        free.is_some_and(|number| self.large[number].replace(slot).is_none())
    }

    /// The large buffers of connections that `is_over`, that nobody has any more. Their memory has to be given back.
    pub fn take_unused<'a>(&'a mut self, is_over: impl Fn(usize) -> bool + 'a) -> impl Iterator<Item = Buffers> + 'a {
        self.large.iter_mut().enumerate().filter_map(move |(number, owner)| {
            owner.take_if(|slot| is_over(*slot)).map(|_| Buffers::large(number))
        })
    }
}

impl Default for Places {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use exo_syscall_abi::link::{RX_MEMORY, TX_MEMORY};
    use std::vec::Vec;

    /// Two connections never share a byte, nor go beyond the memory that the kernel knows.
    #[test]
    fn buffers_never_overlap() {
        let mut places = Places::new();
        assert_eq!((0..LINKS).filter(|&slot| places.enlarge(slot * 7 % LINKS)).count(), LARGE_LINKS);
        for (of, end) in [(0, RX_MEMORY), (1, TX_MEMORY)] {
            let mut pieces: Vec<_> = (0..LINKS)
                .map(|slot| places.of(slot))
                .map(|b| [(b.rx_at, b.rx_size), (b.tx_at, b.tx_size)][of])
                .collect();
            pieces.sort_unstable();
            assert!(pieces.windows(2).all(|pair| pair[0].0 + pair[0].1 <= pair[1].0));
            assert!(pieces.last().is_some_and(|last| last.0 + last.1 <= end));
        }
    }

    #[test]
    fn large_buffers_come_back_once_and_go_to_another() {
        let mut places = Places::new();
        assert!((10..10 + LARGE_LINKS).all(|slot| places.enlarge(slot)));
        assert!(!places.enlarge(10) && !places.enlarge(40));
        assert_eq!(places.of(40), Buffers::usual(40));
        let was = places.of(12);
        assert_eq!(places.take_unused(|slot| slot == 12).collect::<Vec<_>>(), [was]);
        assert_eq!(places.take_unused(|slot| slot == 12).count(), 0);
        assert_eq!(places.of(12), Buffers::usual(12));
        assert!(places.enlarge(40));
        assert_eq!((places.of(40), places.of(13).rx_size), (was, Buffers::large(0).rx_size));
    }
}
