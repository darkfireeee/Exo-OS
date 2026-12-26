//! The sockets that a program waits for. It sleeps: the kernel has to be told when something comes.

use crate::socket_table::MAX_SOCKETS;

/// What the program knew of a socket when it was told to wait.
#[derive(Clone, Copy)]
struct Known {
    handle: u32,
    mask: u32,
    available: u32,
}

/// One for each socket, until there is something to say.
pub struct Watched {
    known: [Option<Known>; MAX_SOCKETS],
}

impl Default for Watched {
    fn default() -> Self {
        Self::new()
    }
}

impl Watched {
    pub const fn new() -> Self {
        Self { known: [None; MAX_SOCKETS] }
    }

    /// A program is told to wait for the socket `handle`, in place `place` of the table.
    pub fn add(&mut self, place: usize, handle: u32, (mask, available): (u32, u32)) {
        // Somebody else may wait since before, who knows less: both are woken by the first change.
        let before = self.known[place].filter(|known| known.handle == handle);
        let (mask, available) = before.map_or((mask, available), |known| (mask & known.mask, available.min(known.available)));
        self.known[place] = Some(Known { handle, mask, available });
    }

    /// Takes out those that have something new, and gives them to `tell`. `now` is what a socket is like, or `None`
    /// once it is closed.
    pub fn take_new(&mut self, mut now: impl FnMut(u32) -> Option<(u32, u32)>, mut tell: impl FnMut(u32)) {
        for place in &mut self.known {
            let Some(known) = *place else { continue };
            let is_new = match now(known.handle) {
                Some((mask, available)) => mask & !known.mask != 0 || available > known.available,
                None => true,
            };
            if is_new {
                *place = None;
                tell(known.handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    const IN: u32 = 1;
    const OUT: u32 = 4;

    fn told(watched: &mut Watched, now: impl FnMut(u32) -> Option<(u32, u32)>) -> Vec<u32> {
        let mut told = Vec::new();
        watched.take_new(now, |handle| told.push(handle));
        told
    }

    #[test]
    fn only_what_is_new_is_told_and_once() {
        let mut watched = Watched::new();
        watched.add(3, 33, (OUT, 0));
        watched.add(5, 55, (0, 0));
        assert_eq!(told(&mut watched, |_| Some((0, 0))), []);
        assert_eq!(told(&mut watched, |handle| Some(if handle == 33 { (IN | OUT, 7) } else { (0, 0) })), [33]);
        assert_eq!(told(&mut watched, |handle| Some(if handle == 33 { (IN | OUT, 9) } else { (0, 0) })), []);
        assert_eq!(told(&mut watched, |_| Some((OUT, 0))), [55]);
    }

    /// `EPOLLET`: more bytes behind those that nobody has read.
    #[test]
    fn more_of_the_same_is_new() {
        let mut watched = Watched::new();
        watched.add(0, 1, (IN | OUT, 100));
        assert_eq!(told(&mut watched, |_| Some((IN | OUT, 100))), []);
        assert_eq!(told(&mut watched, |_| Some((IN, 40))), []);
        assert_eq!(told(&mut watched, |_| Some((IN | OUT, 101))), [1]);
    }

    /// Two programs wait for the same socket: the one that knows more must not silence the other.
    #[test]
    fn the_first_one_to_wait_is_not_forgotten() {
        let mut watched = Watched::new();
        watched.add(2, 9, (0, 0));
        watched.add(2, 9, (IN | OUT, 50));
        assert_eq!(told(&mut watched, |_| Some((IN, 1))), [9]);
        // Another socket in the same place: what was known of the former one is of no use.
        watched.add(2, 9, (0, 0));
        watched.add(2, 10, (IN, 5));
        assert_eq!(told(&mut watched, |handle| (handle == 10).then_some((IN, 5))), []);
        assert_eq!(told(&mut watched, |_| None), [10]);
    }
}
