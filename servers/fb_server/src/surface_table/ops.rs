//! What the table asks of the kernel. The tests have their own.

use crate::protocol::{MAX_SURFACE_BYTES, MAX_SURFACE_HEIGHT, MAX_SURFACE_WIDTH};
use exo_syscall_abi as syscall;
use super::surface::CompositorSurface;

pub const MAX_SHM_SURFACES: usize = 8;
const PAGE_SIZE: u64 = 4096;

/// Kernel memory abstraction for surface backing buffers (mockable in host unit tests).
pub trait SurfaceOps {
    fn mmap_local(&mut self, size_bytes: u64) -> Result<u64, i64>;
    fn munmap_local(&mut self, addr: u64, size_bytes: u64) -> i64;
    fn map_remote(&mut self, owner_pid: u32, size_bytes: u64) -> Result<u64, i64>;
    fn munmap_remote(&mut self, owner_pid: u32, addr: u64, size_bytes: u64) -> i64;
    fn copy_from_pid(&mut self, owner_pid: u32, remote_src: u64, local_dst: u64, len: u64) -> i64;
    fn log(&mut self, msg: &[u8]);
}

/// Live bare-metal kernel syscall backend for `SurfaceTable`.
pub struct KernelSurfaceOps;

impl SurfaceOps for KernelSurfaceOps {
    fn mmap_local(&mut self, size_bytes: u64) -> Result<u64, i64> {
        // SAFETY: Anonymous private RW mapping (`PROT_READ | PROT_WRITE`, `MAP_PRIVATE | MAP_ANONYMOUS`).
        let rc = unsafe {
            syscall::syscall6(
                syscall::SYS_MMAP,
                0,
                size_bytes,
                3,
                0x22,
                u64::MAX,
                0,
            )
        };
        if rc > 0 {
            Ok(rc as u64)
        } else if rc < 0 {
            Err(rc)
        } else {
            Err(syscall::ENOMEM)
        }
    }

    fn munmap_local(&mut self, addr: u64, size_bytes: u64) -> i64 {
        // SAFETY: `addr` and `size_bytes` came from a paired `SYS_MMAP` call in `alloc_surface_with`.
        unsafe { syscall::syscall2(syscall::SYS_MUNMAP, addr, size_bytes) }
    }

    fn map_remote(&mut self, owner_pid: u32, size_bytes: u64) -> Result<u64, i64> {
        // SAFETY: `fb_server` is kernel-authorized in `remote_memory::caller_can_manage_target_memory`
        // to map anonymous RW surface grants into client PIDs.
        let rc = unsafe {
            syscall::syscall5(
                syscall::SYS_EXO_MEM_MAP_PID,
                owner_pid as u64,
                0,
                size_bytes,
                3,
                0x22,
            )
        };
        if rc > 0 {
            Ok(rc as u64)
        } else if rc < 0 {
            Err(rc)
        } else {
            Err(syscall::ENOMEM)
        }
    }

    fn munmap_remote(&mut self, owner_pid: u32, addr: u64, size_bytes: u64) -> i64 {
        // SAFETY: Releases a surface grant previously mapped into `owner_pid` via `SYS_EXO_MEM_MAP_PID`.
        unsafe {
            syscall::syscall3(
                syscall::SYS_EXO_MEM_MUNMAP_PID,
                owner_pid as u64,
                addr,
                size_bytes,
            )
        }
    }

    fn copy_from_pid(&mut self, owner_pid: u32, remote_src: u64, local_dst: u64, len: u64) -> i64 {
        // SAFETY: Copies `len` bytes from `owner_pid`'s validated surface grant into a bounds-checked
        // local surface or shadow destination buffer.
        unsafe {
            syscall::syscall6(
                syscall::SYS_EXO_MEM_COPY_FROM_PID,
                owner_pid as u64,
                remote_src,
                local_dst,
                len,
                0,
                0,
            )
        }
    }

    fn log(&mut self, msg: &[u8]) {
        syscall::boot_log(msg);
    }
}

pub(super) const fn init_bytes_32<const N: usize>(src: &[u8; N]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let mut i = 0usize;
    while i < N && i < 32 {
        out[i] = src[i];
        i += 1;
    }
    out
}

/// Validates surface dimensions and computes `(stride_bytes, page_aligned_size_bytes)`.
pub fn validate_surface_dimensions(width: u32, height: u32) -> Result<(u32, u64), i64> {
    if width == 0 || height == 0 || width > MAX_SURFACE_WIDTH || height > MAX_SURFACE_HEIGHT {
        return Err(syscall::EINVAL);
    }
    let stride_bytes = width.checked_mul(4).ok_or(syscall::EINVAL)?;
    let raw_bytes = (stride_bytes as u64)
        .checked_mul(height as u64)
        .ok_or(syscall::EINVAL)?;
    let aligned_bytes = raw_bytes
        .checked_add(PAGE_SIZE - 1)
        .map(|v| v & !(PAGE_SIZE - 1))
        .ok_or(syscall::EINVAL)?
        .max(PAGE_SIZE);
    if aligned_bytes > MAX_SURFACE_BYTES {
        return Err(syscall::ENOMEM);
    }
    Ok((stride_bytes, aligned_bytes))
}

#[inline]
pub fn is_console_service_class(sender_pid: u32, sender_class: u8) -> bool {
    sender_pid == 1
        || matches!(
            sender_class,
            syscall::SVC_INIT_SERVER
                | syscall::SVC_TTY_SERVER
                | syscall::SVC_FB_SERVER
                | syscall::SVC_EXOSH
                | syscall::SVC_EXO_COMPOSITOR
        )
}

#[inline]
pub(super) fn unmap_surface_slot<O: SurfaceOps>(slot: &mut CompositorSurface, ops: &mut O) {
    if slot.virt_addr != 0 && slot.buf_size_bytes != 0 {
        let _local_rc = ops.munmap_local(slot.virt_addr, slot.buf_size_bytes);
    }
    if slot.shm_handle != 0 && slot.buf_size_bytes != 0 && slot.owner_pid > 1 {
        // Tolerate `ESRCH` / `ENOENT` if the owning client already exited.
        let _remote_rc = ops.munmap_remote(slot.owner_pid, slot.shm_handle, slot.buf_size_bytes);
    }
    *slot = CompositorSurface::empty();
}
