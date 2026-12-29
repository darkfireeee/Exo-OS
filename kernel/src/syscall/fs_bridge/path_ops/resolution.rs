//! # syscall/fs_bridge/path_ops/resolution.rs — From a path to what it leads to
//!
//! A path is followed once ([`find_path`]), and what was found on the way is passed on: the folder that has the last name,
//! and what the name leads to. Nothing here remembers a path: a folder may be renamed at any time.

use super::super::*;
use super::former;
use alloc::vec::Vec;

use crate::fs::exofs::cache::blob_cache::NameChange;
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult, ObjectId};
use crate::fs::exofs::path::path_index::{check_name, PathIndex};
use crate::fs::exofs::path::symlink::{is_valid_symlink_target, SYMLINK_MAX_DEPTH};
use crate::fs::exofs::syscall::blob_names::ROOT;
use crate::fs::exofs::store;
use crate::fs::exofs::syscall::blob_load;
use crate::syscall::progress;

const PATH_MAX: usize = 4096;

#[inline]
pub fn validate_path(path: &[u8]) -> Result<(), FsBridgeError> {
    if path.is_empty() || path.len() > PATH_MAX || path.contains(&0) {
        return Err(FsBridgeError::BadPath);
    }
    Ok(())
}

/// Adds the names of `path` to `to`, a path without `.` nor `..` (empty: the root), as a program means them.
fn follow_names(to: &mut Vec<u8>, path: &[u8]) -> Result<(), FsBridgeError> {
    to.try_reserve(path.len() + 1).map_err(|_| FsBridgeError::NoMemory)?;
    for name in path.split(|&byte| byte == b'/') {
        match name {
            b"" | b"." => {}
            b".." => to.truncate(to.iter().rposition(|&byte| byte == b'/').unwrap_or(0)),
            _ => {
                check_name(name).map_err(exofs_to_bridge_error)?;
                to.push(b'/');
                to.extend_from_slice(name);
            }
        }
    }
    if to.len() > PATH_MAX { Err(exofs_to_bridge_error(ExofsError::PathTooLong)) } else { Ok(()) }
}

/// The path from the root, without `.` nor `..`. Links are not followed.
pub fn absolute_path(path: &[u8]) -> Result<Vec<u8>, FsBridgeError> {
    let mut whole = names_from_the_root(path)?;
    if whole.is_empty() {
        whole.push(b'/');
    }
    Ok(whole)
}

/// Same, where the root is empty.
fn names_from_the_root(path: &[u8]) -> Result<Vec<u8>, FsBridgeError> {
    validate_path(path)?;
    let mut whole = Vec::new();
    if !path.starts_with(b"/") {
        let pid = crate::syscall::fast_path::syscall_current_pid();
        follow_names(&mut whole, &crate::syscall::fs_bridge::cwd::current_cwd_for_pid(pid))?;
    }
    follow_names(&mut whole, path)?;
    Ok(whole)
}

/// The folder and the last name of a path that [`find_path`] has given. The root has no name.
pub fn split_path(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(0) | None => (b"/", path.strip_prefix(b"/").unwrap_or(path)),
        Some(at) => (&path[..at], &path[at + 1..]),
    }
}

#[inline]
pub fn blob_id_for_path(path: &[u8]) -> Result<BlobId, FsBridgeError> {
    validate_path(path)?;
    Ok(BlobId::from_bytes_blake3(path))
}

#[inline]
pub fn blob_id_to_object_id(blob_id: BlobId) -> ObjectId {
    ObjectId(*blob_id.as_bytes())
}

#[inline]
pub fn object_id_to_blob_id(object_id: ObjectId) -> BlobId {
    BlobId(*object_id.as_bytes())
}

pub fn ensure_root_directory() -> Result<(), FsBridgeError> {
    if BLOB_CACHE.contains(&ROOT) {
        return Ok(());
    }
    if !blob_load::load_into_cache(&ROOT).map_err(exofs_to_bridge_error)? {
        let bytes = PathIndex::new(ObjectId::default()).serialize().map_err(exofs_to_bridge_error)?;
        // Another program may have created it meanwhile, and even saved it.
        let still_missing = || store::has(&ROOT) == Ok(false);
        BLOB_CACHE.insert_if_absent(ROOT, bytes, true, still_missing).map_err(exofs_to_bridge_error)?;
    }
    count_names(&ROOT).map(drop)
}

/// Asks the cache for something about a folder, that is read from the disk first if need be. Only for the root and for what
/// an entry says is a folder: the form of the content is checked against damage, and never tells what something is.
fn in_folder<T>(folder: &BlobId, ask: impl FnMut() -> ExofsResult<T>) -> Result<T, FsBridgeError> {
    blob_load::with_all([folder], ask).map_err(folder_error)
}

fn folder_error(error: ExofsError) -> FsBridgeError {
    match error {
        ExofsError::BlobNotFound => FsBridgeError::NotFound,
        ExofsError::InvalidMagic => FsBridgeError::NotDir,
        error => exofs_to_bridge_error(error),
    }
}

/// Finds one name in a folder.
fn find_name(folder: &BlobId, name: &[u8]) -> Result<Option<(BlobId, u8)>, FsBridgeError> {
    if let Some(found) = former::find(folder, name) {
        return found;
    }
    let found = in_folder(folder, || BLOB_CACHE.find_name(folder, name));
    let found = match found {
        // The first path that this disk has ever seen.
        Err(FsBridgeError::NotFound) if *folder == ROOT => {
            ensure_root_directory()?;
            in_folder(folder, || BLOB_CACHE.find_name(folder, name))?
        }
        found => found?,
    };
    former::as_seen_from(folder, found.map(|(object, kind)| (object_id_to_blob_id(object), kind)))
}

/// How many names a folder has.
pub fn count_names(folder: &BlobId) -> Result<usize, FsBridgeError> {
    if let Some(count) = former::count(folder) {
        return count;
    }
    in_folder(folder, || BLOB_CACHE.count_names(folder))
}

/// Calls `take` for the names of a folder: see `BlobCache::list_names`.
pub fn list_names(folder: &BlobId, from: u64, mut take: impl FnMut(u64, &[u8], ObjectId, u8) -> bool) -> Result<(), FsBridgeError> {
    if let Some(listed) = former::list(folder, from, &mut take) {
        return listed;
    }
    in_folder(folder, || BLOB_CACHE.list_names(folder, from, &mut take))
}

/// A former folder does not change, and a former content has no other name.
fn check_are_now(folder: &BlobId, changes: &[NameChange]) -> Result<(), FsBridgeError> {
    former::check_is_now(folder)?;
    changes.iter().try_for_each(|change| match change {
        NameChange::Give(_, object, _) => former::check_is_now(&object_id_to_blob_id(*object)),
        NameChange::Take(_) => Ok(()),
    })
}

/// Changes one or two names of a folder in a single step. The names must be locked.
pub(super) fn change_names(folder: &BlobId, changes: &[NameChange]) -> Result<(), FsBridgeError> {
    check_are_now(folder, changes)?;
    in_folder(folder, || BLOB_CACHE.change_names(&[(*folder, changes)]))?;
    progress::done();
    Ok(())
}

/// Takes a name from one folder and gives one in another folder, in a single step. The names must be locked.
pub(super) fn move_name(from: &BlobId, taken: NameChange, to: &BlobId, given: NameChange) -> Result<(), FsBridgeError> {
    former::check_is_now(from)?;
    check_are_now(to, core::slice::from_ref(&given))?;
    let changes: [(BlobId, &[NameChange]); 2] = [(*from, &[taken]), (*to, &[given])];
    blob_load::with_all([from, to], || BLOB_CACHE.change_names(&changes)).map_err(folder_error)?;
    progress::done();
    Ok(())
}

/// `name` leads to `blob` from now on, whatever it led to before.
pub fn give_name(folder: &BlobId, name: &[u8], blob: BlobId, kind: u8) -> Result<(), FsBridgeError> {
    change_names(folder, &[NameChange::Give(name, blob_id_to_object_id(blob), kind)])
}

pub fn take_name(folder: &BlobId, name: &[u8]) -> Result<(), FsBridgeError> {
    change_names(folder, &[NameChange::Take(name)])
}

#[cfg(test)]
pub fn load_path_index(path: &[u8]) -> Result<PathIndex, FsBridgeError> {
    match path_entry(path)? {
        (folder, PATH_INDEX_KIND_DIR) => PathIndex::from_bytes(&snapshot_blob(&folder)?).map_err(exofs_to_bridge_error),
        _ => Err(FsBridgeError::NotDir),
    }
}

/// Allocates a `BlobId` for a newly created file, directory, symlink or FIFO.
///
/// The identifier derived from the path is used unless it is still in use: by the file
/// that had this path before being renamed, by an open or unsaved file, or by a removed
/// file whose blocks are not free yet. Then a unique one is derived from the path.
#[inline]
pub fn allocate_fresh_file_blob(normalized_path: &[u8]) -> Result<BlobId, FsBridgeError> {
    let base = blob_id_for_path(normalized_path)?;
    if !blob_id_in_use(&base)? {
        return Ok(base);
    }
    loop {
        let gen = NEXT_UNLINK_GEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let mut key = Vec::new();
        key.try_reserve(normalized_path.len() + 16)
            .map_err(|_| FsBridgeError::NoMemory)?;
        key.extend_from_slice(normalized_path);
        key.extend_from_slice(b"\0gen:");
        key.extend_from_slice(&gen.to_le_bytes());
        let candidate = BlobId::from_bytes_blake3(&key);
        if !blob_id_in_use(&candidate)? {
            return Ok(candidate);
        }
    }
}

/// Resolves a `(dirfd, path)` pair per POSIX `*at` semantics:
/// - `AT_FDCWD` or absolute `path`: returns `path` as-is.
/// - `dirfd >= 0` + relative `path`: resolves directory path from `dirfd` and joins.
#[inline]
pub fn resolve_dirfd_path(
    dirfd: i32,
    path: &[u8],
    pid: u32,
) -> Result<Vec<u8>, FsBridgeError> {
    if dirfd == AT_FDCWD || path.starts_with(b"/") {
        let mut out = Vec::new();
        out.try_reserve(path.len())
            .map_err(|_| FsBridgeError::NoMemory)?;
        out.extend_from_slice(path);
        return Ok(out);
    }
    if dirfd < 0 {
        return Err(FsBridgeError::BadFd);
    }
    let resolved = resolve_fd(pid, dirfd as u32)?;
    if is_tty_handle(resolved.handle) {
        return Err(FsBridgeError::NotDir);
    }
    let entry = crate::fs::exofs::syscall::object_fd::OBJECT_TABLE
        .get(resolved.handle)
        .map_err(exofs_to_bridge_error)?;
    let base = match removable::opened(&entry.blob_id) {
        Some((place, true)) => place.full_path(),
        Some(_) => return Err(FsBridgeError::NotDir),
        None if !entry.is_folder => return Err(FsBridgeError::NotDir),
        None => crate::syscall::fs_bridge::cwd::dir_path_for_blob(&entry.blob_id)
            .ok_or(FsBridgeError::NotFound)?,
    };
    let mut joined = Vec::new();
    joined
        .try_reserve(base.len() + 1 + path.len())
        .map_err(|_| FsBridgeError::NoMemory)?;
    joined.extend_from_slice(&base);
    if !joined.ends_with(b"/") {
        joined.push(b'/');
    }
    joined.extend_from_slice(path);
    Ok(joined)
}

/// Puts the empty list of a new directory in the cache.
pub fn insert_empty_directory(blob_id: BlobId, parent: &BlobId) -> Result<(), FsBridgeError> {
    let parent = if *parent == ROOT { ObjectId::default() } else { blob_id_to_object_id(*parent) };
    let list = PathIndex::new(parent).serialize().map_err(exofs_to_bridge_error)?;
    BLOB_CACHE.insert_dirty(blob_id, list).map_err(exofs_to_bridge_error)
}

/// What `path` leads to, for the kernel itself: links are not followed, and nobody is asked for their rights.
pub fn path_entry(path: &[u8]) -> Result<(BlobId, u8), FsBridgeError> {
    let path = names_from_the_root(path)?;
    if path.is_empty() {
        ensure_root_directory()?;
    }
    let mut found = (ROOT, PATH_INDEX_KIND_DIR);
    for name in path.split(|&byte| byte == b'/').skip(1) {
        if found.1 != PATH_INDEX_KIND_DIR {
            return Err(FsBridgeError::NotDir);
        }
        found = find_name(&found.0, name)?.ok_or(FsBridgeError::NotFound)?;
    }
    Ok(found)
}

/// What a path leads to.
pub struct Found {
    /// From the root, without links.
    pub path: Vec<u8>,
    /// The folder that has its last name. The root is in itself.
    pub folder: BlobId,
    /// Its content and its kind. `None`: nothing has this name yet.
    pub entry: Option<(BlobId, u8)>,
}

impl Found {
    pub fn existing(&self) -> Result<(BlobId, u8), FsBridgeError> {
        self.entry.ok_or(FsBridgeError::NotFound)
    }

    pub fn name(&self) -> &[u8] {
        split_path(&self.path).1
    }

    pub fn is_root(&self) -> bool {
        self.path == b"/"
    }
}

/// Follows a path for the current program: only through the folders that it may enter. Only the last name may be of
/// something that is not there. `follow_last`: also when the last name is a link, that is what it leads to that counts.
pub fn find_path(path: &[u8], follow_last: bool) -> Result<Found, FsBridgeError> {
    let mut path = names_from_the_root(path)?;
    let walker = Walker::new(crate::syscall::fast_path::syscall_current_pid());
    let mut links = 0;
    'from_the_root: loop {
        if path.is_empty() {
            ensure_root_directory()?;
            return Ok(Found { path: b"/".to_vec(), folder: ROOT, entry: Some((ROOT, PATH_INDEX_KIND_DIR)) });
        }
        let mut folder = ROOT;
        // Where the name being looked for starts, after its `/`, and how many there are before it.
        let (mut start, mut depth) = (1, 0);
        loop {
            let end = path[start..].iter().position(|&byte| byte == b'/').map_or(path.len(), |size| start + size);
            let is_last = end == path.len();
            let name = &path[start..end];
            // ExoFS knows nothing of what is on a stick, and there are no links there.
            if depth == 1 && removable::is_mount_point(&path[1..start - 1], name) {
                return Ok(Found { path, folder, entry: None });
            }
            walker.enter(&folder)?;
            let Some((blob, kind)) = find_name(&folder, name)? else {
                return if is_last { Ok(Found { path, folder, entry: None }) } else { Err(FsBridgeError::NotFound) };
            };
            if kind == PATH_INDEX_KIND_SYMLINK && (!is_last || follow_last) {
                links += 1;
                if links > SYMLINK_MAX_DEPTH {
                    return Err(FsBridgeError::Loop);
                }
                path = through_link(&path, start - 1, end, &snapshot_blob(&blob)?)?;
                continue 'from_the_root;
            }
            if is_last {
                return Ok(Found { path, folder, entry: Some((blob, kind)) });
            }
            if kind != PATH_INDEX_KIND_DIR {
                return Err(FsBridgeError::NotDir);
            }
            (folder, start, depth) = (blob, end + 1, depth + 1);
        }
    }
}

/// `path`, whose name from `start` to `end` is a link to `target`, once it is followed.
fn through_link(path: &[u8], start: usize, end: usize, target: &[u8]) -> Result<Vec<u8>, FsBridgeError> {
    if !is_valid_symlink_target(target) {
        return Err(FsBridgeError::Invalid);
    }
    let mut next = Vec::new();
    if !target.starts_with(b"/") {
        next.try_reserve(start).map_err(|_| FsBridgeError::NoMemory)?;
        next.extend_from_slice(&path[..start]);
    }
    follow_names(&mut next, target)?;
    follow_names(&mut next, &path[end..])?;
    Ok(next)
}

/// [`find_path`], for who only wants to know where it leads.
pub fn resolve_path_with_symlinks(path: &[u8], follow_last: bool, allow_missing_final: bool) -> Result<Vec<u8>, FsBridgeError> {
    let found = find_path(path, follow_last)?;
    if found.entry.is_some() || allow_missing_final { Ok(found.path) } else { Err(FsBridgeError::NotFound) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_has_the_number_of_its_path() {
        assert_eq!(ROOT, BlobId::from_bytes_blake3(b"/"));
    }

    #[test]
    fn a_path_is_split_and_put_together() {
        for (given, path, folder, name) in [
            (&b"/home/user/file.txt"[..], &b"/home/user/file.txt"[..], &b"/home/user"[..], &b"file.txt"[..]),
            (b"//a//b//", b"/a/b", b"/a", b"b"),
            (b"/a/b/../c/./d", b"/a/c/d", b"/a/c", b"d"),
            (b"/../../x", b"/x", b"/", b"x"),
            (b"/a/..", b"/", b"/", b""),
        ] {
            let found = absolute_path(given).unwrap();
            assert_eq!(found, path);
            assert_eq!(split_path(&found), (folder, name));
        }
        let long = [&b"/"[..], &[b'a'; 256]].concat();
        for bad in [&b""[..], b"/a\0b", b"/\xFF", &long, &b"/abc".repeat(1025)] {
            assert!(absolute_path(bad).is_err());
        }
    }

    #[test]
    fn a_link_is_followed_from_its_own_folder() {
        let through = |target: &[u8]| through_link(b"/a/link/rest", 2, 7, target).map(|path| alloc::string::String::from_utf8(path).unwrap());
        assert_eq!(through(b"/x").as_deref(), Ok("/x/rest"));
        assert_eq!(through(b"y/z").as_deref(), Ok("/a/y/z/rest"));
        assert_eq!(through(b"../../..").as_deref(), Ok("/rest"));
        assert_eq!(through(b""), Err(FsBridgeError::Invalid));
    }
}
