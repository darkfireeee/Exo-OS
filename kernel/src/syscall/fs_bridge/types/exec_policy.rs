//! Which contents may be run: those of the system, and those that nobody has written since.

use alloc::collections::BTreeMap;
use spin::Mutex;

use crate::fs::exofs::core::BlobId;

/// S2: Per-blob execution trust & mount policy metadata for `mmap(PROT_EXEC)`.
pub const BLOB_EXEC_TRUSTED_SYSTEM: u8 = 1 << 0;
pub const BLOB_EXEC_NOEXEC_MOUNT: u8 = 1 << 1;
pub const BLOB_EXEC_WRITTEN_RUNTIME: u8 = 1 << 2;

pub static BLOB_EXEC_POLICY: Mutex<BTreeMap<BlobId, u8>> = Mutex::new(BTreeMap::new());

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
    let flags = table.entry(blob_id).or_insert(0);
    *flags = (*flags | set_bits) & !clear_bits;
}

pub fn blob_exec_policy_flags(blob_id: &BlobId) -> u8 {
    BLOB_EXEC_POLICY.lock().get(blob_id).copied().unwrap_or(0)
}

pub fn remove_blob_exec_policy(blob_id: &BlobId) {
    BLOB_EXEC_POLICY.lock().remove(blob_id);
}
