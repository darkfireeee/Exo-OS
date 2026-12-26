//! # syscall/fs_bridge/rights.rs — Rights, owner and dates of a file, as programs see them
//!
//! The values live in `exofs::syscall::attributes`, which keeps them on the disk. Whoever may do what is only decided
//! here, for the POSIX calls and for those of ExoFS.

use super::path_ops::{check_fs_mutation_access, path_entry, split_parent_and_leaf};
use super::{caller_has_root_creds, is_pseudo_blob, remove_blob_exec_policy, FsBridgeError, LinuxTimespec, PSEUDO_MEMFD_TAG};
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

/// Refuses to open an existing file this way to those who may not.
pub fn check_open(blob: &BlobId, read: bool, write: bool, pid: u32) -> Result<(), FsBridgeError> {
    if may_open(blob, read, write, pid) { Ok(()) } else { Err(refuse(pid)) }
}

/// True if `pid` may use an existing file this way. Files of the system image have no rights of
/// their own: only their path protects them.
pub fn may_open(blob: &BlobId, read: bool, write: bool, pid: u32) -> bool {
    let Some(rights) = attributes::get(blob).filter(|a| a.mode != 0) else { return true };
    let (uid, gid) = caller_ids(pid);
    let wanted = if read { attributes::READ } else { 0 } | if write { attributes::WRITE } else { 0 };
    caller_has_root_creds(pid) || rights.permits(uid, gid, wanted)
}

/// Says no, and tells `exo_shield`: a program that goes from refusal to refusal is looking for something.
fn refuse(pid: u32) -> FsBridgeError {
    use crate::security::shield_feed::{file_refusal, file_refused, severity};
    file_refused(pid, file_refusal::PRIVATE, severity::LOW);
    FsBridgeError::PermDenied
}

/// Goes along a path for a program: only through the directories that it may enter.
pub struct Walker(u32, Option<(u32, u32)>);

impl Walker {
    pub fn new(pid: u32) -> Self {
        Self(pid, (!caller_has_root_creds(pid)).then(|| caller_ids(pid)))
    }

    /// To be asked before a name is looked up in `directory`.
    pub fn enter(&self, directory: &BlobId) -> Result<(), FsBridgeError> {
        let Some((uid, gid)) = self.1 else { return Ok(()) };
        match attributes::get(directory).filter(|a| a.mode != 0) {
            Some(rights) if !rights.permits(uid, gid, attributes::ENTER) => Err(refuse(self.0)),
            _ => Ok(()),
        }
    }
}

/// Refuses a change of the name `path` (normalized, without symbolic links) to those who may not change the list of
/// its directory. `removed`: the file or directory that loses this name.
///
/// A directory of the system image has no rights of its own. Outside of the protected paths, everybody adds names
/// there, and only removes those of their own files, as in `/tmp`.
pub fn check_name_change(path: &[u8], removed: Option<&BlobId>, pid: u32) -> Result<(), FsBridgeError> {
    check_fs_mutation_access(path, pid)?;
    if caller_has_root_creds(pid) {
        return Ok(());
    }
    let (uid, gid) = caller_ids(pid);
    let (parent, _) = split_parent_and_leaf(path)?;
    let (directory, _) = path_entry(&parent)?;
    let rights = attributes::get(&directory).filter(|a| a.mode != 0);
    let is_open = rights.is_none_or(|a| a.permits(uid, gid, attributes::WRITE | attributes::ENTER));
    let is_shared = rights.is_none_or(|a| a.mode & attributes::STICKY != 0 && a.uid != uid);
    let is_theirs = |blob: &BlobId| attributes::get(blob).unwrap_or_default().uid == uid;
    if is_open && (!is_shared || removed.is_none_or(is_theirs)) { Ok(()) } else { Err(refuse(pid)) }
}

/// Refuses a change of the content of the file `path` (normalized, without symbolic links).
pub fn check_content_change(path: &[u8], blob: &BlobId, pid: u32) -> Result<(), FsBridgeError> {
    check_fs_mutation_access(path, pid)?;
    check_open(blob, false, true, pid)
}

/// True if `pid` may change the rights or the dates of a file: its owner, and `root`.
pub fn may_change_rights(blob: &BlobId, pid: u32) -> bool {
    caller_has_root_creds(pid) || attributes::get(blob).unwrap_or_default().uid == caller_ids(pid).0
}
