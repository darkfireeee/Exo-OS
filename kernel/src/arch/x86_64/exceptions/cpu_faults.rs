#![allow(unused_imports, dead_code, clippy::missing_safety_doc)]
use super::frame::*;
use core::sync::atomic::Ordering;
use crate::exophoenix::recovery::Fault;

#[no_mangle]
pub unsafe extern "C" fn do_divide_error(frame: *mut ExceptionFrame) {
    // SAFETY: `frame` is a non-null pointer passed by the ASM stub, 16-byte aligned,
    // unique for this exception context. Its lifetime is guaranteed by the
    // stack frame pushed by the CPU prior to calling the handler.
    let frame = unsafe { &mut *frame };

    if frame.from_userspace() {
        queue_signal_for_current(crate::process::signal::Signal::SIGFPE, frame.rip);
        exception_return_to_user(frame);
    } else {
        kernel_fault_exception("Division par zéro kernel", frame);
    }
}

/// Handler #DB — Debug exception
#[no_mangle]
pub unsafe extern "C" fn do_debug(frame: *mut ExceptionFrame) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };

    if frame.from_userspace() {
        // It runs itself step by step (the flag TF), or asked for it: nobody else can.
        queue_signal_for_current(crate::process::signal::Signal::SIGTRAP, frame.rip);
        exception_return_to_user(frame);
    } else {
        // The kernel never asks for it: a register of the processor was damaged. What it was doing is done, and it goes on without.
        const STEP_BY_STEP: u64 = 1 << 8;
        frame.rflags &= !STEP_BY_STEP;
        // SAFETY: Ring 0. No breakpoint is used by this kernel, nor given to a program.
        unsafe { core::arch::asm!("mov dr7, {none}", "mov dr6, {none}", none = in(reg) 0u64, options(nomem, nostack, preserves_flags)) };
        crate::exophoenix::vote::something_has_failed();
        crate::arch::x86_64::terminal::debug_write("\n[ExoPhoenix] pas à pas dans le noyau : arrêté, rien n'est perdu\n".as_bytes());
    }
}

/// Handler #NMI — Non-Maskable Interrupt
///
/// NMI uses IST2 (dedicated stack independent of current stack).
/// DO NOT call code that could trigger an exception.
#[no_mangle]
pub unsafe extern "C" fn do_nmi(frame: *mut ExceptionFrame) {
    // SAFETY: `frame` is provided by the NMI interrupt stub on IST2, points
    // to a valid ExceptionFrame constructed by CPU on entry to handler.
    let frame = unsafe { &mut *frame };
    super::landing::close_the_memory_of_programs(frame);
    if crate::exophoenix::spare::handle_nmi(frame) {
        return;
    }
    let _scope = crate::arch::x86_64::smp::percpu::InterruptScope::enter();

    let has_stopped = crate::exophoenix::interrupts::answer_by_nmi();
    if crate::exophoenix::resurrection::handle_nmi(frame)
        || crate::exophoenix::stall_watch::handle_nmi(frame)
        || crate::security::exonmi::handle_nmi(frame)
        || has_stopped
    {
        return;
    }

    crate::security::exonmi::exonmi_check_idt_integrity();
}

/// Handler #BP — Breakpoint (INT3)
#[no_mangle]
pub unsafe extern "C" fn do_breakpoint(frame: *mut ExceptionFrame) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };

    if frame.from_userspace() {
        queue_signal_for_current(crate::process::signal::Signal::SIGTRAP, frame.rip);
        exception_return_to_user(frame);
    }
    // Kernel: kprobe or kernel debug
}

/// Handler #OF — Overflow (INTO)
#[no_mangle]
pub unsafe extern "C" fn do_overflow(frame: *mut ExceptionFrame) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };
    if frame.from_userspace() {
        queue_signal_for_current(crate::process::signal::Signal::SIGFPE, frame.rip);
        exception_return_to_user(frame);
    } else {
        kernel_fault_exception("Overflow kernel", frame);
    }
}

/// Handler #BR — Bound Range Exceeded
#[no_mangle]
pub unsafe extern "C" fn do_bound_range(frame: *mut ExceptionFrame) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };
    if frame.from_userspace() {
        queue_signal_for_current(crate::process::signal::Signal::SIGSEGV, frame.rip);
        exception_return_to_user(frame);
    } else {
        kernel_fault_exception("Bound Range kernel", frame);
    }
}

/// Handler #UD — Invalid Opcode
#[no_mangle]
pub unsafe extern "C" fn do_invalid_opcode(frame: *mut ExceptionFrame) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };

    if frame.from_userspace() {
        // DIAG-UD1 (bisect init termination): complete dump BEFORE delivering SIGILL —
        // rip + ripb (in-memory bytes: `0f 0b` = compiled ud2, random bytes
        // = corrupted jump #25) + stack (return address chain).
        diag_user_exception_dump(b"<UD1 ", frame, None);
        // FIX-UD-SIGILL: actually deliver SIGILL. Without this, returning to the
        // faulting RIP as-is → invalid instruction (typically server-side Rust panic
        // `ud2`) re-triggers #UD immediately → kernel livelock
        // (do_invalid_opcode loop → iretq → same opcode) freezing the entire system.
        // Like #PF/#GP, we queue SIGILL then return to Ring 3: the
        // signal is delivered (handler or termination) instead of looping.
        queue_signal_for_current(crate::process::signal::Signal::SIGILL, frame.rip);
        exception_return_to_user(frame);
    } else {
        kernel_fault_exception("Invalid Opcode kernel", frame);
    }
}

/// Handler #NM — Device Not Available (FPU lazy)
///
/// Triggered when CR0.TS=1 and a thread attempts to use the FPU.
/// scheduler/fpu/lazy.rs manages the logic — arch/ handles the exception.
#[no_mangle]
pub unsafe extern "C" fn do_device_not_avail(frame: *mut ExceptionFrame) {
    let _ = frame;

    let tcb_ptr = current_tcb_raw_checked();

    // Delegate to scheduler (RULE FPU-02 DOC3):
    //   • Clears CR0.TS (allows FPU/SIMD access).
    //   • Calls xrstor to restore current thread FPU context.
    //   • Updates fpu_loaded = true in TCB.
    // If tcb_ptr == 0 (boot / idle): simple clts without xrstor.
    // SAFETY: sched_fpu_handle_nm() is thread-safe for current CPU.
    unsafe {
        sched_fpu_handle_nm(tcb_ptr as *mut u8);
    }
}

/// Handler #DF — Double Fault
///
/// Uses IST1 (dedicated stack). If we arrive here, main kernel stack
/// is likely corrupted or overflowed.
///
/// DO NOT allocate, DO NOT acquire locks.
#[no_mangle]
pub unsafe extern "C" fn do_double_fault(frame: *mut ExceptionFrame) {
    // DIAG: unconditional raw marker on entry (#DF on IST1).
    // SAFETY: port E9, no memory side effects.
    unsafe { core::arch::asm!("out 0xE9, al", in("al") b'D', options(nomem, nostack)) };
    df_debug_write(b"\n[#DF] double fault");
    if !frame.is_null() {
        // SAFETY: frame non-null (verified); ExceptionFrame constructed by CPU
        // on IST stack of #DF, valid for reading during handler.
        let frame = unsafe { &*frame };
        df_debug_field(b" rip=0x", frame.rip);
        df_debug_field(b" cs=0x", frame.cs);
        df_debug_field(b" rsp=0x", frame.rsp);
        df_debug_field(b" rflags=0x", frame.rflags);
        df_debug_field(b" err=0x", frame.error_code);
    }
    df_debug_field(
        b" cpu=0x",
        crate::arch::x86_64::cpu::topology::current_cpu_id().0 as u64,
    );
    df_debug_write(b"\n");

    // The stack of the thread was full, or its register had a wrong address. It is as good as new from its top: nothing of
    // what the kernel had there goes on.
    // SAFETY: interrupts are off. This handler has its own stack, that nothing needs once it is left.
    let reason = unsafe {
        let landing = super::landing::Landing::current().and_then(|own| own.former());
        let landing = super::landing::Landing::in_a_program(landing);
        let fault = frame.as_ref().map_or(Fault::new("#DF kernel", 0), |frame| Fault::at("#DF kernel", frame));
        crate::exophoenix::recovery::give_up(fault, landing)
    };
    crate::exophoenix::task_kill::report_halt("#DF kernel", 0, reason);

    // NO-ALLOC RULE: this function cannot perform any allocation
    // It can only halt the CPU
    // SAFETY: unrecoverable situation — immediate halt
    crate::arch::x86_64::halt_cpu();
}

#[inline(always)]
pub fn df_debug_write(bytes: &[u8]) {
    crate::arch::x86_64::terminal::debug_write(bytes);
}

pub fn df_debug_hex64(value: u64) {
    let mut out = [0u8; 16];
    for (idx, byte) in out.iter_mut().enumerate() {
        let shift = 60 - (idx as u32 * 4);
        let nibble = ((value >> shift) & 0x0f) as u8;
        *byte = if nibble < 10 {
            b'0' + nibble
        } else {
            b'a' + (nibble - 10)
        };
    }
    df_debug_write(&out);
}

pub fn df_debug_field(label: &[u8], value: u64) {
    df_debug_write(label);
    df_debug_hex64(value);
}

/// Handler #TS — Invalid TSS
#[no_mangle]
pub unsafe extern "C" fn do_invalid_tss(frame: *mut ExceptionFrame) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };
    kernel_panic_exception("Invalid TSS", frame);
}

/// Handler #NP — Segment Not Present
#[no_mangle]
pub unsafe extern "C" fn do_segment_not_present(frame: *mut ExceptionFrame) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };
    if frame.from_userspace() {
        queue_signal_for_current(crate::process::signal::Signal::SIGBUS, frame.rip);
        exception_return_to_user(frame);
    } else {
        kernel_fault_exception("Segment Not Present kernel", frame);
    }
}

/// Handler #SS — Stack Fault
#[no_mangle]
pub unsafe extern "C" fn do_stack_fault(frame: *mut ExceptionFrame) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };
    if frame.from_userspace() {
        queue_signal_for_current(crate::process::signal::Signal::SIGSEGV, frame.rip);
        exception_return_to_user(frame);
    } else {
        kernel_fault_exception("Stack Fault kernel", frame);
    }
}

/// Handler #GP — General Protection Fault
#[no_mangle]
pub unsafe extern "C" fn do_general_protection(frame: *mut ExceptionFrame) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };

    if frame.from_userspace() {
        // DIAG-GP1 (bisect init termination): complete dump of userspace #GP.
        diag_user_exception_dump(b"<GP1 ", frame, None);
        // FIX-GP-SIGSEGV: Ring 3 #GP must deliver SIGSEGV. The old code set
        // NO signal and returned to same instruction → #GP in a
        // loop (silent livelock). Same handling as #PF/#UD.
        queue_signal_for_current(crate::process::signal::Signal::SIGSEGV, frame.rip);
        exception_return_to_user(frame);
    } else {
        kernel_fault_exception("#GP kernel", frame);
    }
}

#[no_mangle]
pub unsafe extern "C" fn do_x87_fp(frame: *mut ExceptionFrame) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };
    if frame.from_userspace() {
        queue_signal_for_current(crate::process::signal::Signal::SIGFPE, frame.rip);
        exception_return_to_user(frame);
    } else {
        kernel_fault_exception("#MF x87 kernel", frame);
    }
}

/// Handler #AC — Alignment Check
#[no_mangle]
pub unsafe extern "C" fn do_alignment_check(frame: *mut ExceptionFrame) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };
    if frame.from_userspace() {
        queue_signal_for_current(crate::process::signal::Signal::SIGBUS, frame.rip);
        exception_return_to_user(frame);
    } else {
        kernel_fault_exception("#AC kernel", frame);
    }
}

/// Handler #MC — Machine Check
///
/// Uses IST3 (dedicated stack).
/// Cannot be recovered. Immediate halt.
#[no_mangle]
pub unsafe extern "C" fn do_machine_check(_frame: *mut ExceptionFrame) {
    // SAFETY: machine check = unrecoverable hardware failure
    crate::arch::x86_64::halt_cpu();
}

/// Handler #XM — SIMD FP Exception
#[no_mangle]
pub unsafe extern "C" fn do_simd_fp(frame: *mut ExceptionFrame) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };
    if frame.from_userspace() {
        queue_signal_for_current(crate::process::signal::Signal::SIGFPE, frame.rip);
        exception_return_to_user(frame);
    } else {
        kernel_fault_exception("#XM SIMD FP kernel", frame);
    }
}

/// Handler #VE — Virtualization Exception
#[no_mangle]
pub unsafe extern "C" fn do_virtualization(frame: *mut ExceptionFrame) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };
    if frame.from_userspace() {
        queue_signal_for_current(crate::process::signal::Signal::SIGSEGV, frame.rip);
        exception_return_to_user(frame);
    } else {
        kernel_panic_exception("#VE virtualization kernel", frame);
    }
}

/// Handler #CP — Control Protection Exception (CET)
#[no_mangle]
pub unsafe extern "C" fn do_ctrl_protection(frame: *mut ExceptionFrame) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };
    crate::security::exocage::cp_handler(frame as *mut ExceptionFrame as usize, frame.error_code);

    if frame.from_userspace() {
        exception_return_to_user(frame);
    } else {
        kernel_panic_exception("#CP Control Protection kernel (post ExoCage)", frame);
    }
}
