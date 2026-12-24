extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use spin::Mutex;

use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::rights::{RIGHT_CREATE, RIGHT_LIST, RIGHT_READ, RIGHT_WRITE};
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use crate::fs::exofs::storage::virtio_adapter;
use crate::fs::exofs::syscall::object_create::sys_exofs_object_create;
use crate::fs::exofs::syscall::object_delete::sys_exofs_object_delete;
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::fs::exofs::syscall::object_open::{sys_exofs_object_open, OpenArgs};
use crate::fs::exofs::syscall::object_read::sys_exofs_object_read;
use crate::fs::exofs::syscall::object_store::OBJECT_STORE;
use crate::fs::exofs::syscall::object_write::sys_exofs_object_write;
use crate::fs::exofs::syscall::open_by_path::sys_exofs_open_by_path;
use crate::fs::exofs::syscall::readdir::sys_exofs_readdir;
use crate::fs::exofs::syscall::validation::EXOFS_PATH_MAX;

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

fn path_bytes(path: &str) -> Vec<u8> {
    let mut out = alloc::vec![0u8; EXOFS_PATH_MAX];
    let raw = path.as_bytes();
    let copy_len = raw.len().min(EXOFS_PATH_MAX.saturating_sub(1));
    out[..copy_len].copy_from_slice(&raw[..copy_len]);
    out
}

/// Same as `open_path`, for paths that may be refused: descriptor or negative errno.
pub(crate) fn try_open_path(path: &str, flags: u32) -> i64 {
    let bytes = path_bytes(path);
    sys_exofs_object_open(bytes.as_ptr() as u64, bytes.len() as u64, flags as u64, 0, 0, 0)
}

/// `SYS_EXOFS_OBJECT_DELETE`: 0 or a negative errno.
pub(crate) fn delete_path(path: &str) -> i64 {
    let bytes = path_bytes(path);
    sys_exofs_object_delete(bytes.as_ptr() as u64, bytes.len() as u64, 0, 0, 0, 0)
}

pub(crate) fn open_path(path: &str, flags: u32) -> u32 {
    let bytes = path_bytes(path);
    let mut fd = 0u32;
    let args = OpenArgs {
        flags,
        mode: 0o644,
        epoch_id: 0,
        owner_uid: 0,
        size_hint: 0,
        _reserved: [0u64; 2],
    };
    let rc = sys_exofs_object_open(
        bytes.as_ptr() as u64,
        bytes.len() as u64,
        flags as u64,
        (&mut fd as *mut u32) as u64,
        (&args as *const OpenArgs) as u64,
        (RIGHT_READ | RIGHT_WRITE) as u64,
    );
    assert!(rc >= 0, "open failed: {rc}");
    fd
}

/// `SYS_EXOFS_OBJECT_CREATE` of a file, open for reading and writing.
pub(crate) fn create_path(path: &str) -> u32 {
    let bytes = path_bytes(path);
    let mut out = [0u64; 11]; // Room for a `CreateResult`, its descriptor first.
    let out_ptr = out.as_mut_ptr() as u64;
    let flags = open_flags::O_RDWR as u64;
    let rc = sys_exofs_object_create(bytes.as_ptr() as u64, bytes.len() as u64, flags, out_ptr, 0, 0);
    assert!(rc >= 0, "create failed: {rc}");
    out[0] as u32
}

pub(crate) fn open_path_atomic(path: &str, flags: u32) -> u32 {
    let bytes = path_bytes(path);
    let rc = sys_exofs_open_by_path(
        bytes.as_ptr() as u64,
        flags as u64,
        0o644,
        0,
        0,
        (RIGHT_READ | RIGHT_WRITE) as u64,
    );
    assert!(rc >= 0, "open_by_path failed: {rc}");
    rc as u32
}

pub(crate) fn write_at(fd: u32, data: &[u8], offset: u64) -> usize {
    let rc = try_write_at(fd, data, offset);
    assert!(rc >= 0, "write failed: {rc}");
    rc as usize
}

/// Bytes written, or a negative errno.
pub(crate) fn try_write_at(fd: u32, data: &[u8], offset: u64) -> i64 {
    sys_exofs_object_write(
        fd as u64,
        data.as_ptr() as u64,
        data.len() as u64,
        offset,
        0,
        RIGHT_WRITE as u64,
    )
}

pub(crate) fn read_at(fd: u32, count: usize, offset: u64) -> Vec<u8> {
    let mut out = alloc::vec![0u8; count];
    let rc = sys_exofs_object_read(
        fd as u64,
        out.as_mut_ptr() as u64,
        count as u64,
        offset,
        0,
        RIGHT_READ as u64,
    );
    assert!(rc >= 0, "read failed: {rc}");
    out.truncate(rc as usize);
    out
}

pub(crate) fn close_fd(fd: u32) {
    assert!(OBJECT_TABLE.close(fd), "close failed for fd {fd}");
}

use crate::fs::exofs::syscall::object_create::CreateArgs;

/// Opens or creates a DIRECTORY object (kind=1) and returns its fd.
/// Required for readdir — open_rdwr creates an ordinary file (kind=0).
/// sys_exofs_object_create requires RIGHT_CREATE in cap_rights (verify_cap).
pub(crate) fn open_dir(path: &str) -> u32 {
    let bytes = path_bytes(path);
    let args = CreateArgs {
        flags: open_flags::O_RDWR | open_flags::O_CREAT,
        mode: 0o755,
        kind: 1, // ObjectKind::Directory
        _pad: [0u8; 7],
        epoch_id: 0,
        owner_uid: 0,
        initial_size: 0,
    };
    let rc = sys_exofs_object_create(
        bytes.as_ptr() as u64,
        bytes.len() as u64,
        (open_flags::O_RDWR | open_flags::O_CREAT) as u64,
        0, // out_ptr not required — fd returned directly
        (&args as *const CreateArgs) as u64,
        (RIGHT_READ | RIGHT_WRITE | RIGHT_CREATE | RIGHT_LIST) as u64,
    );
    assert!(
        rc >= 0,
        "open_dir failed for '{path}': rc={rc} (manque RIGHT_CREATE ?)"
    );
    rc as u32
}
pub(crate) fn open_rdwr(path: &str) -> u32 {
    open_path(path, open_flags::O_RDWR)
}

/// Parses a readdir buffer into a list of (name, d_type).
pub(crate) fn parse_dirents(buf: &[u8]) -> Vec<(alloc::string::String, u8)> {
    use crate::fs::exofs::syscall::readdir::HEADER_SIZE;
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

pub(crate) fn readdir_fd(fd: u32, buf_len: usize) -> Vec<u8> {
    let mut out = alloc::vec![0u8; buf_len];
    let rc = sys_exofs_readdir(
        fd as u64,
        out.as_mut_ptr() as u64,
        buf_len as u64,
        0,
        0,
        RIGHT_LIST as u64,
    );
    assert!(rc >= 0, "readdir failed: {rc}");
    out.truncate(rc as usize);
    out
}
