//! The screen that the firmware has left.

use super::super::common::*;
use crate::memory::core::PhysAddr;
use crate::process::core::pid::Pid;
use crate::syscall::numbers::*;
use crate::syscall::validation::write_user_typed;

use super::FramebufferInfoWire;
use super::arguments::claim_error_to_errno;
use super::policy::{FB_INFO_AUTHORIZED_PID, is_framebuffer_info_authorized};

pub fn sys_framebuffer_info(out_ptr: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    use core::sync::atomic::Ordering;
    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    let caller_class = crate::security::service_class_of(Pid(caller_pid));
    let caller_restrictions = crate::security::zero_trust::process_restrictions(caller_pid);
    if let Err(errno) = is_framebuffer_info_authorized(caller_pid, caller_class, caller_restrictions) {
        return errno;
    }
    // Authorize only the live fb_server; allow a restarted server to reclaim if the old owner died.
    loop {
        let authorized = FB_INFO_AUTHORIZED_PID.load(Ordering::Acquire);
        if authorized == caller_pid {
            break;
        }
        let can_claim = authorized == 0
            || crate::process::core::registry::PROCESS_REGISTRY
                .find_by_pid(Pid(authorized))
                .map(|pcb| {
                    matches!(
                        pcb.state(),
                        crate::process::core::pcb::ProcessState::Zombie
                            | crate::process::core::pcb::ProcessState::Dead
                    ) || pcb.is_exiting()
                })
                .unwrap_or(true);
        if !can_claim {
            return EACCES;
        }
        if FB_INFO_AUTHORIZED_PID
            .compare_exchange(authorized, caller_pid, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            break;
        }
    }
    stat_inc(SYS_FRAMEBUFFER_INFO);
    if out_ptr == 0 {
        return EFAULT;
    }
    let Some((phys_addr, width, height, stride_pixels, bpp, format, size_bytes)) =
        crate::arch::x86_64::framebuffer_early::user_framebuffer_info()
    else {
        return ENOENT;
    };
    crate::arch::x86_64::framebuffer_early::deactivate_for_userspace();
    if size_bytes == 0 || size_bytes > usize::MAX as u64 {
        return EINVAL;
    }

    if let Err(err) = crate::drivers::device_claims::claim_trusted_mmio_for_pid(
        PhysAddr::new(phys_addr),
        size_bytes as usize,
        caller_pid,
    ) {
        return claim_error_to_errno(err);
    }

    let info = FramebufferInfoWire {
        phys_addr,
        width,
        height,
        stride_pixels,
        bpp,
        format,
        _pad: 0,
        size_bytes,
    };
    match write_user_typed(out_ptr, info) {
        Ok(()) => 0,
        Err(_) => EFAULT,
    }
}
