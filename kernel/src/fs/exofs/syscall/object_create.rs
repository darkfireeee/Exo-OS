//! object_create.rs — SYS_EXOFS_OBJECT_CREATE (504) — ExoFS object creation.
//!
//! RULE 9/10/RECUR-01/OOM-02/ARITH-02.

use super::named_path;
use super::object_fd::{OBJECT_LIFECYCLE_LOCK, OBJECT_TABLE};
use super::validation::{exofs_err_to_errno, read_user_path_heap, write_user_struct, EFAULT};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::types::{object_id_from_blob_id, BlobId};
use crate::fs::exofs::core::{ExofsError, ExofsResult, ObjectId};
use crate::fs::exofs::path::path_component::validate_component;
use crate::fs::exofs::path::path_index::PathIndex;
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Object types
// ─────────────────────────────────────────────────────────────────────────────

/// Category of the object to create.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectKind {
    File = 0,
    Directory = 1,
    Symlink = 2,
    Snapshot = 3,
}

impl ObjectKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::File),
            1 => Some(Self::Directory),
            2 => Some(Self::Symlink),
            3 => Some(Self::Snapshot),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Directory => "directory",
            Self::Symlink => "symlink",
            Self::Snapshot => "snapshot",
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Extended arguments
// ─────────────────────────────────────────────────────────────────────────────

/// Extended arguments for SYS_EXOFS_OBJECT_CREATE.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CreateArgs {
    pub flags: u32,
    pub mode: u32,
    pub kind: u8,
    pub _pad: [u8; 7],
    pub epoch_id: u64,
    pub owner_uid: u64,
    pub initial_size: u64,
}

const _: () = assert!(core::mem::size_of::<CreateArgs>() == 40);

impl CreateArgs {
    fn defaults() -> Self {
        Self {
            flags: super::object_fd::open_flags::O_RDWR | super::object_fd::open_flags::O_CREAT,
            mode: 0o644,
            kind: 0,
            _pad: [0u8; 7],
            epoch_id: 0,
            owner_uid: 0,
            initial_size: 0,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Creation result
// ─────────────────────────────────────────────────────────────────────────────

/// Result of an object creation.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CreateResult {
    pub fd: u32,
    pub _pad: u32,
    pub blob_id: [u8; 32],
    pub object_id: [u8; 32],
    pub epoch_id: u64,
    pub _reserved: [u8; 8],
}

const _: () = assert!(
    core::mem::size_of::<CreateResult>() == 88,
    "CreateResult ABI size changed — verifier syscall object_create"
);

// ─────────────────────────────────────────────────────────────────────────────
// Creation logic
// ─────────────────────────────────────────────────────────────────────────────

/// Creates a new ExoFS object identified by its path.
///
/// If the object already exists AND O_EXCL is set -> ObjectAlreadyExists.
/// OOM-02: try_reserve for the initial buffer.
fn create_object(
    path_bytes: &[u8],
    path_len: usize,
    args: &CreateArgs,
) -> ExofsResult<CreateResult> {
    let _names = super::blob_names::lock_names();
    let _lifecycle = OBJECT_LIFECYCLE_LOCK.lock();
    if args.flags & !0x07FF != 0 {
        return Err(ExofsError::InvalidArgument);
    }
    let kind = ObjectKind::from_u8(args.kind).ok_or(ExofsError::InvalidArgument)?;
    if args.initial_size > super::object_write::WRITE_MAX_BYTES as u64 {
        return Err(ExofsError::NoSpace);
    }
    if named_path::tree_available() {
        let blob_id = create_named(&path_bytes[..path_len], kind, args)?;
        return open_created(blob_id, args);
    }

    // Derive the BlobId from the path.
    let blob_id = BlobId::from_bytes_blake3(&path_bytes[..path_len]);

    // An object already on disk is not a new one, even if it is not cached.
    super::blob_load::load_into_cache(&blob_id)?;

    // Propagate creation into the parent directory so readdir can list
    // children. Directories themselves also receive their own empty
    // PathIndex below.
    list_in_parent(&path_bytes[..path_len], kind, blob_id)?;

    // Check exclusivity if O_EXCL.
    if args.flags & super::object_fd::open_flags::O_EXCL != 0 {
        if BLOB_CACHE.contains(&blob_id) {
            return Err(ExofsError::ObjectAlreadyExists);
        }
    }

    // O_TRUNC: empty existing content.
    if args.flags & super::object_fd::open_flags::O_TRUNC != 0 {
        if kind == ObjectKind::Directory {
            let dir_index = PathIndex::new(ObjectId([0u8; 32]));
            let bytes = dir_index.serialize()?;
            BLOB_CACHE.insert(blob_id, bytes)?;
            BLOB_CACHE.mark_dirty(&blob_id).ok();
        } else {
            let empty: [u8; 0] = [];
            let _ = BLOB_CACHE.insert(blob_id, empty.to_vec());
            BLOB_CACHE.mark_dirty(&blob_id).ok();
        }
    } else if !BLOB_CACHE.contains(&blob_id) {
        // Create an initial payload only if it does not exist.
        if kind == ObjectKind::Directory {
            let dir_index = PathIndex::new(ObjectId([0u8; 32]));
            let bytes = dir_index.serialize()?;
            BLOB_CACHE.insert(blob_id, bytes)?;
        } else if args.initial_size > 0 {
            let sz = args.initial_size as usize;
            let mut buf: Vec<u8> = Vec::new();
            buf.try_reserve(sz).map_err(|_| ExofsError::NoMemory)?;
            buf.resize(sz, 0u8);
            BLOB_CACHE.insert(blob_id, buf.to_vec())?;
        } else {
            let empty: [u8; 0] = [];
            BLOB_CACHE.insert(blob_id, empty.to_vec())?;
        }
        BLOB_CACHE.mark_dirty(&blob_id).ok();
    }

    open_created(blob_id, args)
}

/// Creates the object in the tree of names, or finds the existing one.
fn create_named(path: &[u8], kind: ObjectKind, args: &CreateArgs) -> ExofsResult<BlobId> {
    use super::object_fd::open_flags::{O_EXCL, O_TRUNC};
    let Some(blob_id) = named_path::find(path)? else {
        return named_path::create(path, kind, args.initial_size as usize, 0);
    };
    if args.flags & O_EXCL != 0 {
        return Err(ExofsError::ObjectAlreadyExists);
    }
    let directory = named_path::is_directory(&blob_id);
    if directory != (kind == ObjectKind::Directory) {
        return Err(ExofsError::WrongObjectKind);
    }
    // The list of a directory is never emptied: its files would be lost.
    if directory {
        return Ok(blob_id);
    }
    named_path::check_may_open(path, &blob_id, true, true)?;
    let truncate = args.flags & O_TRUNC != 0;
    let blob_id = named_path::open_for_change(path, !truncate)?;
    if truncate {
        super::object_write::truncate_blob(blob_id, 0)?;
    }
    Ok(blob_id)
}

fn open_created(blob_id: BlobId, args: &CreateArgs) -> ExofsResult<CreateResult> {
    let size = match BLOB_CACHE.len(&blob_id) {
        Some(len) => len as u64,
        None => super::object_store::persisted_size(&blob_id)?.unwrap_or(0),
    };
    let fd = OBJECT_TABLE.open(
        blob_id,
        args.flags & 0x0003,
        size,
        args.epoch_id,
        // The program that asks: it does not open for somebody else.
        0,
    )?;

    let object_id = object_id_from_blob_id(&blob_id);

    Ok(CreateResult {
        fd,
        _pad: 0,
        blob_id: *blob_id.as_bytes(),
        object_id: object_id.0,
        epoch_id: args.epoch_id,
        _reserved: [0u8; 8],
    })
}

/// List of the directory `blob_id`, from the cache or the disk; an empty one if the
/// directory does not exist yet. An unreadable list is an error: starting from an empty
/// one would erase every name it holds.
pub(super) fn existing_or_new_list(blob_id: &BlobId, oid: ObjectId) -> ExofsResult<PathIndex> {
    match super::blob_load::content(blob_id)? {
        Some(bytes) => PathIndex::from_bytes(&bytes),
        None => Ok(PathIndex::new(oid)),
    }
}

/// Adds an object to the list kept under the key of its parent path, unless the name is
/// already there. Only used when there is no tree of names.
pub(super) fn list_in_parent(path: &[u8], kind: ObjectKind, blob_id: BlobId) -> ExofsResult<()> {
    let slash = match path.iter().rposition(|&b| b == b'/') {
        Some(slash) if slash > 0 => slash,
        _ => return Ok(()),
    };
    let name = &path[slash + 1..];
    if name.is_empty() {
        return Ok(());
    }
    let parent_blob = BlobId::from_bytes_blake3(&path[..slash]);
    let mut index = existing_or_new_list(&parent_blob, object_id_from_blob_id(&parent_blob))?;
    let comp = validate_component(name).map_err(|_| ExofsError::InvalidPathComponent)?;
    if index.lookup(&comp).is_some() {
        return Ok(());
    }
    // Entries hold the identifier of the blob itself, as the POSIX layer expects.
    index.insert(&comp, ObjectId(blob_id.0), named_path::entry_kind(kind))?;
    BLOB_CACHE.insert_dirty(parent_blob, index.serialize()?)
}

// ─────────────────────────────────────────────────────────────────────────────
// Handler syscall SYS_EXOFS_OBJECT_CREATE (504)
// ─────────────────────────────────────────────────────────────────────────────

/// `exofs_object_create(path_ptr, path_len, flags, out_ptr, args_ptr, _) -> fd or errno`
pub fn sys_exofs_object_create(
    path_ptr: u64,
    _path_len: u64,
    flags: u64,
    out_ptr: u64,
    args_ptr: u64,
    cap_rights: u64,
) -> i64 {
    if path_ptr == 0 {
        return EFAULT;
    }

    let mut path_buf: Vec<u8> = Vec::new();
    let actual_len = match read_user_path_heap(path_ptr, &mut path_buf) {
        Ok(l) => l,
        Err(e) => return e,
    };

    let create_args = if args_ptr != 0 {
        // SAFETY: security invariant verified by the calling function's preconditions.
        match unsafe { super::validation::copy_struct_from_user::<CreateArgs>(args_ptr) } {
            Ok(a) => a,
            Err(_) => return EFAULT,
        }
    } else {
        let mut a = CreateArgs::defaults();
        a.flags = flags as u32;
        a
    };

    // Zero-Trust MLS: write check before creation.
    if let Err(errno) = super::validation::check_exofs_zt_access(false, true) {
        return errno;
    }

    // FIX-SEC-T0.3: the bogus `cap_rights` arg is ignored. Permissive TIER 0
    // policy on creation (hardened in TIER 1); the MECHANISM is real: the creator
    // receives a REAL capability on the new object below.
    let _ = cap_rights;

    let mut result = match create_object(&path_buf, actual_len, &create_args) {
        Ok(r) => r,
        Err(e) => return exofs_err_to_errno(e),
    };

    // FIX-SEC-T0.3: the creator gets a full (owner) cap on the new object —
    // read/write/delete/meta. object_read/write/... will verify it afterwards.
    if let Ok(bid) = OBJECT_TABLE.blob_id_of(result.fd) {
        use crate::fs::exofs::core::rights::{
            RIGHT_CREATE, RIGHT_DELETE, RIGHT_INSPECT_CONTENT, RIGHT_LIST, RIGHT_READ,
            RIGHT_SETMETA, RIGHT_STAT, RIGHT_WRITE,
        };
        let owner = RIGHT_READ
            | RIGHT_WRITE
            | RIGHT_CREATE
            | RIGHT_DELETE
            | RIGHT_STAT
            | RIGHT_SETMETA
            | RIGHT_LIST
            | RIGHT_INSPECT_CONTENT;
        let oid = super::captable::object_id_of_blob(&bid);
        let _ = super::captable::grant_object_cap(oid, owner);
    }

    result.fd = match super::validation::give_to_caller(result.fd, create_args.flags) {
        Ok(fd) => fd,
        Err(e) => return e,
    };

    // Write the result to userspace if requested.
    if out_ptr != 0 {
        if let Err(e) = write_user_struct(out_ptr, &result) {
            return e;
        }
    }

    result.fd as i64
}

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Validates that a creation path is valid (components and length).
pub fn validate_create_path(path: &[u8], len: usize) -> ExofsResult<()> {
    if len == 0 || len > super::validation::EXOFS_PATH_MAX {
        return Err(ExofsError::PathTooLong);
    }
    if path[0] != b'/' {
        return Err(ExofsError::InvalidPathComponent);
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn path(s: &str) -> Vec<u8> {
        let b = s.as_bytes();
        let mut v = Vec::new();
        v.try_reserve(b.len()).test_unwrap();
        let mut i = 0usize;
        while i < b.len() {
            v.push(b[i]);
            i = i.wrapping_add(1);
        }
        v
    }

    #[test]
    fn test_create_basic() {
        let args = CreateArgs::defaults();
        let p = path("/create/test/file1");
        let r = create_object(&p, p.len(), &args).test_unwrap();
        assert!(r.fd >= super::super::object_fd::FD_RESERVED);
        OBJECT_TABLE.close(r.fd);
    }

    #[test]
    fn test_create_excl_conflict() {
        let args = CreateArgs {
            flags: super::super::object_fd::open_flags::O_CREAT
                | super::super::object_fd::open_flags::O_EXCL
                | super::super::object_fd::open_flags::O_RDWR,
            ..CreateArgs::defaults()
        };
        let p = path("/excl/unique/obj");
        let r = create_object(&p, p.len(), &args).test_unwrap();
        OBJECT_TABLE.close(r.fd);
        // Second creation with O_EXCL -> error.
        assert!(create_object(&p, p.len(), &args).is_err());
    }

    #[test]
    fn test_create_bad_kind() {
        let mut args = CreateArgs::defaults();
        args.kind = 0xFF;
        let p = path("/bad/kind");
        assert!(create_object(&p, p.len(), &args).is_err());
    }

    #[test]
    fn test_create_result_size() {
        assert_eq!(core::mem::size_of::<CreateResult>(), 88);
    }

    #[test]
    fn test_create_args_size() {
        assert_eq!(core::mem::size_of::<CreateArgs>(), 40);
    }

    #[test]
    fn test_object_kind_from_u8() {
        assert_eq!(ObjectKind::from_u8(0), Some(ObjectKind::File));
        assert_eq!(ObjectKind::from_u8(1), Some(ObjectKind::Directory));
        assert_eq!(ObjectKind::from_u8(0xFF), None);
    }

    #[test]
    fn test_object_kind_name() {
        assert_eq!(ObjectKind::File.name(), "file");
        assert_eq!(ObjectKind::Directory.name(), "directory");
    }

    #[test]
    fn test_create_with_initial_size() {
        let mut args = CreateArgs::defaults();
        args.initial_size = 256;
        let p = path("/create/sized");
        let r = create_object(&p, p.len(), &args).test_unwrap();
        let sz = BLOB_CACHE
            .get(&BlobId::from_bytes_blake3(&p))
            .map(|d| d.len())
            .unwrap_or(0);
        assert_eq!(sz, 256);
        OBJECT_TABLE.close(r.fd);
    }

    #[test]
    fn test_sys_create_null_path() {
        assert_eq!(sys_exofs_object_create(0, 0, 0, 0, 0, 0), EFAULT);
    }

    #[test]
    fn test_blob_object_id_differ() {
        let args = CreateArgs::defaults();
        let p = path("/id/differ/test");
        let r = create_object(&p, p.len(), &args).test_unwrap();
        assert_ne!(r.blob_id, r.object_id);
        OBJECT_TABLE.close(r.fd);
    }

    #[test]
    fn test_validate_create_path_ok() {
        assert!(validate_create_path(b"/some/path", 10).is_ok());
    }

    #[test]
    fn test_validate_create_path_no_slash() {
        assert!(validate_create_path(b"relative/path", 13).is_err());
    }

    #[test]
    fn test_validate_create_path_empty() {
        assert!(validate_create_path(b"", 0).is_err());
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Advanced creation utilities
// ─────────────────────────────────────────────────────────────────────────────

/// Recreates an existing object by emptying its content: equivalent to O_TRUNC.
pub fn recreate_object(blob_id: BlobId) -> ExofsResult<()> {
    let empty: [u8; 0] = [];
    BLOB_CACHE.insert(blob_id, empty.to_vec())?;
    BLOB_CACHE.mark_dirty(&blob_id).ok();
    Ok(())
}

/// Preallocates an object with a fixed initial size.
/// OOM-02: try_reserve before filling.
pub fn preallocate_object(blob_id: BlobId, size: usize) -> ExofsResult<()> {
    let capped = size.min(super::object_write::WRITE_MAX_BYTES);
    let mut buf: Vec<u8> = Vec::new();
    buf.try_reserve(capped).map_err(|_| ExofsError::NoMemory)?;
    buf.resize(capped, 0u8);
    BLOB_CACHE.insert(blob_id, buf.to_vec())
}

/// Creates a directory object (kind == Directory) by inserting an empty header
/// that materializes the entry in the cache.
pub fn create_directory_object(blob_id: BlobId) -> ExofsResult<()> {
    let idx = PathIndex::new(ObjectId([0u8; 32]));
    let bytes = idx.serialize()?;
    BLOB_CACHE.insert(blob_id, bytes)
}

/// Creates a symlink object with its target.
/// OOM-02 respected for the target buffer.
pub fn create_symlink_object(blob_id: BlobId, target: &[u8]) -> ExofsResult<()> {
    if target.is_empty() {
        return Err(ExofsError::InvalidArgument);
    }
    if target.len() > super::validation::EXOFS_PATH_MAX {
        return Err(ExofsError::PathTooLong);
    }
    let mut buf: Vec<u8> = Vec::new();
    buf.try_reserve(target.len())
        .map_err(|_| ExofsError::NoMemory)?;
    let mut i = 0usize;
    while i < target.len() {
        buf.push(target[i]);
        i = i.wrapping_add(1);
    }
    BLOB_CACHE.insert(blob_id, buf.to_vec())
}

/// Computes the number of pages needed for a given size (page = 4096).
#[inline(always)]
pub fn pages_required(size: usize) -> usize {
    size.saturating_add(4095) / 4096
}

/// Rounds a size up to the next multiple of 4096.
#[inline(always)]
pub fn align_to_page(size: usize) -> usize {
    size.saturating_add(4095) & !4095
}

/// Merges caller-passed flags with the default flags.
#[inline(always)]
pub fn merge_flags(user_flags: u32, default_flags: u32) -> u32 {
    user_flags | default_flags
}

/// Returns `true` if the flags imply exclusive creation.
#[inline(always)]
pub fn is_exclusive(flags: u32) -> bool {
    (flags & super::object_fd::open_flags::O_EXCL) != 0
        && (flags & super::object_fd::open_flags::O_CREAT) != 0
}

#[cfg(test)]
mod extended_tests {
    use super::*;

    #[test]
    fn test_pages_required_zero() {
        assert_eq!(pages_required(0), 0);
    }

    #[test]
    fn test_pages_required_one() {
        assert_eq!(pages_required(1), 1);
    }

    #[test]
    fn test_pages_required_exact_page() {
        assert_eq!(pages_required(4096), 1);
    }

    #[test]
    fn test_pages_required_one_over() {
        assert_eq!(pages_required(4097), 2);
    }

    #[test]
    fn test_align_to_page_zero() {
        assert_eq!(align_to_page(0), 0);
    }

    #[test]
    fn test_align_to_page_middle() {
        assert_eq!(align_to_page(100), 4096);
    }

    #[test]
    fn test_merge_flags() {
        let merged = merge_flags(0x01, 0x40);
        assert_ne!(merged & 0x40, 0);
    }

    #[test]
    fn test_is_exclusive_true() {
        let flags = super::super::object_fd::open_flags::O_EXCL
            | super::super::object_fd::open_flags::O_CREAT;
        assert!(is_exclusive(flags));
    }

    #[test]
    fn test_is_exclusive_false_no_creat() {
        assert!(!is_exclusive(super::super::object_fd::open_flags::O_EXCL));
    }

    #[test]
    fn test_recreate_object() {
        let id = BlobId::from_bytes_blake3(b"/recreate/test");
        let data = b"some old data";
        BLOB_CACHE.insert(id, data.to_vec()).ok();
        assert!(recreate_object(id).is_ok());
        let loaded = BLOB_CACHE.get(&id).map(|d| d.len()).unwrap_or(0);
        assert_eq!(loaded, 0);
    }

    #[test]
    fn test_preallocate_object() {
        let id = BlobId::from_bytes_blake3(b"/preallocate/test");
        assert!(preallocate_object(id, 8192).is_ok());
        let sz = BLOB_CACHE.get(&id).map(|d| d.len()).unwrap_or(0);
        assert_eq!(sz, 8192);
    }

    #[test]
    fn test_create_directory_object() {
        let id = BlobId::from_bytes_blake3(b"/dirobj/test");
        assert!(create_directory_object(id).is_ok());
        let blob = BLOB_CACHE.get(&id).test_unwrap();
        assert!(blob.len() >= 148);
        assert_eq!(
            &blob[0..4],
            &crate::fs::exofs::path::path_index::PATH_INDEX_MAGIC.to_le_bytes()
        );
    }

    #[test]
    fn test_create_symlink_object() {
        let id = BlobId::from_bytes_blake3(b"/symlink/obj");
        let target = b"/some/target/path";
        assert!(create_symlink_object(id, target).is_ok());
        let stored = BLOB_CACHE.get(&id).test_unwrap();
        assert_eq!(stored.len(), target.len());
    }
}
