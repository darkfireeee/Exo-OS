//! Files, folders, power cuts: the words of these tests.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use super::super::support::{MockBlockDevice, OrderedOp};
use super::super::test_catalog_v2_crash::{assert_store_accounting, run_crash_matrix, setup_disk};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::syscall::blob_load;
use crate::fs::exofs::syscall::epoch_commit::commit_current_epoch;
use crate::fs::exofs::syscall::object_fd::open_flags;
use crate::fs::exofs::syscall::object_store::{self, OBJECT_STORE};
use crate::syscall::fs_bridge::path_ops::resolution::{load_path_index, path_entry};
use crate::syscall::fs_bridge::{
    fs_bridge_init, fs_close, fs_mkdir, fs_open, fs_rename, fs_write, FsBridgeError,
};

pub(super) const BS: usize = 4096;
pub(super) const BLOCKS_16_MIB: usize = 4096;
pub(super) const HEAP_END: u64 = 4094;
pub(super) const DATA_START: u64 = 2048;
pub(super) const PID: u32 = 7;
const KIND_DIR: u8 = 0;

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn start() -> Arc<MockBlockDevice> {
    let dev = setup_disk(BS as u32, BLOCKS_16_MIB);
    // SAFETY: only sets the "ready" flag; no other thread runs yet.
    unsafe { fs_bridge_init() };
    boot_recovery_sequence().expect("first boot");
    dev
}

/// `len` bytes that differ in every 512-byte sector and between versions.
pub(super) fn bytes(tag: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| tag.wrapping_mul(31) ^ (i as u8) ^ ((i / 512) as u8).wrapping_mul(7) | 1)
        .collect()
}

pub(super) fn write_file(path: &str, data: &[u8]) {
    let flags = open_flags::O_RDWR | open_flags::O_CREAT | open_flags::O_TRUNC;
    let fd = fs_open(path.as_bytes(), flags, 0o644, PID).expect("open for write") as u32;
    if !data.is_empty() {
        let n = fs_write(fd, data.as_ptr() as u64, data.len(), PID).expect("write");
        assert_eq!(n as usize, data.len());
    }
    fs_close(fd, PID).expect("close");
}

/// A file that can be started.
pub(super) fn write_program(path: &str, data: &[u8]) {
    write_file(path, data);
    crate::syscall::fs_bridge::fs_chmod(path.as_bytes(), 0o755, PID).expect("chmod");
}

/// As `write_file`, but nobody asks whether the disk has room: so do the pages that programs share.
pub(super) fn write_unasked(path: &str, data: &[u8]) {
    write_file(path, &[]);
    blob_load::write_at(blob_of(path), 0, data).expect("write");
}

/// What a program gets when it creates a file. The file is there in any case.
pub(super) fn try_to_write(path: &str, data: &[u8]) -> Result<(), FsBridgeError> {
    let flags = open_flags::O_RDWR | open_flags::O_CREAT;
    let fd = fs_open(path.as_bytes(), flags, 0o644, PID).expect("open for write") as u32;
    let written = fs_write(fd, data.as_ptr() as u64, data.len(), PID);
    fs_close(fd, PID).expect("close");
    written.map(|n| assert_eq!(n as usize, data.len()))
}

pub(super) fn mkdir(path: &str) {
    fs_mkdir(path.as_bytes(), 0o755, PID).expect("mkdir");
}

pub(super) fn rename(from: &str, to: &str) {
    fs_rename(from.as_bytes(), to.as_bytes(), PID).expect("rename");
}

/// One round of the write-back thread.
pub(super) fn commit() {
    commit_current_epoch().expect("commit");
}

pub(super) fn blob_content(blob: &BlobId) -> Option<Vec<u8>> {
    match BLOB_CACHE.get(blob) {
        Some(data) => Some(data.to_vec()),
        None => object_store::load_blob_data_if_available(blob).expect("disk read"),
    }
}

/// Content seen under a name, `None` if the name does not exist.
/// A name whose data is missing is a failure, never a `None`.
pub(super) fn read(path: &str) -> Option<Vec<u8>> {
    match path_entry(path.as_bytes()) {
        Ok((blob, _)) => Some(blob_content(&blob).unwrap_or_else(|| panic!("{path}: name without data"))),
        Err(FsBridgeError::NotFound) => None,
        Err(e) => panic!("{path}: unreadable directory ({e:?})"),
    }
}

pub(super) fn names(dir: &str) -> BTreeSet<String> {
    let index = load_path_index(dir.as_bytes())
        .unwrap_or_else(|e| panic!("directory {dir} unreadable: {e:?}"));
    index
        .entries()
        .iter()
        .map(|e| String::from_utf8(e.name_bytes().to_vec()).expect("utf-8 name"))
        .collect()
}

/// The whole tree: path -> content (`None` for a directory).
pub(super) fn tree() -> BTreeMap<String, Option<Vec<u8>>> {
    // Creates the root of a blank disk, like any first access.
    path_entry(b"/").expect("root");
    let mut out = BTreeMap::new();
    let mut todo = vec![String::new()];
    while let Some(dir) = todo.pop() {
        let at = if dir.is_empty() { "/" } else { dir.as_str() };
        let index = load_path_index(at.as_bytes())
            .unwrap_or_else(|e| panic!("directory {at} unreadable: {e:?}"));
        for e in index.entries() {
            let path = format!("{dir}/{}", core::str::from_utf8(e.name_bytes()).expect("utf-8"));
            if e.kind == KIND_DIR {
                out.insert(path.clone(), None);
                todo.push(path);
            } else {
                let data = read(&path);
                assert!(data.is_some(), "{path}: listed but not found");
                out.insert(path, data);
            }
        }
    }
    out
}

/// Every block of the data area is accounted for exactly once, right after a boot. (The
/// boot itself retires the blobs of old epochs, so some blocks may be waiting.)
pub(super) fn check_blocks_after_boot() {
    assert!(OBJECT_STORE.test_accounting_snapshot().active_writes.is_empty());
    assert_store_accounting(HEAP_END, false);
}

/// Blobs on the disk, without the list of rights and dates that is always there.
pub(super) fn mapped_blobs() -> usize {
    let list = BlobId::from_bytes_blake3(b"exofs:attributes");
    let list = usize::from(object_store::lookup_mapping(&list).expect("lookup").is_some());
    OBJECT_STORE.test_accounting_snapshot().mappings.len() - list
}

pub(super) fn blob_of(path: &str) -> BlobId {
    path_entry(path.as_bytes()).expect("entry").0
}

pub(super) fn first_block_of(path: &str) -> u64 {
    object_store::lookup_mapping(&blob_of(path)).expect("lookup").expect("saved").base_lba
}

/// Runs `action` once, right after the first data block written by the next save.
pub(super) fn during_next_save(dev: &MockBlockDevice, action: impl Fn() + Send + Sync + 'static) -> Arc<AtomicBool> {
    let fired = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&fired);
    dev.set_interleave_hook(move |op| {
        if matches!(op, OrderedOp::Write(lba, _) if lba >= DATA_START)
            && !flag.swap(true, Ordering::AcqRel)
        {
            action();
        }
    });
    fired
}

/// Saves once, then checks every power cut: the tree must be exactly the one
/// before or the one after.
pub(super) fn check_every_cut(dev: &MockBlockDevice, change: impl FnOnce()) {
    commit();
    let before = tree();
    let image = dev.snapshot_storage();
    change();
    let after = tree();
    assert_ne!(before, after, "the change must be visible");
    dev.clear_ordered_log();
    commit();
    let ops = dev.take_ordered_log();
    let (mut old, mut new) = (0usize, 0usize);
    run_crash_matrix(dev, &image, &ops, BS, |model| {
        let now = tree();
        if now == before {
            old += 1;
        } else if now == after {
            new += 1;
        } else {
            let shape = |t: &BTreeMap<String, Option<Vec<u8>>>| -> Vec<String> {
                t.iter().map(|(p, d)| format!("{p}:{}", d.as_ref().map_or(0, |d| d.len()))).collect()
            };
            panic!("{model}: neither before nor after\n now {:?}\n before {:?}\n after {:?}", shape(&now), shape(&before), shape(&after));
        }
        check_blocks_after_boot();
    });
    assert!(old > 0 && new > 0, "both states must be reachable: {old} before, {new} after");
}

// ─────────────────────────────────────────────────────────────────────────────
// FS-16: the native calls see the same files as the POSIX calls
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn blob_of_fd(fd: u32) -> BlobId {
    crate::fs::exofs::syscall::object_fd::OBJECT_TABLE.blob_id_of(fd).expect("open file")
}

// ─────────────────────────────────────────────────────────────────────────────
// FS-26: programs changed while they run
// ─────────────────────────────────────────────────────────────────────────────

pub(super) type Running = alloc::sync::Arc<crate::fs::elf_loader_impl::cache::StartedProgram>;

pub(super) fn program_image(program: &Running) -> Vec<u8> {
    program.image.bytes.to_vec()
}

// ─────────────────────────────────────────────────────────────────────────────
// FS-04: sync and fsync
// ─────────────────────────────────────────────────────────────────────────────

/// `call` runs in a second thread while the first one is in the middle of a save.
/// Returns its result and the disk image at the moment it returned.
pub(super) fn call_during_a_save(
    dev: &Arc<MockBlockDevice>,
    call: impl Fn() -> Result<i64, FsBridgeError> + Send + Sync + 'static,
) -> (Result<i64, FsBridgeError>, Vec<u8>) {
    let call = Arc::new(call);
    let worker = Arc::new(spin::Mutex::new(None));
    let (w, d) = (Arc::clone(&worker), Arc::clone(dev));
    let fired = during_next_save(dev, move || {
        let (call, d) = (Arc::clone(&call), Arc::clone(&d));
        *w.lock() = Some(std::thread::spawn(move || {
            let r = call();
            (r, d.snapshot_storage())
        }));
        // Leave the other thread time to reach the call while the save is running.
        std::thread::sleep(std::time::Duration::from_millis(150));
    });
    commit();
    assert!(fired.load(Ordering::Acquire));
    let handle = worker.lock().take().expect("thread started");
    let out = handle.join().expect("thread");
    dev.clear_interleave_hook();
    out
}

// ─────────────────────────────────────────────────────────────────────────────
// FS-05: disk full
// ─────────────────────────────────────────────────────────────────────────────

/// Free blocks left in the data area.
pub(super) fn free_blocks() -> u64 {
    let snap = OBJECT_STORE.test_accounting_snapshot();
    let listed: u64 = snap.free_extents.iter().map(|&(_, n)| n).sum();
    listed + HEAP_END - snap.next_lba.max(DATA_START)
}

// ─────────────────────────────────────────────────────────────────────────────
// FS-18: files leaving the cache while they are open
// ─────────────────────────────────────────────────────────────────────────────

/// What the cache does when it needs room: everything already saved leaves it.
pub(super) fn forget_saved_content() {
    BLOB_CACHE.evict_n(BLOB_CACHE.n_entries());
}

pub(super) fn open_rw(path: &str) -> u32 {
    fs_open(path.as_bytes(), open_flags::O_RDWR, 0, PID).expect("open") as u32
}

pub(super) fn write_fd(fd: u32, data: &[u8]) {
    let n = fs_write(fd, data.as_ptr() as u64, data.len(), PID).expect("write");
    assert_eq!(n as usize, data.len());
}

/// Runs `work(0)`, `work(1)`… each in its own thread, with saves and evictions going on.
pub(super) fn together(programs: u32, work: impl Fn(u32) + Send + Sync + 'static) {
    let work = Arc::new(work);
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    let system = std::thread::spawn(move || {
        while !stopped.load(Ordering::Acquire) {
            match commit_current_epoch() {
                Ok(_) | Err(ExofsError::CommitInProgress) => {}
                Err(e) => panic!("commit: {e:?}"),
            }
            forget_saved_content();
            std::thread::yield_now();
        }
    });
    let running: Vec<_> = (0..programs)
        .map(|n| {
            let work = Arc::clone(&work);
            std::thread::spawn(move || work(n))
        })
        .collect();
    let results: Vec<_> = running.into_iter().map(|t| t.join()).collect();
    stop.store(true, Ordering::Release);
    system.join().expect("system");
    for result in results {
        result.expect("program");
    }
}
