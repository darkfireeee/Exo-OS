//! ExoFS lifecycle orchestration: mount, encrypted volume unlock, background
//! GC/writeback kthreads, VFS registration, and clean shutdown.
//!
//! Extracted from `exofs/mod.rs` so the module root stays a pure wiring facade.

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::error::ExofsError;
use crate::fs::exofs::platform::boot_trace_pair;
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::process::lifecycle::create::{create_kthread, KthreadParams};
use crate::rust_core::sync::atomic::{AtomicBool, Ordering};
use crate::scheduler::core::task::Priority;

const EXOFS_WRITEBACK_INTERVAL_NS: u64 = 5_000_000_000;

/// Kernel log macro — no-op awaiting the Ring-0 logging system.
#[allow(unused_macros)]
macro_rules! log_kernel {
    ($($arg:tt)*) => {};
}

/// Global ExoFS module state — initialized once at boot.
static EXOFS_INITIALIZED: AtomicBool = AtomicBool::new(false);

#[inline(always)]
fn fsdbg(tag: u8) {
    boot_trace_pair(b'#', tag);
}

/// Resolves any GPT ExoFS ROOT partition on the currently registered global
/// disk and returns its effective mount size in bytes, or `Ok(None)` when no
/// disk is registered.
///
/// If a GPT ExoFS ROOT partition exceeds the physical disk capacity (or
/// overflows `u64`), the global disk is unregistered before returning
/// `Err(ExofsError::InvalidSize)` so no subsequent ExoFS I/O can touch the
/// raw disk (including its GPT header/table at LBA 0..33).
pub fn prepare_mount_device() -> Result<Option<u64>, ExofsError> {
    // The key is asked for between the two: the blocks of an encrypted volume are numbered from its start.
    let found = crate::fs::exofs::storage::partition_scan::resolve_exofs_partition()
        .and_then(|_| crate::fs::exofs_hal::encrypted_disk::unlock_root());
    if let Err(err) = found {
        crate::fs::exofs_hal::virtio_adapter::unregister_global_disk();
        return Err(err);
    }
    if crate::fs::exofs_hal::virtio_adapter::has_global_disk() {
        Ok(Some(
            crate::fs::exofs_hal::virtio_adapter::default_global_disk_size_bytes(),
        ))
    } else {
        Ok(None)
    }
}

/// Initializes ExoFS at kernel boot.
pub fn exofs_init() -> Result<(), ExofsError> {
    if EXOFS_INITIALIZED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(ExofsError::AlreadyMounted);
    }

    fsdbg(b'0');
    #[cfg(target_os = "none")]
    crate::fs::exofs::cache::BLOB_CACHE
        .limit_to_memory(crate::memory::physical::stats::total_bytes() as u64);

    #[cfg(target_os = "none")]
    crate::fs::exofs_hal::root_disk::find();
    fsdbg(b'1');

    // Resolve GPT ExoFS ROOT partition if present and compute effective size
    let _mount_size = prepare_mount_device()?;
    fsdbg(b'g');

    register_storage_flush_barrier();
    fsdbg(b'2');

    // Phase 1: Boot recovery — loads catalog and restores epoch from disk slots
    boot_recovery_sequence().map_err(|_| ExofsError::RecoveryFailed)?;
    fsdbg(b'3');

    // Phase 3: process hooks
    fsdbg(b'4');
    crate::process::lifecycle::exec::register_close_exec_handles_hook(
        crate::syscall::fs_bridge::close_exec_handles_for_pid,
    );
    crate::process::core::pcb::file_table::register_fork_dup_handle_hook(
        crate::syscall::fs_bridge::dup_handle_for_fork,
    );
    crate::process::core::pcb::file_table::register_close_handle_hook(
        crate::syscall::fs_bridge::close_handle_on_exit,
    );

    // Phase 4: Background GC/writeback threads
    let gc_params = KthreadParams {
        name: "exofs-gc",
        entry: exofs_gc_kthread,
        arg: 0,
        target_cpu: 0,
        priority: Priority(130),
    };
    let _ = create_kthread(&gc_params);
    fsdbg(b'5');

    let writeback_params = KthreadParams {
        name: "exofs-writeback",
        entry: exofs_writeback_kthread,
        arg: 0,
        target_cpu: 0,
        priority: Priority(128),
    };
    let _ = create_kthread(&writeback_params);
    fsdbg(b'6');

    log_kernel!(
        "[exofs] initialisé — disk_size={} MB",
        _mount_size.unwrap_or(0) / (1024 * 1024)
    );

    Ok(())
}

/// Files changed through shared mappings: nothing else tells that they changed.
fn collect_mapped_changes() -> Result<(), ExofsError> {
    crate::syscall::fs_bridge::sync_all_shared_frames().map_err(|_| ExofsError::IoError)
}

fn exofs_gc_kthread(_arg: usize) -> ! {
    gc_backoff();

    loop {
        let current_epoch = crate::fs::exofs::syscall::epoch_commit::current_epoch();
        if current_epoch > 2 {
            let epoch_threshold = current_epoch - 2;
            let _ = crate::fs::exofs::syscall::gc_trigger::run_gc_two_phase(epoch_threshold);
        }

        if !crate::scheduler::timer::sleep_ns(EXOFS_WRITEBACK_INTERVAL_NS) {
            gc_backoff();
        }
    }
}

fn exofs_writeback_kthread(_arg: usize) -> ! {
    gc_backoff();

    loop {
        let _ = exofs_writeback_dirty();
        if !crate::scheduler::timer::sleep_ns(EXOFS_WRITEBACK_INTERVAL_NS) {
            gc_backoff();
        }
    }
}

pub(crate) fn exofs_writeback_dirty() -> Result<(), ExofsError> {
    // If a mapped file cannot be read, the others are saved before it is reported.
    let mapped = collect_mapped_changes();
    if BLOB_CACHE.has_dirty() {
        match crate::fs::exofs::syscall::epoch_commit::commit_current_epoch() {
            Ok(_) | Err(ExofsError::CommitInProgress) => {}
            Err(e) => return Err(e),
        }
    }
    mapped
}

fn gc_backoff() {
    let mut yields = 0usize;
    while yields < 128 {
        crate::syscall::fast_path::sys_sched_yield();
        yields += 1;
    }
}

fn register_storage_flush_barrier() {
    crate::fs::exofs::epoch::epoch_barriers::register_nvme_flush_fn(
        crate::fs::exofs_hal::virtio_adapter::flush_global_disk,
    );
}
