//! What each user has of what the kernel keeps for everybody.
//!
//! Tables of the kernel have an end. A program that takes all that it can get only stops the programs of its own user: a
//! user has at most half of a table, and all the programs together leave the last eighth of it to the servers of the system,
//! that run under users of their own.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::ipc_policy::{service_class_of, ServiceClass};
use crate::process::core::pid::Pid;
use crate::process::core::registry::PROCESS_REGISTRY;

/// What is counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Bytes of pipes and local sockets, that wait in the heap until somebody reads them.
    WaitingBytes,
    OpenFiles,
    Memfds,
    EpollWatches,
    LockedFiles,
    LocalSockets,
    /// Files without a name, that somebody still has open.
    LostNames,
}

const KINDS: usize = 7;

impl Kind {
    /// How many there are for everybody.
    pub const fn size(self) -> usize {
        match self {
            // As long as the machine has memory.
            Self::WaitingBytes => usize::MAX,
            Self::OpenFiles => 65_536,
            Self::Memfds | Self::LostNames => 4096,
            Self::EpollWatches | Self::LocalSockets => 8192,
            Self::LockedFiles => 1024,
        }
    }

    /// What one user may have.
    pub const fn share(self) -> usize {
        match self {
            Self::WaitingBytes => 64 << 20,
            _ => self.size() / 2,
        }
    }
}

/// Users that are told apart: the person, and one for each server. Those beyond share the last place.
const PLACES: usize = 64;

struct Place {
    /// The user plus one, 0 while free. A place is never given back.
    user: AtomicU64,
    used: [AtomicUsize; KINDS],
}

static USERS: [Place; PLACES] = [const { Place { user: AtomicU64::new(0), used: [const { AtomicUsize::new(0) }; KINDS] } }; PLACES];

/// What one user has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Account(u8);

/// Asked when a pipe or socket is made, not when bytes move.
pub fn account_of(uid: u32) -> Account {
    let key = u64::from(uid) + 1;
    let found = USERS.iter().position(|place| match place.user.load(Ordering::Acquire) {
        0 => place.user.compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire).map_or_else(|there| there == key, |_| true),
        there => there == key,
    });
    Account(found.unwrap_or(PLACES - 1) as u8)
}

/// The account of the user that `pid` runs as.
pub fn account_of_process(pid: u32) -> Account {
    let user = PROCESS_REGISTRY.find_by_pid(Pid(pid)).map(|pcb| pcb.creds.lock().euid);
    // Nobody, rather than `root`.
    account_of(user.unwrap_or(if pid == 0 { 0 } else { u32::MAX }))
}

impl Account {
    fn used(self, kind: Kind) -> &'static AtomicUsize {
        &USERS[usize::from(self.0) % PLACES].used[kind as usize]
    }

    /// Counts `size` more, unless the share is used up.
    pub fn take(self, kind: Kind, size: usize) -> bool {
        let before = self.used(kind).fetch_add(size, Ordering::Relaxed);
        if before.saturating_add(size) <= kind.share() {
            return true;
        }
        self.give_back(kind, size);
        false
    }

    /// Counts them whatever the share.
    pub fn take_anyway(self, kind: Kind, size: usize) {
        self.used(kind).fetch_add(size, Ordering::Relaxed);
    }

    pub fn give_back(self, kind: Kind, size: usize) {
        self.used(kind).fetch_sub(size, Ordering::Relaxed);
    }
}

/// Something that is counted as long as this value lives.
#[derive(Debug)]
pub struct Charge {
    size: usize,
    account: Account,
    kind: Kind,
}

impl Charge {
    /// `None` if the share is used up. `always`: a small piece in an empty channel, so that a program that has used up the
    /// share of its user does not stop the other pipes of that user.
    pub fn new(account: Account, kind: Kind, size: usize, always: bool) -> Option<Self> {
        if always {
            account.take_anyway(kind, size);
        } else if !account.take(kind, size) {
            return None;
        }
        Some(Self { size, account, kind })
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.account.give_back(self.kind, self.size);
    }
}

/// Who asks for places in tables. Looked for before the table is locked.
#[derive(Clone, Copy, Debug)]
pub struct Asker {
    account: Account,
    is_system: bool,
}

impl Asker {
    /// `pid` 0: the kernel itself.
    pub fn of(pid: u32) -> Self {
        Self { account: account_of_process(pid), is_system: pid <= 1 || service_class_of(Pid(pid)) != ServiceClass::Unknown }
    }

    /// One more place in the table of `kind`, where `used` are taken by everybody.
    pub fn place(self, kind: Kind, used: usize) -> Option<Charge> {
        let size = kind.size();
        let room = if self.is_system { size } else { size - size / 8 };
        (used < room).then(|| Charge::new(self.account, kind, 1, self.is_system)).flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_user_has_its_own_share() {
        const BYTES: Kind = Kind::WaitingBytes;
        let (one, other) = (account_of(70_001), account_of(70_002));
        assert_ne!(one, other);
        assert_eq!(account_of(70_001), one);
        let all = Charge::new(one, BYTES, BYTES.share(), false).expect("the whole share");
        assert!(Charge::new(one, BYTES, 1, false).is_none());
        assert!(Charge::new(one, BYTES, 100, true).is_some());
        assert!(Charge::new(other, BYTES, BYTES.share(), false).is_some());
        // Nor does it have fewer places of another kind.
        assert!(Charge::new(one, Kind::Memfds, Kind::Memfds.share(), false).is_some());
        drop(all);
        assert!(Charge::new(one, BYTES, BYTES.share(), false).is_some());
    }

    #[test]
    fn a_user_leaves_places_and_programs_leave_some_to_the_system() {
        const KIND: Kind = Kind::LockedFiles;
        let [one, other] = [70_003, 70_004].map(|uid| Asker { account: account_of(uid), is_system: false });
        let server = Asker { account: account_of(70_005), is_system: true };
        let mut taken = alloc::vec::Vec::new();
        while let Some(place) = one.place(KIND, taken.len()) {
            taken.push(place);
        }
        assert_eq!(taken.len(), KIND.share());
        while let Some(place) = other.place(KIND, taken.len()) {
            taken.push(place);
        }
        assert_eq!(taken.len(), KIND.size() - KIND.size() / 8);
        while let Some(place) = server.place(KIND, taken.len()) {
            taken.push(place);
        }
        assert_eq!(taken.len(), KIND.size());
        drop(taken);
        assert!(one.place(KIND, 0).is_some());
    }
}
