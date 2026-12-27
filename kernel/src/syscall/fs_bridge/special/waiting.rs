//! # syscall/fs_bridge/special/waiting — How much of the kernel's memory one user's bytes may take
//!
//! Bytes of pipes and local sockets wait in the heap of the kernel until somebody reads them. Each user has its own
//! share: a program that writes without end stops the programs of its user, not the servers, that run under users
//! of their own.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// What one user may have waiting.
pub const SHARE: usize = 64 << 20;

/// Users that are told apart: the person, and one for each server. Those beyond share the last place.
const PLACES: usize = 64;

struct Place {
    /// The user plus one, 0 while free. A place is never given back.
    user: AtomicU64,
    bytes: AtomicUsize,
}

static SHARES: [Place; PLACES] = [const { Place { user: AtomicU64::new(0), bytes: AtomicUsize::new(0) } }; PLACES];

/// The share of one user.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Account(u8);

/// The share of `uid`. Asked when a pipe or socket is made, not when bytes move.
pub fn account_of(uid: u32) -> Account {
    let key = u64::from(uid) + 1;
    let found = SHARES.iter().position(|place| {
        place.user.compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire).map_or_else(|there| there == key, |_| true)
    });
    Account(found.unwrap_or(PLACES - 1) as u8)
}

/// The share of the user that `pid` runs as.
pub fn account_of_process(pid: u32) -> Account {
    account_of(super::unix_socket::process_uid_gid(pid).0)
}

impl Account {
    fn bytes(self) -> &'static AtomicUsize {
        &SHARES[usize::from(self.0) % PLACES].bytes
    }

    /// Counts `size` more bytes, unless the share is used up.
    pub fn take(self, size: usize) -> bool {
        let before = self.bytes().fetch_add(size, Ordering::Relaxed);
        if before.saturating_add(size) <= SHARE {
            return true;
        }
        self.give_back(size);
        false
    }

    /// Counts them whatever the share: for one small piece in an empty channel, so that a program that has used
    /// up the share of its user does not stop the other pipes of that user.
    pub fn take_anyway(self, size: usize) {
        self.bytes().fetch_add(size, Ordering::Relaxed);
    }

    pub fn give_back(self, size: usize) {
        self.bytes().fetch_sub(size, Ordering::Relaxed);
    }
}

/// Bytes that are counted as long as this value lives.
#[derive(Debug)]
pub struct Charge {
    account: Account,
    size: usize,
}

impl Charge {
    /// `None` if the share is used up. A small piece for an `empty` place is always taken.
    pub fn new(account: Account, size: usize, empty: bool) -> Option<Self> {
        if empty && size <= super::byte_queue::ATOMIC {
            account.take_anyway(size);
        } else if !account.take(size) {
            return None;
        }
        Some(Self { account, size })
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.account.give_back(self.size);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_user_has_its_own_share() {
        let (one, other) = (account_of(70_001), account_of(70_002));
        assert_ne!(one, other);
        assert_eq!(account_of(70_001), one);
        let all = Charge::new(one, SHARE, false).expect("the whole share");
        assert!(Charge::new(one, 1, false).is_none() && Charge::new(one, 8192, true).is_none());
        assert!(Charge::new(one, 100, true).is_some());
        assert!(Charge::new(other, SHARE, false).is_some());
        drop(all);
        assert!(Charge::new(one, SHARE, false).is_some());
    }
}
