//! The right to change one part of the system: a token, for one command and for a time.
//!
//! Nobody owns this right: there is no account that may do everything. `init` asks for a token once the password of the
//! administrator is right, for the child that is going to run the command. The token goes to the programs that this child
//! starts, says which place it opens, and dies with the child, or after its time. A program that does not come from the
//! system loses it before its first instruction: whoever typed the password trusts the command, not what a file of theirs
//! may hold.

use super::{rights::Rights, token::CapObjectType, token::ObjectId};
use crate::process::core::{pcb::ProcessControlBlock, pid::Pid, registry::PROCESS_REGISTRY};
use crate::scheduler::sync::spinlock::SpinLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Place {
    /// `/etc`, but for the keys.
    Settings = 1,
    /// `/bin`, `/lib`, `/usr` and `/apps`. Not `/sbin`: the system itself does not change while it runs.
    Programs = 2,
    /// The disk is checked and repaired. No file can be reached with it.
    Disk = 3,
    /// `/var/log`, only to be read: what the system says about itself, and about everybody.
    Log = 4,
}

/// Whether `path` is this folder, or something in it.
fn is_in(path: &[u8], folder: &[u8]) -> bool {
    path.strip_prefix(folder).is_some_and(|rest| rest.is_empty() || rest[0] == b'/')
}

impl Place {
    pub fn from_number(number: u64) -> Option<Self> {
        [Self::Settings, Self::Programs, Self::Disk, Self::Log].into_iter().find(|&place| place as u64 == number)
    }

    /// The place that is opened to change what is at a path (absolute, normalized, without symbolic links).
    fn of(path: &[u8]) -> Option<Self> {
        if is_in(path, b"/etc") && !is_in(path, b"/etc/exo") {
            Some(Self::Settings)
        } else if [&b"/bin"[..], b"/lib", b"/usr", b"/apps"].into_iter().any(|folder| is_in(path, folder)) {
            Some(Self::Programs)
        } else {
            None
        }
    }
}

/// Longest time that a token may be asked for.
pub const LONGEST_SECONDS: u64 = 15 * 60;

#[derive(Clone, Copy)]
struct Grant {
    object: ObjectId,
    place: Place,
    /// The process that it was made for. Its children have it as long as it lives.
    holder: u32,
    until_ns: u64,
}

/// One command of the administrator at a time, and a few that end.
static GRANTS: SpinLock<[Option<Grant>; 8]> = SpinLock::new([None; 8]);

fn now_ns() -> u64 {
    crate::scheduler::timer::clock::monotonic_ns()
}

/// Gives a token to a process. `false`: no room.
pub fn grant(pcb: &ProcessControlBlock, place: Place, seconds: u64) -> bool {
    let now = now_ns();
    let object = ObjectId::from_raw(crate::security::crypto::rng_u64() >> 1);
    let grant = Grant { object, place, holder: pcb.pid.0, until_ns: now.saturating_add(seconds.min(LONGEST_SECONDS) * 1_000_000_000) };
    let mut grants = GRANTS.lock();
    let Some(slot) = grants.iter_mut().find(|slot| slot.is_none_or(|old| old.until_ns <= now)) else { return false };
    if pcb.cap_table.grant(object, Rights::WRITE, CapObjectType::SystemPlace).is_err() {
        return false;
    }
    *slot = Some(grant);
    true
}

/// Whether this process has a good token for this place now.
pub fn holds(pid: u32, place: Place) -> bool {
    let now = now_ns();
    let grants = *GRANTS.lock();
    let mut good = grants.iter().flatten().filter(|grant| grant.place == place && now < grant.until_ns).peekable();
    if good.peek().is_none() {
        // Nearly always: nobody pays for the others.
        return false;
    }
    PROCESS_REGISTRY
        .find_by_pid(Pid(pid))
        .is_some_and(|pcb| good.any(|grant| pcb.cap_table.check_object(grant.object, Rights::WRITE, CapObjectType::SystemPlace)))
}

/// Whether this process may change what is at `path` (absolute, normalized, without symbolic links) with its token.
pub fn may_change(pid: u32, path: &[u8]) -> bool {
    Place::of(path).is_some_and(|place| holds(pid, place))
}

/// Whether this process may read what is at `path` (absolute, normalized, without symbolic links) with its token. Those that
/// change something open nothing to be read.
pub fn may_read(pid: u32, path: &[u8]) -> bool {
    is_in(path, b"/var/log") && holds(pid, Place::Log)
}

/// Takes all of them back from a process: it is about to run a program that does not come from the system.
pub fn drop_from(pid: u32) {
    if let Some(pcb) = PROCESS_REGISTRY.find_by_pid(Pid(pid)) {
        for grant in GRANTS.lock().iter().flatten() {
            // It may have only some of them.
            let _had_it = pcb.cap_table.remove(grant.object).is_ok();
        }
    }
}

/// The process has ended: nobody has its tokens any more, not even the children that it has left behind.
pub fn forget_process(pid: u32) {
    for slot in GRANTS.lock().iter_mut() {
        if slot.is_some_and(|grant| grant.holder == pid) {
            *slot = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_path_has_one_place_at_most() {
        for (path, place) in [
            (&b"/etc"[..], Some(Place::Settings)),
            (b"/etc/passwd", Some(Place::Settings)),
            (b"/etc/exo", None),
            (b"/etc/exo/admin.key", None),
            (b"/etc/exonet/pacts.signed", Some(Place::Settings)),
            (b"/etcetera", None),
            (b"/bin/ls", Some(Place::Programs)),
            (b"/apps", Some(Place::Programs)),
            (b"/sbin/exo-init-server", None),
            (b"/binary", None),
            // Nobody changes the log.
            (b"/var/log", None),
            (b"/var/log/system.log", None),
            (b"/", None),
            (b"", None),
            (b"/home/user/etc/passwd", None),
        ] {
            assert_eq!(Place::of(path), place, "{}", core::str::from_utf8(path).unwrap());
        }
        let known = [Place::Settings, Place::Programs, Place::Disk, Place::Log].map(Some);
        assert_eq!([1, 2, 3, 4].map(Place::from_number), known);
        assert_eq!([0, 5, u64::MAX].map(Place::from_number), [None; 3]);
    }
}
