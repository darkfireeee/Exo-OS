extern crate alloc;

use crate::syscall::fs_bridge::{
    bridge_result, fs_bridge_init, fs_close, fs_getdents64, fs_mkdir, fs_open, fs_pread64, fs_pwrite64, fs_rmdir, save_now, fs_unlink, FsBridgeError,
};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use spin::Mutex;

use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use crate::fs::exofs::storage::virtio_adapter;
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::fs::exofs::syscall::object_store::OBJECT_STORE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailMode {
    FailRead,
    FailWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiskOp {
    Write(u64),
    Flush,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OrderedOp {
    Write(u64, Vec<u8>),
    Flush,
}

type InterleaveHook = Arc<dyn Fn(OrderedOp) + Send + Sync>;
type ReadHook = Arc<dyn Fn(u64) + Send + Sync>;

pub(crate) struct MockBlockDevice {
    storage: Mutex<Vec<u8>>,
    block_size: u32,
    fail_ranges: Mutex<Vec<(u64, u64, FailMode)>>,
    fail_flush: AtomicBool,
    crash_remaining: AtomicI32,
    op_log: Mutex<Vec<DiskOp>>,
    ordered_log: Mutex<Vec<OrderedOp>>,
    interleave_hook: Mutex<Option<InterleaveHook>>,
    read_hook: Mutex<Option<ReadHook>>,
}

impl MockBlockDevice {
    pub(crate) fn new(block_size: u32, blocks: usize) -> Self {
        Self {
            storage: Mutex::new(alloc::vec![0u8; block_size as usize * blocks]),
            block_size,
            fail_ranges: Mutex::new(Vec::new()),
            fail_flush: AtomicBool::new(false),
            crash_remaining: AtomicI32::new(-1),
            op_log: Mutex::new(Vec::new()),
            ordered_log: Mutex::new(Vec::new()),
            interleave_hook: Mutex::new(None),
            read_hook: Mutex::new(None),
        }
    }

    pub(crate) fn inject_failure(&self, lba_start: u64, lba_count: u64, mode: FailMode) {
        self.fail_ranges.lock().push((lba_start, lba_count, mode));
    }

    pub(crate) fn clear_failures(&self) {
        self.fail_ranges.lock().clear();
        self.fail_flush.store(false, Ordering::Release);
    }

    pub(crate) fn set_fail_flush(&self, fail: bool) {
        self.fail_flush.store(fail, Ordering::Release);
    }

    pub(crate) fn set_crash_after(&self, n: u32) {
        let clamped = i32::try_from(n).unwrap_or(i32::MAX);
        self.crash_remaining.store(clamped, Ordering::Release);
    }

    pub(crate) fn clear_crash(&self) {
        self.crash_remaining.store(-1, Ordering::Release);
    }

    pub(crate) fn snapshot_storage(&self) -> Vec<u8> {
        self.storage.lock().clone()
    }

    pub(crate) fn restore_storage(&self, data: &[u8]) {
        let mut storage = self.storage.lock();
        assert_eq!(
            storage.len(),
            data.len(),
            "restore_storage length mismatch"
        );
        storage.copy_from_slice(data);
    }

    /// Changes a block without anybody knowing.
    pub(crate) fn change(&self, lba: u64, f: impl FnOnce(&mut [u8])) {
        let size = self.block_size as usize;
        f(&mut self.storage.lock()[lba as usize * size..][..size]);
    }

    pub(crate) fn clear_op_log(&self) {
        self.op_log.lock().clear();
    }

    pub(crate) fn take_op_log(&self) -> Vec<DiskOp> {
        let mut log = self.op_log.lock();
        core::mem::take(&mut *log)
    }

    pub(crate) fn clear_ordered_log(&self) {
        self.ordered_log.lock().clear();
    }

    pub(crate) fn take_ordered_log(&self) -> Vec<OrderedOp> {
        let mut log = self.ordered_log.lock();
        core::mem::take(&mut *log)
    }

    pub(crate) fn set_interleave_hook<F>(&self, f: F)
    where
        F: Fn(OrderedOp) + Send + Sync + 'static,
    {
        *self.interleave_hook.lock() = Some(Arc::new(f));
    }

    pub(crate) fn clear_interleave_hook(&self) {
        *self.interleave_hook.lock() = None;
    }

    /// Runs `f` once, right after the next block is read, before the reader goes on.
    pub(crate) fn after_next_read(&self, f: impl Fn(u64) + Send + Sync + 'static) {
        *self.read_hook.lock() = Some(Arc::new(f));
    }

    fn has_injected_failure(&self, lba: u64, mode: FailMode) -> bool {
        let ranges = self.fail_ranges.lock();
        for &(start, count, m) in ranges.iter() {
            if m == mode && lba >= start && lba < start.saturating_add(count) {
                return true;
            }
        }
        false
    }

    fn consume_crash_budget(&self) -> ExofsResult<()> {
        loop {
            let cur = self.crash_remaining.load(Ordering::Acquire);
            if cur < 0 {
                return Ok(());
            }
            if cur == 0 {
                return Err(ExofsError::IoError);
            }
            if self
                .crash_remaining
                .compare_exchange_weak(cur, cur - 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(());
            }
        }
    }
}

impl BlockDevice for MockBlockDevice {
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
        let block_size = self.block_size as usize;
        if buf.len() != block_size {
            return Err(ExofsError::InvalidArgument);
        }
        if self.has_injected_failure(lba, FailMode::FailRead) {
            return Err(ExofsError::IoError);
        }
        let start = lba as usize * block_size;
        let end = start.saturating_add(block_size);
        let storage = self.storage.lock();
        if end > storage.len() {
            return Err(ExofsError::IoError);
        }
        buf.copy_from_slice(&storage[start..end]);
        drop(storage);
        let hook = self.read_hook.lock().take();
        if let Some(f) = hook {
            f(lba);
        }
        Ok(())
    }

    fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
        let block_size = self.block_size as usize;
        if buf.len() != block_size {
            return Err(ExofsError::InvalidArgument);
        }
        if self.has_injected_failure(lba, FailMode::FailWrite) {
            return Err(ExofsError::IoError);
        }
        self.consume_crash_budget()?;
        let start = lba as usize * block_size;
        let end = start.saturating_add(block_size);
        let mut storage = self.storage.lock();
        if end > storage.len() {
            return Err(ExofsError::IoError);
        }
        storage[start..end].copy_from_slice(buf);
        drop(storage);
        self.op_log.lock().push(DiskOp::Write(lba));
        let data = buf.to_vec();
        self.ordered_log
            .lock()
            .push(OrderedOp::Write(lba, data.clone()));
        let hook = self.interleave_hook.lock().clone();
        if let Some(f) = hook {
            f(OrderedOp::Write(lba, data));
        }
        Ok(())
    }

    fn block_size(&self) -> u32 {
        self.block_size
    }

    fn total_blocks(&self) -> u64 {
        self.storage.lock().len() as u64 / self.block_size as u64
    }

    fn flush(&self) -> ExofsResult<()> {
        if self.fail_flush.load(Ordering::Acquire) {
            return Err(ExofsError::IoError);
        }
        self.consume_crash_budget()?;
        self.op_log.lock().push(DiskOp::Flush);
        self.ordered_log.lock().push(OrderedOp::Flush);
        let hook = self.interleave_hook.lock().clone();
        if let Some(f) = hook {
            f(OrderedOp::Flush);
        }
        Ok(())
    }
}

pub(crate) fn reset_state() {
    // flush_all_force: in tests, we want to clear the cache without errors
    // even if dirty entries exist (no real disk to synchronize).
    BLOB_CACHE.flush_all_force();
    OBJECT_TABLE.reset_all();
    OBJECT_STORE.reset_all();
    virtio_adapter::clear_global_disk_for_test();
}

/// Damages every entry of the first block of a catalog: no content can be proved any more.
pub(crate) fn spoil_entries(first_block: &mut [u8]) {
    first_block[72..].iter_mut().for_each(|byte| *byte ^= 0x5A);
}

/// Turns the first block of a catalog into one of a system with another version: its checksum is good.
pub(crate) fn as_version(first_block: &mut [u8], version: u16) {
    first_block[4..6].copy_from_slice(&version.to_le_bytes());
    let length = u64::from_le_bytes(first_block[32..40].try_into().unwrap()) as usize;
    let mut hasher = blake3::Hasher::new();
    hasher.update(&first_block[..40]);
    hasher.update(&first_block[72..length]);
    first_block[40..72].copy_from_slice(hasher.finalize().as_bytes());
}

/// Uses a disk of an earlier start.
pub(crate) fn use_disk(device: Arc<MockBlockDevice>) {
    virtio_adapter::set_global_disk_for_test(device);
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

/// Same as `open_path`, for paths that may be refused: descriptor or negative errno.
pub(crate) fn try_open_path(path: &str, flags: u32) -> i64 {
    ready_tree();
    open_as(path, flags)
}

/// `unlink`, or `rmdir` for a folder: 0 or a negative errno.
pub(crate) fn delete_path(path: &str) -> i64 {
    ready_tree();
    match fs_unlink(path.as_bytes(), HELPER_PID) {
        Err(FsBridgeError::IsDir) => bridge_result(fs_rmdir(path.as_bytes(), HELPER_PID)),
        other => bridge_result(other),
    }
}

/// A new file, open for reading and writing.
pub(crate) fn create_path(path: &str) -> u32 {
    open_path(path, open_flags::O_RDWR | open_flags::O_CREAT)
}

/// Makes the folder if it is not there, and opens it.
pub(crate) fn open_dir(path: &str) -> u32 {
    make_parents(&alloc::format!("{path}/"));
    open_path(path, open_flags::O_RDONLY)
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

/// Everything changed so far is on the disk, as after `sync`.
pub(crate) fn save() {
    crate::fs::exofs::epoch::epoch_barriers::register_nvme_flush_fn(virtio_adapter::flush_global_disk);
    save_now().expect("save");
}

pub(crate) fn readdir_fd(fd: u32, buf_len: usize) -> Vec<u8> {
    let mut out = alloc::vec![0u8; buf_len];
    let rc = bridge_result(fs_getdents64(fd, out.as_mut_ptr() as u64, buf_len, HELPER_PID));
    assert!(rc >= 0, "readdir failed: {rc}");
    out.truncate(rc as usize);
    out
}

/// Parses a readdir buffer into a list of (name, d_type).
pub(crate) fn parse_dirents(buf: &[u8]) -> Vec<(alloc::string::String, u8)> {
    use crate::syscall::fs_bridge::DIRENT64_HEADER_SIZE as HEADER_SIZE;
    let mut out = alloc::vec::Vec::new();
    let mut off = 0usize;
    while off.saturating_add(HEADER_SIZE) <= buf.len() {
        let reclen = u16::from_le_bytes([buf[off + 16], buf[off + 17]]) as usize;
        if reclen == 0 || off.saturating_add(reclen) > buf.len() {
            break;
        }
        let dtype = buf[off + 18];
        let name_start = off + HEADER_SIZE;
        let name_end = buf[name_start..off + reclen]
            .iter()
            .position(|&b| b == 0)
            .map(|p| name_start + p)
            .unwrap_or(off + reclen);
        out.push((
            alloc::string::String::from_utf8_lossy(&buf[name_start..name_end]).into_owned(),
            dtype,
        ));
        off = off.saturating_add(reclen);
    }
    out
}
