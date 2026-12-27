//! Files in memory, and their seals.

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
use super::errors::FsBridgeError;

/// S5A: Linux-compatible `memfd` seal commands and bits.
pub const F_ADD_SEALS: u32 = 1033;
pub const F_GET_SEALS: u32 = 1034;
pub const F_SEAL_SEAL: u32 = 0x0001;
pub const F_SEAL_SHRINK: u32 = 0x0002;
pub const F_SEAL_GROW: u32 = 0x0004;
pub const F_SEAL_WRITE: u32 = 0x0008;
pub const F_SEAL_ALL: u32 = F_SEAL_SEAL | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE;

/// As many as descriptors.
pub const MAX_MEMFD_SEALS_ENTRIES: usize = 4096;

#[derive(Clone, Copy)]
pub struct MemfdSealRecord {
    pub blob_id: BlobId,
    pub seals: u32,
    pub allow_sealing: bool,
}

pub static MEMFD_SEALS: Mutex<Vec<MemfdSealRecord>> = Mutex::new(Vec::new());

pub fn init_memfd_seals(blob_id: BlobId, allow_sealing: bool, pid: u32) -> Result<(), FsBridgeError> {
    let mut table = MEMFD_SEALS.lock();
    if let Some(rec) = table.iter_mut().find(|r| r.blob_id == blob_id) {
        rec.allow_sealing = allow_sealing;
        rec.seals = if allow_sealing { 0 } else { F_SEAL_SEAL };
        return Ok(());
    }
    if !crate::security::may_take_a_place(table.len(), MAX_MEMFD_SEALS_ENTRIES, pid) || table.try_reserve(1).is_err() {
        return Err(FsBridgeError::NoMemory);
    }
    table.push(MemfdSealRecord {
        blob_id,
        seals: if allow_sealing { 0 } else { F_SEAL_SEAL },
        allow_sealing,
    });
    Ok(())
}

pub fn get_memfd_seals(blob_id: &BlobId) -> u32 {
    MEMFD_SEALS
        .lock()
        .iter()
        .find(|r| r.blob_id == *blob_id)
        .map(|r| r.seals)
        .unwrap_or(F_SEAL_SEAL)
}

pub fn add_memfd_seals(blob_id: BlobId, new_seals: u32) -> Result<(), FsBridgeError> {
    if (new_seals & !F_SEAL_ALL) != 0 {
        return Err(FsBridgeError::Invalid);
    }
    let mut table = MEMFD_SEALS.lock();
    if let Some(rec) = table.iter_mut().find(|r| r.blob_id == blob_id) {
        if !rec.allow_sealing || (rec.seals & F_SEAL_SEAL) != 0 {
            return Err(FsBridgeError::OpNotPermitted);
        }
        rec.seals |= new_seals;
        return Ok(());
    }
    Err(FsBridgeError::Invalid)
}

pub fn remove_memfd_seals(blob_id: &BlobId) {
    let mut table = MEMFD_SEALS.lock();
    if let Some(pos) = table.iter().position(|r| r.blob_id == *blob_id) {
        table.swap_remove(pos);
    }
}
