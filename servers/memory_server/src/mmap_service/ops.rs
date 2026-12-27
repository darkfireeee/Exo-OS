//! What the server asks of the kernel. The tests have their own.

use exo_syscall_abi as syscall;

pub const PAGE_SIZE: u64 = 4_096;
pub(super) const ALLOWED_PROT_MASK: u32 =
    (syscall::PROT_READ | syscall::PROT_WRITE | syscall::PROT_PHOENIX_SAFE) as u32;

/// Kernel memory-management transport abstraction.
///
/// Production bare-metal execution uses `KernelMemoryOps`; host unit tests supply
/// a deterministic mock to verify every allocation, protection, sharing, error,
/// and rollback path against the real `MemoryService` state machine.
pub trait MemoryOps {
    fn map_pid(&mut self, target_pid: u32, hint: u64, len: u64, prot: u32, flags: u64) -> i64;
    fn munmap_pid(&mut self, target_pid: u32, addr: u64, len: u64) -> i64;
    fn mprotect_pid(&mut self, target_pid: u32, addr: u64, len: u64, prot: u32) -> i64;
    fn share_range(
        &mut self,
        src_pid: u32,
        src_addr: u64,
        dst_pid: u32,
        len: u64,
        prot: u32,
        dst_hint: u64,
    ) -> i64;
}

/// Real Ring 0 syscall implementation of `MemoryOps` reserved for `memory_server`.
pub struct KernelMemoryOps;

impl MemoryOps for KernelMemoryOps {
    fn map_pid(&mut self, target_pid: u32, hint: u64, len: u64, prot: u32, flags: u64) -> i64 {
        // SAFETY: syscall reserved for `memory_server`; kernel validates target PID and maps VMA.
        unsafe {
            syscall::syscall5(
                syscall::SYS_EXO_MEM_MAP_PID,
                target_pid as u64,
                hint,
                len,
                prot as u64,
                flags,
            )
        }
    }

    fn munmap_pid(&mut self, target_pid: u32, addr: u64, len: u64) -> i64 {
        // SAFETY: syscall reserved for `memory_server`; kernel validates range and unmaps VMA.
        unsafe {
            syscall::syscall3(
                syscall::SYS_EXO_MEM_MUNMAP_PID,
                target_pid as u64,
                addr,
                len,
            )
        }
    }

    fn mprotect_pid(&mut self, target_pid: u32, addr: u64, len: u64, prot: u32) -> i64 {
        // SAFETY: syscall reserved for `memory_server`; kernel validates VMA and updates page flags.
        unsafe {
            syscall::syscall4(
                syscall::SYS_EXO_MEM_MPROTECT_PID,
                target_pid as u64,
                addr,
                len,
                prot as u64,
            )
        }
    }

    fn share_range(
        &mut self,
        src_pid: u32,
        src_addr: u64,
        dst_pid: u32,
        len: u64,
        prot: u32,
        dst_hint: u64,
    ) -> i64 {
        // SAFETY: syscall reserved for `memory_server`; kernel validates source VMA and shares frames.
        unsafe {
            syscall::syscall6(
                syscall::SYS_EXO_MEM_SHARE,
                src_pid as u64,
                src_addr,
                dst_pid as u64,
                len,
                prot as u64,
                dst_hint,
            )
        }
    }
}
