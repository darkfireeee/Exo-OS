//! # syscall/fs_bridge/path_ops/give_back.rs — Puts a file back as it was before an attack

use super::super::*;
use super::{names::*, resolution::*};
use alloc::vec::Vec;

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::attributes::{self, Attributes};
use crate::fs::exofs::syscall::blob_names;

/// Gives its former content, owner and levels to the file `path` (normalized, without symbolic links), that was `former`.
///
/// The kernel does it with its own rights, so it only touches what the attack has left: the same file, one that `is_theirs`
/// says the attack has made, or nothing at all. A link that was put on the way leads nowhere. `false`: nothing had changed.
pub fn give_back(
    path: &[u8],
    former: &BlobId,
    rights: Option<Attributes>,
    bytes: Vec<u8>,
    is_theirs: impl Fn(&BlobId) -> bool,
) -> Result<bool, FsBridgeError> {
    if let Some(place) = removable::find(path, false) {
        return removable::give_back(&place, former, &bytes, is_theirs);
    }
    let _names = blob_names::lock_names();
    check_no_link_on(path)?;
    let (parent, leaf) = split_path(path);
    let folder = give_back_folders(parent, rights.as_ref())?;
    match path_entry(path) {
        Ok((blob, PATH_INDEX_KIND_FILE)) if blob == *former => {
            if blob_len(&blob).is_ok_and(|len| len == bytes.len()) && read_with_memory(&blob, 0, bytes.len())? == bytes {
                return Ok(false);
            }
            // First what programs had in their memory: a save would bring it back into the file.
            cut_shared_frames(&blob, bytes.len());
            sync_blob_write_to_shared_frames(&blob, 0, &bytes);
            put(blob, rights, bytes)?;
            Ok(true)
        }
        Ok((blob, kind)) if kind != PATH_INDEX_KIND_DIR && is_theirs(&blob) => {
            let new = allocate_fresh_file_blob(path)?;
            put(new, rights, bytes)?;
            name_new_blob(&folder, leaf, new, PATH_INDEX_KIND_FILE)?;
            name_removed(blob, 0)?;
            Ok(true)
        }
        Ok(_) => Err(FsBridgeError::Exists),
        Err(FsBridgeError::NotFound) => {
            let new = allocate_fresh_file_blob(path)?;
            put(new, rights, bytes)?;
            name_new_blob(&folder, leaf, new, PATH_INDEX_KIND_FILE)?;
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

/// Same thing when somebody else has written at `path` since: under another name, `path.before`. Neither of them is lost.
pub fn give_back_beside(path: &[u8], rights: Option<Attributes>, bytes: Vec<u8>) -> Result<bool, FsBridgeError> {
    const MOST: u8 = 99;
    for number in 1..=MOST {
        let mut name = Vec::new();
        name.try_reserve_exact(path.len() + 10).map_err(|_| FsBridgeError::NoMemory)?;
        name.extend_from_slice(path);
        name.extend_from_slice(b".before");
        if number > 1 {
            name.extend([number / 10, number % 10].iter().skip_while(|&&digit| digit == 0).map(|digit| b'0' + digit));
        }
        let is_free = match removable::find(&name, false) {
            Some(place) => removable::stat(&place).is_err(),
            None => path_entry(&name).is_err(),
        };
        if is_free {
            return give_back(&name, &BlobId::ZERO, rights, bytes, |_| false);
        }
    }
    Err(FsBridgeError::Exists)
}

/// What is left of the way to `path` is what its name says: its folders may have been removed with it.
fn check_no_link_on(path: &[u8]) -> Result<(), FsBridgeError> {
    let mut there = path;
    loop {
        match resolve_path_with_symlinks(there, false, true) {
            Ok(real) => return if real == there { Ok(()) } else { Err(FsBridgeError::Loop) },
            Err(FsBridgeError::NotFound) => {
                let end = there.iter().rposition(|&byte| byte == b'/').unwrap_or(0);
                there = if end == 0 { b"/" } else { &there[..end] };
            }
            Err(error) => return Err(error),
        }
    }
}

fn put(blob: BlobId, rights: Option<Attributes>, bytes: Vec<u8>) -> Result<(), FsBridgeError> {
    BLOB_CACHE.insert_dirty(blob, bytes).map_err(exofs_to_bridge_error)?;
    update_blob_exec_policy(blob, BLOB_EXEC_WRITTEN_RUNTIME, BLOB_EXEC_TRUSTED_SYSTEM);
    if let Some(rights) = rights {
        attributes::update(blob, |now| *now = rights);
    }
    Ok(())
}

/// Makes the folders of `path` that are not there any more, and returns the last one.
///
/// Those that were removed with it belong to its owner, and to nobody else.
fn give_back_folders(path: &[u8], rights: Option<&Attributes>) -> Result<BlobId, FsBridgeError> {
    const ONLY_THE_OWNER: u32 = 0o700;
    match path_entry(path) {
        Ok((folder, PATH_INDEX_KIND_DIR)) => return Ok(folder),
        Ok(_) => return Err(FsBridgeError::NotDir),
        Err(error) if path == b"/" => return Err(error),
        Err(_) => {}
    }
    let (parent, leaf) = split_path(path);
    let parent = give_back_folders(parent, rights)?;
    let folder = allocate_fresh_file_blob(path)?;
    insert_empty_directory(folder, &parent)?;
    let owner = rights.copied().unwrap_or_default();
    attributes::update(folder, |now| *now = Attributes { mode: S_IFDIR | ONLY_THE_OWNER, label: 0, ..owner });
    name_new_blob(&parent, leaf, folder, PATH_INDEX_KIND_DIR)?;
    Ok(folder)
}
