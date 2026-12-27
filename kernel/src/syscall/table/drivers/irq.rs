//! Interrupts, and those that a device sends as messages.

use super::super::common::*;
use crate::arch::x86_64::irq::{irq_error_to_errno, parse_irq_source_kind, IrqOwnerPid, IrqVector};
use crate::syscall::numbers::*;

use crate::drivers::device_claims::{caller_is_ps2_driver, may_listen, ps2_keyboard_vector};
use super::arguments::{
    irq_endpoint, msi_error_to_errno, normalize_driver_irq, parse_irq_ack_result,
};

/// Canonical GI-03 ABI.
/// Kernel register encoding:
/// `sys_irq_register(irq, endpoint_lo, endpoint_hi, source_kind, bdf_raw, has_bdf)`.
/// `endpoint_lo = pid | (chan_idx << 32)`, `endpoint_hi = generation | (_pad << 32)`.
pub fn sys_irq_register(
    irq: u64,
    endpoint: u64,
    _reserved: u64,
    source_kind: u64,
    bdf_raw: u64,
    has_bdf: u64,
) -> i64 {
    stat_inc(SYS_IRQ_REGISTER);

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    let source_kind = match parse_irq_source_kind(source_kind) {
        Some(kind) => kind,
        None => return EINVAL,
    };
    let vector = match normalize_driver_irq(irq, source_kind) {
        Ok(vector) => vector,
        Err(errno) => return errno,
    };

    if !may_listen(caller_pid, vector.as_u8()) {
        return EPERM;
    }

    let endpoint = match irq_endpoint(endpoint, caller_pid) {
        Ok(endpoint) => endpoint,
        Err(errno) => return errno,
    };

    let bdf = if has_bdf != 0 { Some(bdf_raw) } else { None };

    match crate::arch::x86_64::irq::sys_irq_register(vector, endpoint, source_kind, bdf) {
        Ok(reg_id) => {
            crate::drivers::set_interrupt_line_for_pid(caller_pid, true);
            if vector.as_u8() == ps2_keyboard_vector() && caller_is_ps2_driver(caller_pid) {
                crate::arch::x86_64::terminal::handoff_keyboard_to_ring1();
                // Promote PS/2 hardware IRQ driver to interactive RT RoundRobin so
                // 16-byte controller FIFOs never overflow behind heavy CFS/GUI draws.
                let tcb_ptr = crate::scheduler::core::switch::current_thread_raw();
                if !tcb_ptr.is_null() {
                    let _irq = crate::scheduler::core::preempt::IrqGuard::new();
                    // SAFETY: `tcb_ptr` is the currently executing thread (`!is_queued()`).
                    let tcb = unsafe { &mut *tcb_ptr };
                    if !tcb.is_queued() {
                        tcb.policy = crate::scheduler::core::task::SchedPolicy::RoundRobin;
                        tcb.priority = crate::scheduler::core::task::Priority(40);
                    }
                }
            }
            reg_id as i64
        }
        Err(err) => irq_error_to_errno(err),
    }
}

/// Canonical GI-03 ABI:
/// `sys_irq_ack(irq, reg_id, reserved, wave_gen, result)`.
pub fn sys_irq_ack(
    irq: u64,
    reg_id: u64,
    _reserved: u64,
    wave_gen: u64,
    result_raw: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_IRQ_ACK);
    if irq > u8::MAX as u64 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    let vector = IrqVector(irq as u8);
    if !vector.is_valid() {
        return EINVAL;
    }

    let result = match parse_irq_ack_result(result_raw) {
        Some(result) => result,
        None => return EINVAL,
    };

    match crate::arch::x86_64::irq::ack_irq(
        vector,
        reg_id,
        IrqOwnerPid(caller_pid),
        wave_gen,
        result,
    ) {
        Ok(()) => 0,
        Err(err) => irq_error_to_errno(err),
    }
}

/// ABI GI-03 : `sys_msi_alloc(count)`.
pub fn sys_msi_alloc(count: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_MSI_ALLOC);

    if count == 0 || count > u16::MAX as u64 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    match crate::drivers::sys_msi_alloc_for_pid(caller_pid, count as u16) {
        Ok(handle) => handle as i64,
        Err(err) => msi_error_to_errno(err),
    }
}

/// ABI GI-03 : `sys_msi_config(handle, vector_idx)`.
pub fn sys_msi_config(handle: u64, vector_idx: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_MSI_CONFIG);

    if vector_idx > u16::MAX as u64 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    match crate::drivers::sys_msi_config_for_pid(caller_pid, handle, vector_idx as u16) {
        Ok(_vector) => 0,
        Err(err) => msi_error_to_errno(err),
    }
}

/// ABI GI-03 : `sys_msi_free(handle)`.
pub fn sys_msi_free(handle: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_MSI_FREE);

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    match crate::drivers::sys_msi_free_for_pid(caller_pid, handle) {
        Ok(()) => 0,
        Err(err) => msi_error_to_errno(err),
    }
}
