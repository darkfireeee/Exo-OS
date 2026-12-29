//! # syscall/together/names.rs — Paths, and files that are only read
//!
//! `open` to read, `stat`, `access` and those of their family are the usual ones, with all that they check. What they touch,
//! and what protects it:
//!
//! - the names: whoever gives, moves or takes one is alone. One that has fallen asleep in the middle has the lock of the
//!   names, which is looked at first;
//! - the folders and files in the cache, the rights, the descriptors, the opened files, the state of the disk: a lock each,
//!   that nobody keeps while sleeping;
//! - what `exo_shield` is told: counters, and a queue that has its lock.
//!
//! Where one of them would read the disk, or wait for a server or a person, `fs_bridge::only_alone` stops it before anything
//! has changed.

use crate::fs::exofs::store;
use crate::fs::exofs::syscall::blob_names;
use crate::syscall::fs_bridge::{wants_to_change, START_AGAIN_ALONE};
use crate::syscall::numbers::{EFAULT, SYS_OPEN, SYS_OPENAT};
use crate::syscall::table::get_handler;

/// `open` and `openat`, for a file that is there and is only read.
pub fn only_reads(nr: u64, args: &[u64; 6]) -> bool {
    let flags = match nr {
        SYS_OPEN => args[1],
        SYS_OPENAT => args[2],
        _ => return true,
    };
    u32::try_from(flags).is_ok_and(|flags| !wants_to_change(flags))
}

pub fn call(nr: u64, [a, b, c, d, e, f]: [u64; 6]) -> Option<i64> {
    if !store::is_ready() || !blob_names::are_names_still() {
        return None;
    }
    let result = get_handler(nr)(a, b, c, d, e, f);
    // A page of the program that is not there yet is given alone. The path is read first, and the answer is written last:
    // nothing has changed.
    (result != START_AGAIN_ALONE && result != EFAULT).then_some(result)
}
