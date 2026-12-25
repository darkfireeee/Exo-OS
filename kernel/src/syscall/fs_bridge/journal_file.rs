//! # syscall/fs_bridge/journal_file.rs — The file of the system journal

use alloc::vec::Vec;

use super::{
    blob_len, close_object_handle_with_cleanup, exofs_to_bridge_error, fs_mkdir, fs_open, fs_rename, read_blob_bytes_at, write_blob_bytes_at, FsBridgeError,
};
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::object_fd::open_flags;
use crate::syscall::fs_bridge::path_ops::resolution::path_entry;

const FOLDERS: [&[u8]; 2] = [b"/var", b"/var/log"];
const FILE: &[u8] = b"/var/log/system.log";
const OLD_FILE: &[u8] = b"/var/log/system.log.old";
/// The kernel itself.
const PID: u32 = 0;

fn file() -> Option<BlobId> {
    path_entry(FILE).ok().map(|entry| entry.0)
}

fn create() -> Result<BlobId, FsBridgeError> {
    for folder in FOLDERS {
        match fs_mkdir(folder, 0o755, PID) {
            Ok(_) | Err(FsBridgeError::Exists) => {}
            Err(error) => return Err(error),
        }
    }
    // The kernel has no table of descriptors: this is the open file itself.
    let handle = fs_open(FILE, open_flags::O_CREAT | open_flags::O_WRONLY, 0o640, PID)?;
    close_object_handle_with_cleanup(handle as u32);
    file().ok_or(FsBridgeError::NotFound)
}

/// Adds text at the end of the file. A file larger than `limit` first becomes the old one.
pub fn append(text: &[u8], limit: usize) -> Result<(), FsBridgeError> {
    let size = |blob: &BlobId| blob_len(blob).map_err(exofs_to_bridge_error);
    let mut blob = file().map_or_else(create, Ok)?;
    if size(&blob)? > limit {
        fs_rename(FILE, OLD_FILE, PID)?;
        blob = create()?;
    }
    write_blob_bytes_at(blob, size(&blob)? as u64, text).map(drop)
}

/// The last bytes of the file, `None` if there is no file yet.
pub fn last_bytes(count: usize) -> Option<Vec<u8>> {
    let blob = file()?;
    let start = blob_len(&blob).ok()?.saturating_sub(count);
    read_blob_bytes_at(blob, start as u64, count).ok()
}
