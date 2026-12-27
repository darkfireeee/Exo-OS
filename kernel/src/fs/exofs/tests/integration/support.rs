extern crate alloc;

use crate::syscall::fs_bridge::{
    bridge_result, fs_bridge_init, fs_close, fs_getdents64, fs_mkdir, fs_open, fs_pread64, fs_pwrite64, FsBridgeError,
};
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::fs::exofs::syscall::object_store::OBJECT_STORE;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use crate::fs::exofs::storage::virtio_adapter;

pub(crate) struct MockBlockDevice {
    storage: Mutex<Vec<u8>>,
    block_size: u32,
}

impl MockBlockDevice {
    pub(crate) fn new(block_size: u32, blocks: usize) -> Self {
        Self {
            storage: Mutex::new(alloc::vec![0u8; block_size as usize * blocks]),
            block_size,
        }
    }
}

impl BlockDevice for MockBlockDevice {
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
        let block_size = self.block_size as usize;
        if buf.len() != block_size {
            return Err(ExofsError::InvalidArgument);
        }
        let start = lba as usize * block_size;
        let end = start.saturating_add(block_size);
        let storage = self.storage.lock();
        if end > storage.len() {
            return Err(ExofsError::IoError);
        }
        buf.copy_from_slice(&storage[start..end]);
        Ok(())
    }

    fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
        let block_size = self.block_size as usize;
        if buf.len() != block_size {
            return Err(ExofsError::InvalidArgument);
        }
        let start = lba as usize * block_size;
        let end = start.saturating_add(block_size);
        let mut storage = self.storage.lock();
        if end > storage.len() {
            return Err(ExofsError::IoError);
        }
        storage[start..end].copy_from_slice(buf);
        Ok(())
    }

    fn block_size(&self) -> u32 {
        self.block_size
    }

    fn total_blocks(&self) -> u64 {
        self.storage.lock().len() as u64 / self.block_size as u64
    }

    fn flush(&self) -> ExofsResult<()> {
        Ok(())
    }
}

pub(crate) fn reset_state() {
    let _ = BLOB_CACHE.flush_all();
    OBJECT_TABLE.reset_all();
    OBJECT_STORE.reset_all();
    virtio_adapter::clear_global_disk_for_test();
}

pub(crate) fn install_mock_disk(block_size: u32, blocks: usize) -> Arc<MockBlockDevice> {
    let device = Arc::new(MockBlockDevice::new(block_size, blocks));
    virtio_adapter::set_global_disk_for_test(device.clone());
    device
}

/// The program of these helpers: it has no entry in the registry, so its descriptors are the open files themselves.
const HELPER_PID: u32 = 7;

/// Descriptor or negative errno, through `open`: the one door to files.
fn open_as(path: &str, flags: u32) -> i64 {
    bridge_result(fs_open(path.as_bytes(), flags, 0o644, HELPER_PID))
}

/// The folders that lead to `path`, made if they are not there.
fn make_parents(path: &str) {
    ready_tree();
    let ends = path.char_indices().filter(|&(at, c)| c == '/' && at != 0).map(|(at, _)| at);
    for end in ends {
        match fs_mkdir(path[..end].as_bytes(), 0o755, HELPER_PID) {
            Ok(_) | Err(FsBridgeError::Exists) => {}
            Err(error) => panic!("mkdir {}: {error:?}", &path[..end]),
        }
    }
}

fn ready_tree() {
    // SAFETY: the tests that use these helpers take their turns.
    unsafe { fs_bridge_init() };
}

pub(crate) fn open_path(path: &str, flags: u32) -> u32 {
    make_parents(path);
    let rc = open_as(path, flags);
    assert!(rc >= 0, "open failed: {rc}");
    rc as u32
}

pub(crate) fn open_path_atomic(path: &str, flags: u32) -> u32 {
    open_path(path, flags)
}

pub(crate) fn write_at(fd: u32, data: &[u8], offset: u64) -> usize {
    let rc = try_write_at(fd, data, offset);
    assert!(rc >= 0, "write failed: {rc}");
    rc as usize
}

/// Bytes written, or a negative errno.
pub(crate) fn try_write_at(fd: u32, data: &[u8], offset: u64) -> i64 {
    bridge_result(fs_pwrite64(fd, data.as_ptr() as u64, data.len(), offset, HELPER_PID))
}

pub(crate) fn read_at(fd: u32, count: usize, offset: u64) -> Vec<u8> {
    let mut out = alloc::vec![0u8; count];
    let rc = bridge_result(fs_pread64(fd, out.as_mut_ptr() as u64, count, offset, HELPER_PID));
    assert!(rc >= 0, "read failed: {rc}");
    out.truncate(rc as usize);
    out
}

pub(crate) fn close_fd(fd: u32) {
    assert_eq!(fs_close(fd, HELPER_PID), Ok(0), "close failed for fd {fd}");
}

pub(crate) fn open_rdwr(path: &str) -> u32 {
    open_path(path, open_flags::O_RDWR | open_flags::O_CREAT)
}

pub(crate) fn readdir_fd(fd: u32, buf_len: usize) -> Vec<u8> {
    let mut out = alloc::vec![0u8; buf_len];
    let rc = bridge_result(fs_getdents64(fd, out.as_mut_ptr() as u64, buf_len, HELPER_PID));
    assert!(rc >= 0, "readdir failed: {rc}");
    out.truncate(rc as usize);
    out
}
