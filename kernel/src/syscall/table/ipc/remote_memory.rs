//! # syscall/table/ipc/remote_memory.rs — Inter-process memory operations for privileged servers

use crate::syscall::table::common::*;
use crate::memory::core::{phys_to_virt, PhysAddr, VirtAddr};
use crate::process::core::pid::Pid;
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::security::ServiceClass;
use crate::syscall::numbers::*;
use crate::syscall::validation::copy_to_user;

/// The servers that work on the memory of the others, as `init` has announced them. `init` may do everything.
fn caller_is_one_of(caller_pid: u32, classes: &[ServiceClass]) -> bool {
    caller_pid == 1 || classes.contains(&crate::security::service_class_of(Pid(caller_pid)))
}

fn caller_can_manage_target_memory(caller_pid: u32) -> bool {
    caller_is_one_of(caller_pid, &[ServiceClass::MemoryServer, ServiceClass::FbServer])
}

/// `FbServer` copies the images of the windows, and `ExoShield` looks at what it suspects. Nobody writes in the memory of
/// another program.
fn caller_can_read_target_memory(caller_pid: u32) -> bool {
    caller_is_one_of(caller_pid, &[ServiceClass::FbServer, ServiceClass::ExoShield])
}

struct PinnedUserAddressSpace {
    ptr: *const crate::memory::virt::UserAddressSpace,
}

impl core::ops::Deref for PinnedUserAddressSpace {
    type Target = crate::memory::virt::UserAddressSpace;

    #[inline]
    fn deref(&self) -> &Self::Target {
        // SAFETY: `pin_remote()` keeps `UserAddressSpace` alive until `Drop`.
        unsafe { &*self.ptr }
    }
}

impl Drop for PinnedUserAddressSpace {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: paired with `pin_remote()` in `user_as_for_pid`.
        unsafe { &*self.ptr }.unpin_remote();
    }
}

fn user_as_for_pid(pid: u32) -> Result<PinnedUserAddressSpace, i64> {
    if pid == 0 {
        return Err(EINVAL);
    }
    PROCESS_REGISTRY
        .with_pinned_pid(Pid(pid), |pcb| {
            let _as_guard = pcb.as_lock.lock();
            let as_ptr = pcb.address_space_ptr();
            if as_ptr.is_null() {
                return Err(ENOMEM);
            }
            let ptr = as_ptr as *const crate::memory::virt::UserAddressSpace;
            // SAFETY: `pcb` is pinned in `PROCESS_REGISTRY` and `as_lock`
            // prevents `exec()` from swapping `pcb.address_space` until we pin it.
            unsafe { &*ptr }.pin_remote();
            Ok(PinnedUserAddressSpace { ptr })
        })
        .ok_or(ENOENT)?
}

fn validate_remote_user_range(addr: u64, len: usize) -> Result<(), i64> {
    if len == 0 {
        return Ok(());
    }
    if addr == 0 {
        return Err(EFAULT);
    }
    let end = addr.checked_add(len as u64).ok_or(EFAULT)?;
    if end > crate::syscall::validation::USER_ADDR_MAX {
        return Err(EFAULT);
    }
    Ok(())
}

fn remote_user_phys(
    user_as: &crate::memory::virt::UserAddressSpace,
    addr: u64,
) -> Result<(u64, usize), i64> {
    use crate::memory::virt::page_table::{PageTableWalker, WalkResult};

    let walker = PageTableWalker::new(user_as.pml4_phys());
    let virt = VirtAddr::new(addr);
    let (entry, level) = match walker.walk_read(virt) {
        WalkResult::Leaf { entry, level } | WalkResult::HugePage { entry, level } => (entry, level),
        _ => return Err(EFAULT),
    };
    if !entry.is_user() {
        return Err(EFAULT);
    }
    let page_size = level.page_size();
    let offset = (addr as usize) & (page_size - 1);
    Ok((
        entry.phys_addr().as_u64() + offset as u64,
        page_size - offset,
    ))
}

/// `exo_mem_copy_from_pid(target_pid, remote_src, local_dst, len, flags)`.
///
/// Reserved for root servers that must serve IPC requests with
/// pointers belonging to the client. The local buffer is always copied via
/// `copy_to_user`; the remote buffer is translated via the PML4 of the target PID.
pub fn sys_exo_mem_copy_from_pid(
    target_pid: u64,
    remote_src: u64,
    local_dst: u64,
    len: u64,
    flags: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_EXO_MEM_COPY_FROM_PID);
    if flags != 0 {
        return EINVAL;
    }
    let caller_pid = current_pid_u32();
    if !caller_can_read_target_memory(caller_pid) {
        return EPERM;
    }
    let target_pid = match checked_u32_sysarg(target_pid) {
        Ok(v) => v,
        Err(e) => return e,
    };
    // FIX-25: Enforce `PR_SET_DUMPABLE(0)` (`NO_DUMP`) on non-privileged cross-process reads.
    if caller_pid != 1 && caller_pid != target_pid {
        if let Some(target_pcb) = PROCESS_REGISTRY.find_by_pid(Pid(target_pid)) {
            if !target_pcb.is_dumpable() {
                let caller_class = crate::security::service_class_of(Pid(caller_pid));
                if caller_class != crate::security::ServiceClass::ExoShield {
                    return EPERM;
                }
                crate::security::exoledger::exo_ledger_append(
                    crate::security::exoledger::ActionTag::Custom {
                        tag: 0x5343_414E, // "SCAN"
                        data: ((caller_pid as u64) << 32) | (target_pid as u64),
                    },
                );
            }
        }
    }
    let len = match checked_usize_sysarg(len) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if let Err(e) = validate_remote_user_range(remote_src, len) {
        return e;
    }
    if let Err(e) = validate_remote_user_range(local_dst, len) {
        return e;
    }
    let user_as = match user_as_for_pid(target_pid) {
        Ok(v) => v,
        Err(e) => return e,
    };

    let mut copied = 0usize;
    let mut scratch = [0u8; 2048];
    while copied < len {
        let src = remote_src + copied as u64;
        let n = {
            let _pt_guard = user_as.lock_pt();
            let (phys, page_avail) = match remote_user_phys(&user_as, src) {
                Ok(v) => v,
                Err(e) => return if copied == 0 { e } else { copied as i64 },
            };
            let n = (len - copied).min(page_avail).min(scratch.len());
            let src_ptr = phys_to_virt(PhysAddr::new(phys)).as_u64() as *const u8;
            // SAFETY: `remote_user_phys` validated the target PID translation under
            // `user_as.lock_pt()`, preventing concurrent unmap/free during copy.
            unsafe {
                core::ptr::copy_nonoverlapping(src_ptr, scratch.as_mut_ptr(), n);
            }
            n
        };
        if copy_to_user((local_dst + copied as u64) as *mut u8, scratch.as_ptr(), n).is_err() {
            return if copied == 0 { EFAULT } else { copied as i64 };
        }
        copied += n;
    }
    copied as i64
}

/// `exo_mem_map_pid(target_pid, hint, len, prot, flags)` reserved for memory_server.
pub fn sys_exo_mem_map_pid(
    target_pid: u64,
    hint: u64,
    len: u64,
    prot: u64,
    flags: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_EXO_MEM_MAP_PID);
    let caller_pid = current_pid_u32();
    if !caller_can_manage_target_memory(caller_pid) {
        return EPERM;
    }
    let target_pid = match checked_u32_sysarg(target_pid) {
        Ok(v) => v,
        Err(e) => return e,
    };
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
    let user_as = match user_as_for_pid(target_pid) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match crate::memory::virt::mmap::do_mmap_for_server(&user_as, hint, len, prot, flags) {
        Ok(addr) => addr as i64,
        Err(e) => e.to_kernel_errno() as i64,
    }
}

/// `exo_mem_munmap_pid(target_pid, addr, len)` reserved for memory_server.
pub fn sys_exo_mem_munmap_pid(
    target_pid: u64,
    addr: u64,
    len: u64,
    _a4: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_EXO_MEM_MUNMAP_PID);
    let caller_pid = current_pid_u32();
    if !caller_can_manage_target_memory(caller_pid) {
        return EPERM;
    }
    let target_pid = match checked_u32_sysarg(target_pid) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let len = match checked_usize_sysarg(len) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if len == 0 {
        return EINVAL;
    }
    if let Err(e) = validate_remote_user_range(addr, len) {
        return e;
    }
    let user_as = match user_as_for_pid(target_pid) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match crate::memory::virt::mmap::do_munmap_range_in_as(&user_as, addr, len) {
        Ok(()) => 0,
        Err(e) => e.to_kernel_errno() as i64,
    }
}

/// `exo_mem_mprotect_pid(target_pid, addr, len, prot)` reserved for memory_server.
pub fn sys_exo_mem_mprotect_pid(
    target_pid: u64,
    addr: u64,
    len: u64,
    prot: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_EXO_MEM_MPROTECT_PID);
    let caller_pid = current_pid_u32();
    if !caller_can_manage_target_memory(caller_pid) {
        return EPERM;
    }
    let target_pid = match checked_u32_sysarg(target_pid) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let len = match checked_usize_sysarg(len) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let prot = match checked_u32_sysarg(prot) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let user_as = match user_as_for_pid(target_pid) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match crate::memory::virt::mmap::do_mprotect_in_as(&user_as, addr, len, prot) {
        Ok(()) => 0,
        Err(e) => e.to_kernel_errno() as i64,
    }
}

/// `exo_mem_share(src_pid, src_addr, dst_pid, len, prot, dst_hint)` reserved for privileged servers.
pub fn sys_exo_mem_share(
    src_pid: u64,
    src_addr: u64,
    dst_pid: u64,
    len: u64,
    prot: u64,
    dst_hint: u64,
) -> i64 {
    stat_inc(SYS_EXO_MEM_SHARE);
    let caller_pid = current_pid_u32();
    if !caller_can_manage_target_memory(caller_pid) {
        return EPERM;
    }
    let src_pid = match checked_u32_sysarg(src_pid) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let dst_pid = match checked_u32_sysarg(dst_pid) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let len = match checked_usize_sysarg(len) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let prot = match checked_u32_sysarg(prot) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let src_as = match user_as_for_pid(src_pid) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let dst_as = match user_as_for_pid(dst_pid) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match crate::memory::virt::mmap::do_share_range_between_as(
        &src_as, src_addr, &dst_as, dst_hint, len, prot,
    ) {
        Ok(addr) => addr as i64,
        Err(e) => e.to_kernel_errno() as i64,
    }
}

/// `exo_mem_revoke(target_pid, addr, len)` reserved for privileged servers.
pub fn sys_exo_mem_revoke(
    target_pid: u64,
    addr: u64,
    len: u64,
    _a4: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_EXO_MEM_REVOKE);
    let caller_pid = current_pid_u32();
    if !caller_can_manage_target_memory(caller_pid) {
        return EPERM;
    }
    let target_pid = match checked_u32_sysarg(target_pid) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let len = match checked_usize_sysarg(len) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if len == 0 {
        return EINVAL;
    }
    if let Err(e) = validate_remote_user_range(addr, len) {
        return e;
    }
    let user_as = match user_as_for_pid(target_pid) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match crate::memory::virt::mmap::do_munmap_range_in_as(&user_as, addr, len) {
        Ok(()) => 0,
        Err(e) => e.to_kernel_errno() as i64,
    }
}
