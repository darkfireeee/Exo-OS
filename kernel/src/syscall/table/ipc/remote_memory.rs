//! # syscall/table/ipc/remote_memory.rs — Inter-process memory operations for privileged servers

use crate::syscall::table::common::*;
use crate::memory::core::{phys_to_virt, PhysAddr, VirtAddr};
use crate::process::core::pid::Pid;
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::security::ServiceClass;
use crate::memory::virt::vma::VmaFlags;
use crate::syscall::numbers::*;
use crate::syscall::validation::copy_to_user;

/// What a server does with the memory of another program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Work {
    Read,
    Map,
    Unmap,
    Protect,
    Share,
}

/// True if a server of `caller` may do `work` on the memory of the program `pid`, of class `target`.
///
/// The display server grants surfaces to programs and reads them; the memory server manages the regions that they
/// ask it for. Nobody touches `init`, nor the servers that keep the system safe.
fn may(caller: ServiceClass, work: Work, pid: u32, target: ServiceClass) -> bool {
    use ServiceClass::{CryptoServer, ExoShield, FbServer, InitServer, MemoryServer, NetPolicyServer};
    if pid == 1 || matches!(target, InitServer | CryptoServer | ExoShield | NetPolicyServer) {
        return false;
    }
    match work {
        Work::Read => caller == FbServer,
        Work::Map | Work::Unmap => matches!(caller, MemoryServer | FbServer),
        Work::Protect | Work::Share => caller == MemoryServer,
    }
}

/// What the areas that a server makes in a program say: it only unmaps, changes and reads those.
fn mark_of(caller: ServiceClass) -> VmaFlags {
    match caller {
        ServiceClass::FbServer => VmaFlags::BY_DISPLAY_SERVER,
        _ => VmaFlags::BY_MEMORY_SERVER,
    }
}

/// The memory that the caller may do `work` on, and the mark of its own areas.
fn target(work: Work, pid: u64) -> Result<(PinnedUserAddressSpace, VmaFlags), i64> {
    let caller = crate::security::service_class_of(Pid(current_pid_u32()));
    let pid = checked_u32_sysarg(pid)?;
    if !may(caller, work, pid, crate::security::service_class_of(Pid(pid))) {
        return Err(EPERM);
    }
    Ok((user_as_for_pid(pid)?, mark_of(caller)))
}

/// `[addr, addr + len)` as whole pages of a program.
fn pages_of(addr: u64, len: usize) -> Result<(VirtAddr, VirtAddr), i64> {
    const PAGE: u64 = crate::memory::core::PAGE_SIZE as u64;
    let size = (len as u64).checked_next_multiple_of(PAGE).filter(|&size| size != 0).ok_or(EINVAL)?;
    validate_remote_user_range(addr, len)?;
    let end = addr.checked_add(size).filter(|_| addr.is_multiple_of(PAGE)).ok_or(EINVAL)?;
    Ok((VirtAddr::new(addr), VirtAddr::new(end)))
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
    let (user_as, mark) = match target(Work::Read, target_pid) {
        Ok(found) => found,
        Err(errno) => return errno,
    };
    // `PR_SET_DUMPABLE(0)`: nobody else reads this program.
    if let Some(target_pcb) = PROCESS_REGISTRY.find_by_pid(Pid(target_pid as u32)) {
        if !target_pcb.is_dumpable() {
            return EPERM;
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
    let mut copied = 0usize;
    let mut scratch = [0u8; 2048];
    while copied < len {
        let src = remote_src + copied as u64;
        let n = {
            let _pt_guard = user_as.lock_pt();
            // Only what the caller has granted to the program.
            if user_as.with_vma(VirtAddr::new(src), |area| area.flags.contains(mark)) != Some(true) {
                return if copied == 0 { EPERM } else { copied as i64 };
            }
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

/// `exo_mem_map_pid(target_pid, hint, len, prot, flags)`: new pages in a program. Never over something.
pub fn sys_exo_mem_map_pid(target_pid: u64, hint: u64, len: u64, prot: u64, flags: u64, _a6: u64) -> i64 {
    use exo_abi::posix_consts::{MAP_ANONYMOUS, MAP_PRIVATE, MAP_SHARED};
    stat_inc(SYS_EXO_MEM_MAP_PID);
    let map = || -> Result<i64, i64> {
        let (user_as, mark) = target(Work::Map, target_pid)?;
        let len = checked_usize_sysarg(len)?;
        let prot = checked_u32_sysarg(prot)?;
        let flags = checked_u32_sysarg(flags)?;
        // `MAP_FIXED` would replace what the program has there.
        if flags & !(MAP_SHARED | MAP_PRIVATE | MAP_ANONYMOUS) as u32 != 0 {
            return Err(EINVAL);
        }
        crate::memory::virt::mmap::do_mmap_for_server(&user_as, hint, len, prot, flags, mark)
            .map(|addr| addr as i64)
            .map_err(|e| e.to_kernel_errno())
    };
    map().unwrap_or_else(|errno| errno)
}

/// `exo_mem_munmap_pid(target_pid, addr, len)`: takes back what the caller has mapped there. What the program has
/// put there itself stays.
pub fn sys_exo_mem_munmap_pid(target_pid: u64, addr: u64, len: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_EXO_MEM_MUNMAP_PID);
    let unmap = || -> Result<i64, i64> {
        let (user_as, mark) = target(Work::Unmap, target_pid)?;
        let (start, end) = pages_of(addr, checked_usize_sysarg(len)?)?;
        let mut cursor = start;
        while let Some((from, to, area, _)) = user_as.next_area(cursor, end) {
            if area.contains(mark) {
                let size = (to.as_u64() - from.as_u64()) as usize;
                crate::memory::virt::mmap::do_munmap_range_in_as(&user_as, from.as_u64(), size)
                    .map_err(|e| e.to_kernel_errno())?;
            }
            cursor = to;
        }
        Ok(0)
    };
    unmap().unwrap_or_else(|errno| errno)
}

/// `exo_mem_mprotect_pid(target_pid, addr, len, prot)`: on what the caller has mapped there.
pub fn sys_exo_mem_mprotect_pid(target_pid: u64, addr: u64, len: u64, prot: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_EXO_MEM_MPROTECT_PID);
    let protect = || -> Result<i64, i64> {
        let (user_as, mark) = target(Work::Protect, target_pid)?;
        let len = checked_usize_sysarg(len)?;
        let prot = checked_u32_sysarg(prot)?;
        let (start, end) = pages_of(addr, len)?;
        if !user_as.every_vma_in(start, end, |area| area.flags.contains(mark)) {
            return Err(EPERM);
        }
        crate::memory::virt::mmap::do_mprotect_in_as(&user_as, addr, len, prot)
            .map(|()| 0)
            .map_err(|e| e.to_kernel_errno())
    };
    protect().unwrap_or_else(|errno| errno)
}

/// `exo_mem_share(src_pid, src_addr, dst_pid, len, prot, dst_hint)`: a region that the caller has made in one
/// program, shown to another.
pub fn sys_exo_mem_share(src_pid: u64, src_addr: u64, dst_pid: u64, len: u64, prot: u64, dst_hint: u64) -> i64 {
    stat_inc(SYS_EXO_MEM_SHARE);
    let share = || -> Result<i64, i64> {
        let (src_as, mark) = target(Work::Share, src_pid)?;
        let (dst_as, _) = target(Work::Share, dst_pid)?;
        let len = checked_usize_sysarg(len)?;
        let prot = checked_u32_sysarg(prot)?;
        let (start, end) = pages_of(src_addr, len)?;
        if !src_as.every_vma_in(start, end, |area| area.flags.contains(mark)) {
            return Err(EPERM);
        }
        crate::memory::virt::mmap::do_share_range_between_as(&src_as, src_addr, &dst_as, dst_hint, len, prot, mark)
            .map(|addr| addr as i64)
            .map_err(|e| e.to_kernel_errno())
    };
    share().unwrap_or_else(|errno| errno)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ServiceClass::{CryptoServer, ExoShield, FbServer, InitServer, MemoryServer, NetPolicyServer, Unknown, VfsServer};

    const ALL: [Work; 5] = [Work::Read, Work::Map, Work::Unmap, Work::Protect, Work::Share];

    #[test]
    fn each_server_only_has_what_it_uses() {
        for (caller, has) in [
            (MemoryServer, &[Work::Map, Work::Unmap, Work::Protect, Work::Share][..]),
            (FbServer, &[Work::Read, Work::Map, Work::Unmap][..]),
            (ExoShield, &[][..]),
            (VfsServer, &[][..]),
            (Unknown, &[][..]),
        ] {
            for work in ALL {
                assert_eq!(may(caller, work, 40, Unknown), has.contains(&work), "{caller:?} {work:?}");
            }
        }
    }

    /// The mark of who made an area stays with it when its rights change.
    #[test]
    fn an_area_keeps_the_mark_of_the_server_that_made_it() {
        use crate::memory::virt::vma::{ProtectBy, VmaBacking, VmaDescriptor};
        let mark = mark_of(MemoryServer);
        assert_ne!(mark, mark_of(FbServer));
        let area = VmaDescriptor::new(VirtAddr::new(0x1000), VirtAddr::new(0x3000), VmaFlags::READ | mark, crate::memory::PageFlags::USER_DATA, VmaBacking::Anonymous);
        let changed = area.flags_with(VmaFlags::WRITE, ProtectBy::Process);
        assert!(changed.contains(mark) && area.part(VirtAddr::new(0x2000), VirtAddr::new(0x3000)).flags.contains(mark));
    }

    /// No server touches `init`, nor those that keep the system safe.
    #[test]
    fn the_memory_of_init_and_of_the_security_servers_is_closed() {
        for caller in [MemoryServer, FbServer] {
            for work in ALL {
                assert!(!may(caller, work, 1, InitServer), "{caller:?} {work:?} on init");
                for (pid, target) in [(4, CryptoServer), (10, ExoShield), (12, NetPolicyServer)] {
                    assert!(!may(caller, work, pid, target), "{caller:?} {work:?} on {target:?}");
                }
            }
        }
    }
}
