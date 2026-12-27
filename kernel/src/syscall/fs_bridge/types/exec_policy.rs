//! Which contents may be run: those of the system, and those that nobody has written since.

use alloc::vec::Vec;
use core::mem::size_of;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

use crate::security::capability::files;
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError, ObjectId};
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::ipc::core::types::IpcError;
use crate::syscall::validation::{copy_from_user, read_user_typed};


/// S2: Per-blob execution trust & mount policy metadata for `mmap(PROT_EXEC)`.
pub const BLOB_EXEC_TRUSTED_SYSTEM: u8 = 1 << 0;
pub const BLOB_EXEC_NOEXEC_MOUNT: u8 = 1 << 1;
pub const BLOB_EXEC_WRITTEN_RUNTIME: u8 = 1 << 2;

#[derive(Clone, Copy)]
pub struct BlobExecPolicyRecord {
    pub blob_id: BlobId,
    pub flags: u8,
}

pub static BLOB_EXEC_POLICY: Mutex<Vec<BlobExecPolicyRecord>> = Mutex::new(Vec::new());

pub fn is_noexec_mount_path(path: &[u8]) -> bool {
    path == b"/tmp"
        || path.starts_with(b"/tmp/")
        || path == b"/var/tmp"
        || path.starts_with(b"/var/tmp/")
        || path == b"/mnt/usb"
        || path.starts_with(b"/mnt/usb/")
        || path == b"/mnt"
        || path.starts_with(b"/mnt/")
}

/// Records that the content of a file comes from a running program, not from the system
/// image: it is no longer trusted as a system program.
pub fn note_written_file(path: &[u8], blob_id: BlobId) {
    let mut bits = BLOB_EXEC_WRITTEN_RUNTIME;
    if is_noexec_mount_path(path) {
        bits |= BLOB_EXEC_NOEXEC_MOUNT;
    }
    update_blob_exec_policy(blob_id, bits, BLOB_EXEC_TRUSTED_SYSTEM);
}

pub fn is_trusted_system_exec_path(path: &[u8]) -> bool {
    path.starts_with(b"/bin/")
        || path.starts_with(b"/sbin/")
        || path.starts_with(b"/lib/")
        || path.starts_with(b"/usr/lib/")
        || path.starts_with(b"/usr/bin/")
}

pub fn update_blob_exec_policy(blob_id: BlobId, set_bits: u8, clear_bits: u8) {
    let mut table = BLOB_EXEC_POLICY.lock();
    if let Some(rec) = table.iter_mut().find(|r| r.blob_id == blob_id) {
        rec.flags = (rec.flags | set_bits) & !clear_bits;
        return;
    }
    if table.try_reserve(1).is_ok() {
        table.push(BlobExecPolicyRecord {
            blob_id,
            flags: set_bits & !clear_bits,
        });
    }
}

pub fn blob_exec_policy_flags(blob_id: &BlobId) -> u8 {
    BLOB_EXEC_POLICY
        .lock()
        .iter()
        .find(|r| r.blob_id == *blob_id)
        .map(|r| r.flags)
        .unwrap_or(0)
}

pub fn remove_blob_exec_policy(blob_id: &BlobId) {
    let mut table = BLOB_EXEC_POLICY.lock();
    if let Some(pos) = table.iter().position(|r| r.blob_id == *blob_id) {
        table.swap_remove(pos);
    }
}
