//! readdir.rs — SYS_EXOFS_READDIR (520)
//!
//! **FIX BUG-02** — ExoFS getdents64.
//!
//! ## Problem (BUG-02)
//! SYS_EXOFS_READDIR was missing from the 500-518 list.
//! Without this syscall, `ls`, `find`, `opendir()` are impossible.
//!
//! ## Solution
//! SYS_EXOFS_READDIR (520) lists the contents of an ExoFS directory via an fd.
//! Returns entries in `linux_dirent64` format for POSIX compatibility.
//!
//! RULE 9  : copy_from_user() for EVERY incoming userspace pointer.
//! RULE 10 : output buffer allocated on the heap.
//! SYS-01  : Validate buf_ptr before write_user_buf.
//! RECUR-01: while, no for.

use super::object_fd::OBJECT_TABLE;
use super::validation::{
    exofs_err_to_errno, kernel_struct_to_bytes, validate_fd, validate_user_ptr, write_user_buf,
    EINVAL, EXOFS_LIST_MAX, EXOFS_NAME_MAX,
};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::types::{object_id_from_blob_id, BlobId};
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::path::path_index::PathIndex;
use crate::syscall::fs_bridge::{dirent_type_from_kind, PATH_INDEX_KIND_SYMLINK};
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Output structs (linux_dirent64 — POSIX compatible)
// ─────────────────────────────────────────────────────────────────────────────

/// Directory entry in linux_dirent64 format.
///
/// `#[repr(C)]` guarantees the stable binary layout expected by glibc/musl.
/// The name is variable-length: it immediately follows this struct in memory.
#[repr(C, packed)]
#[derive(Copy, Clone)]
pub struct LinuxDirent64 {
    /// Inode number (ObjectId truncated to 64 bits for POSIX compat).
    pub d_ino: u64,
    /// Offset to the next entry (or 0 for the last one).
    pub d_off: i64,
    /// Size of this entry (header + name + padding).
    pub d_reclen: u16,
    /// File type: DT_REG=8, DT_DIR=4, DT_LNK=10, DT_UNKNOWN=0.
    pub d_type: u8,
    // The name immediately follows (null-terminated, variable length).
}

pub const HEADER_SIZE: usize = core::mem::size_of::<LinuxDirent64>();
const _: () = assert!(HEADER_SIZE == 19);

// d_type types (linux compatible)
pub const DT_UNKNOWN: u8 = 0;
pub const DT_FIFO: u8 = 1;
pub const DT_CHR: u8 = 2;
pub const DT_DIR: u8 = 4;
pub const DT_BLK: u8 = 6;
pub const DT_REG: u8 = 8;
pub const DT_LNK: u8 = 10;
pub const DT_SOCK: u8 = 12;

// ─────────────────────────────────────────────────────────────────────────────
// Result of an entry listed by the ExoFS backend
// ─────────────────────────────────────────────────────────────────────────────

/// Directory entry returned by the ExoFS core layer.
#[derive(Clone)]
pub struct ExofsDirEntry {
    /// ObjectId (32 bytes) truncated for ino.
    pub ino: u64,
    /// Object type (file, directory, link).
    pub kind: u8,
    /// Entry name (UTF-8, without trailing null here).
    pub name_vec: Vec<u8>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Internal readdir logic
// ─────────────────────────────────────────────────────────────────────────────

/// Lists entries of an ExoFS directory via its fd.
///
/// Loads the blob from cache, decodes it as a PathIndex, then returns
/// up to `max_entries` entries converted to ExofsDirEntry.
fn list_dir_entries(fd: u32, max_entries: usize) -> ExofsResult<Vec<ExofsDirEntry>> {
    // Retrieve the directory's BlobId from the fd table
    let blob_id = OBJECT_TABLE.blob_id_of(fd)?;
    let data = load_directory_blob(&blob_id)?;
    // Deserialize as PathIndex
    let idx = PathIndex::from_bytes(&data).map_err(|_| ExofsError::CorruptedStructure)?;
    let all_entries = idx.entries();
    let count = all_entries.len().min(max_entries);
    let mut result = Vec::new();
    result
        .try_reserve(count)
        .map_err(|_| ExofsError::NoMemory)?;
    // RECUR-01: while
    let mut i = 0usize;
    while i < count {
        let e = &all_entries[i];
        let name_bytes = e.name_bytes();
        let mut name_vec = Vec::new();
        name_vec
            .try_reserve(name_bytes.len())
            .map_err(|_| ExofsError::NoMemory)?;
        let mut j = 0usize;
        while j < name_bytes.len() {
            name_vec.push(name_bytes[j]);
            j = j.saturating_add(1);
        }
        // Truncate the ObjectId (32 bytes) to u64 for d_ino.
        let mut ino_bytes = [0u8; 8];
        ino_bytes.copy_from_slice(&e.oid.0[..8]);
        let ino = u64::from_le_bytes(ino_bytes);
        result.push(ExofsDirEntry {
            ino,
            kind: e.kind,
            name_vec,
        });
        i = i.saturating_add(1);
    }
    Ok(result)
}

fn load_directory_blob(blob_id: &BlobId) -> ExofsResult<Vec<u8>> {
    if let Some(data) = super::blob_load::content(blob_id)? {
        return Ok(data.to_vec());
    }
    if OBJECT_TABLE.entry_for_blob(blob_id).is_some() {
        let idx = PathIndex::new(object_id_from_blob_id(blob_id));
        let data = idx.serialize()?;
        BLOB_CACHE.insert_if_absent(*blob_id, data, true, || true)?;
        return super::blob_load::content(blob_id)?
            .map(|data| data.to_vec())
            .ok_or(ExofsError::ObjectNotFound);
    }
    Err(ExofsError::ObjectNotFound)
}

// ─────────────────────────────────────────────────────────────────────────────
// Serialization to linux_dirent64
// ─────────────────────────────────────────────────────────────────────────────

/// `d_type` of an entry. Old lists may hold a `d_type` already, whose values start above
/// the kinds: it is given back as it is.
fn dirent_type(kind: u8) -> u8 {
    if kind <= PATH_INDEX_KIND_SYMLINK {
        dirent_type_from_kind(kind)
    } else {
        kind
    }
}

/// Serializes ExoFS entries into linux_dirent64 format in a Vec<u8>.
///
/// RECUR-01: while, no for.
fn serialize_dirents(entries: &[ExofsDirEntry], buf_len: usize) -> ExofsResult<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve(buf_len.min(EXOFS_LIST_MAX))
        .map_err(|_| ExofsError::NoMemory)?;
    let mut i = 0usize;
    while i < entries.len() {
        let entry = &entries[i];
        let name_len = entry.name_vec.len().min(EXOFS_NAME_MAX);
        // reclen = header + name + null byte, 8-byte aligned
        let raw_size = HEADER_SIZE.saturating_add(name_len).saturating_add(1);
        let reclen = (raw_size.saturating_add(7)) & !7usize;
        if out.len().saturating_add(reclen) > buf_len {
            break;
        }
        // Write header
        let hdr = LinuxDirent64 {
            d_ino: entry.ino,
            d_off: (i.saturating_add(1)) as i64,
            d_reclen: reclen as u16,
            d_type: dirent_type(entry.kind),
        };
        let hdr_bytes = kernel_struct_to_bytes::<_, HEADER_SIZE>(&hdr);
        out.try_reserve(reclen).map_err(|_| ExofsError::NoMemory)?;
        let mut j = 0usize;
        while j < HEADER_SIZE {
            out.push(hdr_bytes[j]);
            j = j.saturating_add(1);
        }
        // Write name
        let mut k = 0usize;
        while k < name_len {
            out.push(entry.name_vec[k]);
            k = k.saturating_add(1);
        }
        // Null byte
        out.push(0u8);
        // Padding for alignment
        let padding = reclen
            .saturating_sub(HEADER_SIZE)
            .saturating_sub(name_len)
            .saturating_sub(1);
        let mut p = 0usize;
        while p < padding {
            out.push(0u8);
            p = p.saturating_add(1);
        }
        i = i.saturating_add(1);
    }
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// Handler syscall (SYS_EXOFS_READDIR = 520)
// ─────────────────────────────────────────────────────────────────────────────

/// Handler for SYS_EXOFS_READDIR (520).
///
/// Signature: `(fd: u64, buf_ptr: u64, buf_len: u64) -> filled bytes or errno`
///
/// Used by `sys_getdents64()` in handlers/fs_posix.rs.
///
/// SYS-01: buf_ptr validated before copy_to_user.
/// SYS-05: buf_len=0 -> EINVAL, buf_len>EXOFS_LIST_MAX -> truncated.
pub fn sys_exofs_readdir(
    fd: u64,
    buf_ptr: u64,
    buf_len: u64,
    _a4: u64,
    _a5: u64,
    cap_rights: u64,
) -> i64 {
    // SYS-05: validate length BEFORE any operation
    if buf_len == 0 {
        return EINVAL;
    }
    // SYS-01: validate the destination pointer
    if let Err(e) = validate_user_ptr(buf_ptr, core::mem::align_of::<LinuxDirent64>()) {
        return e;
    }
    // Validate fd
    let fd32 = match validate_fd(fd) {
        Ok(f) => f,
        Err(e) => return e,
    };

    // FIX-SEC-T0.4: fake conditional verify_cap removed (bypassable with cap_rights=0);
    // directory listing, gated in TIER 1 (default-deny policy).
    let _ = cap_rights;

    // Compute max number of entries (bounded by EXOFS_LIST_MAX)
    let buf_limit = (buf_len as usize).min(EXOFS_LIST_MAX);
    let max_entries = buf_limit / (HEADER_SIZE.saturating_add(2)); // minimum estimate
    let max_entries = if max_entries == 0 { 1 } else { max_entries };
    // List directory entries
    let entries = match list_dir_entries(fd32, max_entries) {
        Ok(e) => e,
        Err(e) => return exofs_err_to_errno(e),
    };
    if entries.is_empty() {
        return 0;
    }
    // Serialize in linux_dirent64 format
    let serialized = match serialize_dirents(&entries, buf_limit) {
        Ok(s) => s,
        Err(e) => return exofs_err_to_errno(e),
    };
    let bytes_written = serialized.len();
    if bytes_written == 0 {
        return 0;
    }
    // SYS-01: copy_to_user (write_user_buf validates buf_ptr internally)
    match write_user_buf(buf_ptr, &serialized) {
        Ok(_) => bytes_written as i64,
        Err(e) => e,
    }
}
