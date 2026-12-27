//! # syscall/table/memory.rs — Memory management handlers (mmap, brk, mprotect, madvise)

use super::common::{checked_i32_sysarg, checked_u32_sysarg, checked_usize_sysarg, stat_inc};
use crate::scheduler::core::switch::make_room;
use crate::syscall::numbers::*;
use core::sync::atomic::Ordering;

// ─────────────────────────────────────────────────────────────────────────────
// Memory handlers (delegated to memory/)
// ─────────────────────────────────────────────────────────────────────────────

/// `mmap(addr, len, prot, flags, fd, off)` -> mapped address or errno.
pub fn sys_mmap(addr: u64, len: u64, prot: u64, flags: u64, fd: u64, off: u64) -> i64 {
    stat_inc(SYS_MMAP);
    // Length must be > 0 and multiple of PAGE_SIZE
    if len == 0 {
        return EINVAL;
    }
    let len = match checked_usize_sysarg(len) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let prot = match checked_u32_sysarg(prot) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let flags = match checked_u32_sysarg(flags) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let fd = match checked_i32_sysarg(fd) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let _len_pages = len.saturating_add(4095) / 4096;
    if (flags & 0x20) == 0 && fd >= 0 {
        let pid = super::common::current_pid_u32();
        return match crate::syscall::fs_bridge::fs_mmap_file(
            addr,
            len,
            prot,
            flags,
            fd as u32,
            off,
            pid,
        ) {
            Ok(va) => va as i64,
            Err(e) => e.to_kernel_errno() as i64,
        };
    }
    // Delegate to memory/virtual/mmap.rs
    match crate::memory::virt::mmap::do_mmap(addr, len, prot, flags, fd, off) {
        Ok(va) => va as i64,
        Err(e) => e.to_kernel_errno() as i64,
    }
}

/// `munmap(addr, len)`.
pub fn sys_munmap(addr: u64, len: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_MUNMAP);
    if len == 0 {
        return EINVAL;
    }
    let len = match checked_usize_sysarg(len) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match crate::memory::virt::mmap::do_munmap_in_pieces(addr, len, &|| make_room(0)) {
        Ok(_) => {
            crate::security::activity::unmapped(crate::syscall::fast_path::syscall_current_pid());
            0
        }
        Err(e) => e.to_kernel_errno() as i64,
    }
}

/// `mprotect(addr, len, prot)`.
pub fn sys_mprotect(addr: u64, len: u64, prot: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_MPROTECT);
    if len == 0 {
        return EINVAL;
    }
    let len = match checked_usize_sysarg(len) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let prot = match checked_u32_sysarg(prot) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match crate::memory::virt::mmap::do_mprotect(addr, len, prot) {
        Ok(_) => 0,
        Err(e) => e.to_kernel_errno() as i64,
    }
}

/// `madvise(addr, len, advice)` -> 0 or errno.
///
/// The others are promises that this kernel does not keep, and it says so: a library that believes that its keys are
/// wiped after a `fork` (`MADV_WIPEONFORK`), or that its stack has a guard (`MADV_GUARD_INSTALL`), does nothing else for it.
pub fn sys_madvise(addr: u64, len: u64, advice: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    use exo_abi::posix_consts::*;
    stat_inc(SYS_MADVISE);
    const PAGE: u64 = crate::memory::core::PAGE_SIZE as u64;
    // An `int` for the program.
    let forgets = match advice as u32 {
        MADV_DONTNEED => true,
        MADV_NORMAL | MADV_RANDOM | MADV_SEQUENTIAL | MADV_WILLNEED | MADV_FREE | MADV_MERGEABLE | MADV_UNMERGEABLE
        | MADV_HUGEPAGE | MADV_NOHUGEPAGE | MADV_DONTDUMP | MADV_DODUMP | MADV_COLD | MADV_PAGEOUT => false,
        _ => return EINVAL,
    };
    let size = len.checked_next_multiple_of(PAGE);
    let Some(end) = size.and_then(|size| addr.checked_add(size)).filter(|_| addr.is_multiple_of(PAGE)) else {
        return EINVAL;
    };
    if end == addr {
        return 0;
    }
    if end > crate::memory::core::layout::USER_END.as_u64() {
        return ENOMEM;
    }
    match crate::memory::virt::mmap::do_madvise(addr, end, forgets, &|| make_room(0)) {
        Ok(()) => 0,
        // As Linux says it.
        Err(crate::memory::virt::mmap::MmapError::NotMapped) => ENOMEM,
        Err(e) => e.to_kernel_errno(),
    }
}

/// `brk(addr)` -> new boundary of data segment or errno.
pub fn sys_brk(addr: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_BRK);
    match crate::memory::virt::mmap::do_brk(addr, &|| make_room(0)) {
        Ok(new_brk) => {
            sync_current_pcb_brk(new_brk);
            new_brk as i64
        }
        Err(_) => ENOMEM,
    }
}

fn sync_current_pcb_brk(new_brk: u64) {
    let tcb = crate::scheduler::core::switch::current_thread_raw();
    if tcb.is_null() {
        return;
    }

    // SAFETY: current_thread_raw() returned a non-null TCB for the running thread.
    let pid = unsafe { (*tcb).pid.0 };
    if pid == 0 {
        return;
    }

    if let Some(pcb) = crate::process::core::registry::PROCESS_REGISTRY
        .find_by_pid(crate::process::core::pid::Pid(pid))
    {
        pcb.brk_current.store(new_brk, Ordering::Release);
    }
}
