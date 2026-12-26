//! snapshot_mount.rs — SYS_EXOFS_SNAPSHOT_MOUNT (511)
//!
//! Mounts a snapshot as a read-only view of a blob. Opens an fd pointing
//! to the snapshot's frozen content.
//! RULE 9/10/RECUR-01/OOM-02/ARITH-02.

use super::object_fd::{open_flags, OBJECT_TABLE};
use super::snapshot_create::{
    check_snapshot_magic, snapshot_epoch_from_blob, snapshot_source_size_from_blob,
};
use super::validation::{
    exofs_err_to_errno, write_user_struct, CapabilityType, EFAULT,
};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

pub mod mount_flags {
    pub const READ_ONLY: u32 = 0x0001;
    pub const COPY_ON_USE: u32 = 0x0002;
    pub const VALIDATE: u32 = 0x0004;
    pub const VALID_MASK: u32 = READ_ONLY | COPY_ON_USE | VALIDATE;
}

// ─────────────────────────────────────────────────────────────────────────────
// Arguments and result
// ─────────────────────────────────────────────────────────────────────────────

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SnapshotMountArgs {
    pub flags: u32,
    pub _pad: u32,
    pub epoch_id: u64,
}

const _: () = assert!(core::mem::size_of::<SnapshotMountArgs>() == 16);

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SnapshotMountResult {
    pub fd: u32,
    pub _pad: u32,
    pub snapshot_id: [u8; 32],
    pub size_bytes: u64,
    pub epoch_id: u64,
    pub _reserved: [u8; 8],
}

const _: () = assert!(
    core::mem::size_of::<SnapshotMountResult>() == 64,
    "SnapshotMountResult ABI size changed — verifier syscall snapshot_mount"
);

// ─────────────────────────────────────────────────────────────────────────────
// Snapshot content extraction
// ─────────────────────────────────────────────────────────────────────────────
//
// Snapshot blob format: magic(4)+version(1)+flags(1)+pad(2)+epoch(8)+size(8)+name_len(2)+name+content

/// Returns the start offset of the content inside the snapshot blob.
fn content_offset(data: &[u8]) -> usize {
    if data.len() < 26 {
        return data.len();
    }
    let name_len = u16::from_le_bytes([data[24], data[25]]) as usize;
    26usize.saturating_add(name_len)
}

/// Extracts the snapshot content (the portion after the header).
/// OOM-02: try_reserve. RECUR-01: while.
fn extract_snapshot_content(snap_data: &[u8]) -> ExofsResult<Vec<u8>> {
    if !check_snapshot_magic(snap_data) {
        return Err(ExofsError::InvalidMagic);
    }
    let off = content_offset(snap_data);
    if off > snap_data.len() {
        return Err(ExofsError::CorruptedStructure);
    }
    let content = &snap_data[off..];
    let mut buf: Vec<u8> = Vec::new();
    buf.try_reserve(content.len())
        .map_err(|_| ExofsError::NoMemory)?;
    let mut i = 0usize;
    while i < content.len() {
        buf.push(content[i]);
        i = i.wrapping_add(1);
    }
    Ok(buf)
}

// ─────────────────────────────────────────────────────────────────────────────
// Main mount
// ─────────────────────────────────────────────────────────────────────────────

/// Mounts a snapshot identified by `snap_blob_id`.
/// - Validates the magic.
/// - Extracts the content (or creates a CoW blob).
/// - Opens a read-only fd (or RDWR if COPY_ON_USE).
fn mount_snapshot(
    snap_blob_id: BlobId,
    args: &SnapshotMountArgs,
) -> ExofsResult<SnapshotMountResult> {
    if args.flags & !mount_flags::VALID_MASK != 0 {
        return Err(ExofsError::InvalidArgument);
    }
    let snap_data = BLOB_CACHE
        .get(&snap_blob_id)
        .ok_or(ExofsError::BlobNotFound)?;
    if !check_snapshot_magic(&snap_data) {
        return Err(ExofsError::InvalidMagic);
    }

    let epoch = snapshot_epoch_from_blob(&snap_data)?;
    if args.epoch_id != 0 && epoch != args.epoch_id {
        return Err(ExofsError::NoValidEpoch);
    }

    let size_src = snapshot_source_size_from_blob(&snap_data)?;

    // Determine the target BlobId for the fd.
    let target_blob_id = if args.flags & mount_flags::COPY_ON_USE != 0 {
        // Clone the content into a new blob.
        let content = extract_snapshot_content(&snap_data)?;
        let cow_key = {
            let mut buf = [0u8; 34];
            let sb = snap_blob_id.as_bytes();
            let mut i = 0usize;
            while i < 32 {
                buf[i] = sb[i];
                i = i.wrapping_add(1);
            }
            buf[32] = 0xC0;
            buf[33] = 0xEF;
            BlobId::from_bytes_blake3(&buf)
        };
        BLOB_CACHE.insert(cow_key, content.to_vec())?;
        cow_key
    } else {
        snap_blob_id
    };
    drop(snap_data);

    let fd_flags = if args.flags & mount_flags::READ_ONLY != 0 {
        open_flags::O_RDONLY
    } else {
        open_flags::O_RDWR
    };

    let fd = OBJECT_TABLE.open(target_blob_id, fd_flags, size_src, epoch, 0)?;

    Ok(SnapshotMountResult {
        fd,
        _pad: 0,
        snapshot_id: *snap_blob_id.as_bytes(),
        size_bytes: size_src,
        epoch_id: epoch,
        _reserved: [0u8; 8],
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Handler SYS_EXOFS_SNAPSHOT_MOUNT (511)
// ─────────────────────────────────────────────────────────────────────────────

/// `exofs_snapshot_mount(snap_blob_id_ptr, out_ptr, args_ptr, _, _, _) -> fd or errno`
pub fn sys_exofs_snapshot_mount(
    snap_id_ptr: u64,
    out_ptr: u64,
    args_ptr: u64,
    _a4: u64,
    _a5: u64,
    cap_rights: u64,
) -> i64 {
    if snap_id_ptr == 0 {
        return EFAULT;
    }

    // Read snapshot_id[32] from userspace.
    let mut raw_id = [0u8; 32];
    // SAFETY: copy_from_user validates USER_ADDR_MAX, null pointer, and overflow.
    unsafe {
        if let Err(e) = super::validation::copy_from_user(
            raw_id.as_mut_ptr(),
            snap_id_ptr as *const u8,
            32,
        ) {
            return super::validation::exofs_err_to_errno(e);
        }
    }
    let snap_blob_id = BlobId(raw_id);

    let args = if args_ptr != 0 {
        // SAFETY: security invariant verified by the calling function's preconditions.
        match unsafe { super::validation::copy_struct_from_user::<SnapshotMountArgs>(args_ptr) } {
            Ok(a) => a,
            Err(_) => return EFAULT,
        }
    } else {
        SnapshotMountArgs {
            flags: mount_flags::READ_ONLY,
            _pad: 0,
            epoch_id: 0,
        }
    };

    // FIX-SEC-T0.4: global op -> SNAPSHOT_MOUNT cap on the FS root object.
    let _ = cap_rights;
    if let Err(e) = super::captable::check_root(CapabilityType::ExoFsSnapshotMount) {
        return e;
    }

    let result = match mount_snapshot(snap_blob_id, &args) {
        Ok(r) => r,
        Err(e) => return exofs_err_to_errno(e),
    };

    let access = if args.flags & mount_flags::READ_ONLY != 0 { open_flags::O_RDONLY } else { open_flags::O_RDWR };
    let result = match super::validation::give_to_caller(result.fd, access) {
        Ok(fd) => SnapshotMountResult { fd, ..result },
        Err(e) => return e,
    };
    if out_ptr != 0 {
        if let Err(e) = write_user_struct(out_ptr, &result) {
            return e;
        }
    }
    result.fd as i64
}

// ─────────────────────────────────────────────────────────────────────────────
// Public helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Verifies that a BlobId is a valid snapshot.
#[cfg(test)]
pub fn is_valid_snapshot(snap_id: BlobId) -> bool {
    BLOB_CACHE
        .get(&snap_id)
        .map(|d| check_snapshot_magic(&d))
        .unwrap_or(false)
}

/// Extracts a snapshot's epoch from the cache.
#[cfg(test)]
pub fn snapshot_epoch(snap_id: BlobId) -> Option<u64> {
    let data = BLOB_CACHE.get(&snap_id)?;
    snapshot_epoch_from_blob(&data).ok()
}

/// Unmounts a snapshot fd (closes the fd).
#[cfg(test)]
pub fn unmount_snapshot(fd: u32) {
    OBJECT_TABLE.close(fd);
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::super::snapshot_create::{create_snapshot, snap_flags};
    use super::*;

    fn make_snap(path: &[u8], epoch: u64) -> BlobId {
        let src_id = BlobId::from_bytes_blake3(path);
        BLOB_CACHE
            .insert(src_id, b"snapshot source data".to_vec())
            .test_unwrap();
        let r = create_snapshot(src_id, epoch, snap_flags::READ_ONLY, b"").test_unwrap();
        BlobId(r.snapshot_id)
    }

    #[test]
    fn test_mount_basic() {
        let sid = make_snap(b"/mount/basic", 3);
        let args = SnapshotMountArgs {
            flags: mount_flags::READ_ONLY,
            _pad: 0,
            epoch_id: 0,
        };
        let r = mount_snapshot(sid, &args).test_unwrap();
        assert!(r.fd >= 4);
        assert_eq!(r.epoch_id, 3);
        OBJECT_TABLE.close(r.fd);
    }

    #[test]
    fn test_mount_cow() {
        let sid = make_snap(b"/mount/cow", 5);
        let args = SnapshotMountArgs {
            flags: mount_flags::COPY_ON_USE,
            _pad: 0,
            epoch_id: 0,
        };
        let r = mount_snapshot(sid, &args).test_unwrap();
        assert!(r.fd >= 4);
        OBJECT_TABLE.close(r.fd);
    }

    #[test]
    fn test_mount_wrong_epoch() {
        let sid = make_snap(b"/mount/ep", 10);
        let args = SnapshotMountArgs {
            flags: 0,
            _pad: 0,
            epoch_id: 99,
        };
        assert!(mount_snapshot(sid, &args).is_err());
    }

    #[test]
    fn test_mount_missing() {
        let id = BlobId::from_bytes_blake3(b"/mount/miss");
        let args = SnapshotMountArgs {
            flags: 0,
            _pad: 0,
            epoch_id: 0,
        };
        assert!(mount_snapshot(id, &args).is_err());
    }

    #[test]
    fn test_is_valid_snapshot_true() {
        let sid = make_snap(b"/mount/valid", 1);
        assert!(is_valid_snapshot(sid));
    }

    #[test]
    fn test_is_valid_snapshot_false() {
        let id = BlobId::from_bytes_blake3(b"/mount/invalid");
        BLOB_CACHE.insert(id, b"no magic".to_vec()).test_unwrap();
        assert!(!is_valid_snapshot(id));
    }

    #[test]
    fn test_snapshot_epoch_ok() {
        let sid = make_snap(b"/mount/epoch", 42);
        assert_eq!(snapshot_epoch(sid), Some(42));
    }

    #[test]
    fn test_snapshot_epoch_none() {
        let id = BlobId::from_bytes_blake3(b"/mount/ep/none");
        assert_eq!(snapshot_epoch(id), None);
    }

    #[test]
    fn test_unmount() {
        let sid = make_snap(b"/mount/unmount", 0);
        let args = SnapshotMountArgs {
            flags: 0,
            _pad: 0,
            epoch_id: 0,
        };
        let r = mount_snapshot(sid, &args).test_unwrap();
        unmount_snapshot(r.fd); // must not panic
    }

    #[test]
    fn test_sys_null_snap_id() {
        assert_eq!(sys_exofs_snapshot_mount(0, 0, 0, 0, 0, 0), EFAULT);
    }

    #[test]
    fn test_result_size() {
        assert_eq!(core::mem::size_of::<SnapshotMountResult>(), 64);
    }

    #[test]
    fn test_args_size() {
        assert_eq!(core::mem::size_of::<SnapshotMountArgs>(), 16);
    }

    #[test]
    fn test_invalid_flags() {
        let sid = make_snap(b"/mount/flag", 0);
        let args = SnapshotMountArgs {
            flags: 0xDEAD,
            _pad: 0,
            epoch_id: 0,
        };
        assert!(mount_snapshot(sid, &args).is_err());
    }

    #[test]
    fn test_content_offset_minimal() {
        let data = [0u8; 26];
        assert_eq!(content_offset(&data), 26);
    }

    #[test]
    fn test_extract_content_bad_magic() {
        assert!(extract_snapshot_content(&[0u8; 28]).is_err());
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Advanced management: active mounts table
// ─────────────────────────────────────────────────────────────────────────────

/// Mount table entry.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct MountEntry {
    pub fd: u32,
    pub _pad: u32,
    pub snapshot_id: [u8; 32],
    pub epoch_id: u64,
    pub flags: u32,
    pub _pad2: u32,
    pub _reserved: [u8; 8],
}

const _: () = assert!(
    core::mem::size_of::<MountEntry>() == 64,
    "MountEntry ABI size changed — verifier table de montage snapshot"
);

#[cfg(test)]
mod advanced_tests {
    use super::super::snapshot_create::{create_snapshot, snap_flags};
    use super::*;

    fn make_snap(path: &[u8], epoch: u64) -> BlobId {
        let src_id = BlobId::from_bytes_blake3(path);
        BLOB_CACHE
            .insert(src_id, b"body data".to_vec())
            .test_unwrap();
        let r = create_snapshot(src_id, epoch, snap_flags::READ_ONLY, b"").test_unwrap();
        BlobId(r.snapshot_id)
    }

    #[test]
    fn test_mount_entry_size() {
        assert_eq!(core::mem::size_of::<MountEntry>(), 64);
    }

    #[test]
    fn test_snapshot_mount_kernel_id_ptr_rejected() {
        let ret = sys_exofs_snapshot_mount(0xFFFF_8000_0000_1000, 0, 0, 0, 0, 0);
        assert_eq!(ret, crate::fs::exofs::syscall::validation::EINVAL);
    }
}
