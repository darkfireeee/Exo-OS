//! # syscall/fs_bridge/rights.rs — Rights, owner and dates of a file, as programs see them
//!
//! The values live in `exofs::syscall::attributes`, which keeps them on the disk.

use super::{caller_has_root_creds, is_pseudo_blob, remove_blob_exec_policy, LinuxTimespec, PSEUDO_MEMFD_TAG};
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::attributes::{self, Attributes, FileTime};
use crate::process::core::{pid::Pid, registry::PROCESS_REGISTRY};

/// Type bits of `st_mode`, without the rights.
const TYPE_AND_RIGHTS: u32 = 0o177_777;

/// User and group that the files of this process belong to.
pub fn caller_ids(pid: u32) -> (u32, u32) {
    PROCESS_REGISTRY.find_by_pid(Pid(pid)).map_or((0, 0), |pcb| {
        let creds = pcb.get_creds();
        (creds.euid, creds.egid)
    })
}

/// Gives its first attributes to a file just created by `pid`.
pub fn set_up_new_file(blob: BlobId, mode: u32, pid: u32) {
    let ((uid, gid), now) = (caller_ids(pid), FileTime::now());
    attributes::update(blob, |a| *a = Attributes { mode: mode & TYPE_AND_RIGHTS, uid, gid, accessed: now, modified: now });
}

pub fn upsert_mode(blob: BlobId, mode: u32) {
    attributes::update(blob, |a| a.mode = mode & TYPE_AND_RIGHTS);
}

/// Called at every write in a file.
pub fn note_write(blob: BlobId) {
    if !is_pseudo_blob(&blob, PSEUDO_MEMFD_TAG) {
        attributes::note_write(blob);
    }
}

/// Mode given to a file, `None` if it still has the default one.
pub fn stored_mode(blob: &BlobId) -> Option<u32> {
    attributes::get(blob).map(|a| a.mode).filter(|&mode| mode != 0)
}

pub fn set_owner(blob: BlobId, uid: u32, gid: u32) {
    // -1: do not change it.
    attributes::update(blob, |a| {
        a.uid = if uid == u32::MAX { a.uid } else { uid };
        a.gid = if gid == u32::MAX { a.gid } else { gid };
    });
}

pub fn upsert_times(blob: BlobId, accessed: Option<LinuxTimespec>, modified: Option<LinuxTimespec>) {
    let time = |t: LinuxTimespec| FileTime { seconds: t.tv_sec, nanoseconds: t.tv_nsec as u32 };
    attributes::update(blob, |a| {
        a.accessed = accessed.map_or(a.accessed, time);
        a.modified = modified.map_or(a.modified, time);
    });
}

pub fn stored_times(blob: &BlobId) -> (LinuxTimespec, LinuxTimespec) {
    let time = |t: FileTime| LinuxTimespec { tv_sec: t.seconds, tv_nsec: t.nanoseconds.into() };
    attributes::get(blob).map(|a| (time(a.accessed), time(a.modified))).unwrap_or_default()
}

/// Forgets everything about a file that is gone.
pub fn forget_rights(blob: &BlobId) {
    attributes::forget(blob);
    remove_blob_exec_policy(blob);
}

/// True if `pid` may use an existing file this way. Files of the system image have no rights of
/// their own: only their path protects them.
pub fn may_open(blob: &BlobId, read: bool, write: bool, pid: u32) -> bool {
    let Some(rights) = attributes::get(blob).filter(|a| a.mode != 0) else { return true };
    let (uid, gid) = caller_ids(pid);
    let wanted = if read { attributes::READ } else { 0 } | if write { attributes::WRITE } else { 0 };
    caller_has_root_creds(pid) || rights.permits(uid, gid, wanted)
}

/// True if `pid` may change the rights or the dates of a file: its owner, and `root`.
pub fn may_change_rights(blob: &BlobId, pid: u32) -> bool {
    caller_has_root_creds(pid) || attributes::get(blob).unwrap_or_default().uid == caller_ids(pid).0
}
