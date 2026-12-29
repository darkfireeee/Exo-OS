#![allow(unused_imports, dead_code)]
use core::sync::atomic::{AtomicU64, Ordering};
use crate::arch::x86_64::read_cr2;
use crate::arch::x86_64::smp::kernel_lock::kernel_lock_enter;
use super::landing::Landing;
use crate::exophoenix::recovery::Fault;

// ── C ABI Bridges to Scheduler (RULE FPU-02 + RULE IPI-01 DOC3) ─────────
//
// arch/ cannot import scheduler/ directly (to avoid Rust crate-level dependency
// cycle). The functions below are exported by the
// scheduler via `#[no_mangle] pub unsafe extern "C"` and resolved at link
// time.
//
// sched_fpu_handle_nm   — scheduler/fpu/lazy.rs     — #NM handler (lazy FPU)
extern "C" {
    /// Handles the #NM (Device Not Available) exception for current TCB.
    /// Clears CR0.TS and restores FPU context via xrstor.
    /// `tcb_ptr` = GS:[0x20] (current_tcb). If null → simple clts.
    pub fn sched_fpu_handle_nm(tcb_ptr: *mut u8);
    /// Bridge arch/ → process/: signal delivery upon Ring 3 exception return.
    /// `tcb_ptr` = GS:[0x20], `excframe` = current &mut ExceptionFrame.
    pub fn proc_signal_on_exception_return(tcb_ptr: *mut u8, excframe: *mut u8);
}

// ── Exception Frame ─────────────────────────────────────────────────────────

/// Registers saved by CPU + stub ASM during an exception
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct ExceptionFrame {
    // Registers saved by ASM stub (caller-saved)
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rbp: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rbx: u64,
    pub rax: u64,

    // Pushed by stub or CPU depending on the exception
    pub error_code: u64,

    // Pushed automatically by CPU
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64, // Present only if privilege level changed
    pub ss: u64,  // Same
}

impl ExceptionFrame {
    /// Returns `true` if exception came from Ring 3 (userspace)
    #[inline(always)]
    pub fn from_userspace(&self) -> bool {
        (self.cs & 3) == 3
    }

    /// Returns `true` if exception came from kernel (Ring 0)
    #[inline(always)]
    pub fn from_kernel(&self) -> bool {
        (self.cs & 3) == 0
    }
}

// ── Exception Rust Handlers ────────────────────────────────────────────────

#[inline(always)]
pub fn current_tcb_raw_checked() -> u64 {
    // SAFETY: the entry of the interrupt has used the area of this processor already.
    if crate::arch::x86_64::smp::percpu::has_areas() { unsafe { crate::arch::x86_64::smp::percpu::read_current_tcb() } } else { 0 }
}

#[inline(always)]
pub fn current_cpu_id_checked() -> u32 {
    if crate::arch::x86_64::smp::percpu::has_areas() { crate::arch::x86_64::smp::percpu::current_cpu_id() } else { 0 }
}

/// Return to userspace after exception from Ring 3
///
/// ## RULE SIGNAL-01 (DOC1)
/// Orchestration point for signals after preemption or exception.
/// Checks `signal_pending` in TCB and orchestrates delivery.
/// Actual delivery is delegated to `process::signal::delivery`.
pub fn exception_return_to_user_inner(frame: &mut ExceptionFrame, allow_resched: bool) {
    let tcb_ptr = current_tcb_raw_checked();
    if tcb_ptr == 0 {
        return;
    }
    // SAFETY: proc_signal_on_exception_return thread-safe; excluded by implicit cli in handler.
    unsafe {
        proc_signal_on_exception_return(
            tcb_ptr as *mut u8,
            frame as *mut ExceptionFrame as *mut u8,
        );
    }
    check_return_address(frame);

    if allow_resched {
        // Timer/IPI IRQs only assert NEED_RESCHED. Ring 3 return is the
        // stable point where switching to another thread is possible, keeping the
        // exception frame on the preempted thread's kernel stack.
        // SAFETY: called at IRQ return, stable preemption point; the exception
        // frame stays on the preempted thread's kernel stack during switch.
        unsafe {
            let _ = crate::scheduler::core::switch::schedule_current_if_needed();
        }
    }
}

/// The last look before `iretq`, that would fault in the kernel with the registers of the program.
#[inline]
pub fn check_return_address(frame: &mut ExceptionFrame) {
    if frame.from_userspace() && !crate::arch::x86_64::syscall::is_user_return_addr(frame.rip) {
        frame.rip = 0;
    }
}

/// Goes back to a program from an interrupt that has not taken the kernel: it is only taken if another thread must run here,
/// or if a signal waits. Returns what [`leave_if_entered`] wants.
///
/// [`leave_if_entered`]: super::irq::leave_if_entered
#[inline]
pub fn return_to_user_from_interrupt(frame: &mut ExceptionFrame, mut has_entered: bool) -> bool {
    if frame.from_userspace() {
        // SAFETY: the current thread is alive.
        let current = unsafe { (current_tcb_raw_checked() as *const crate::scheduler::core::task::ThreadControlBlock).as_ref() };
        if current.is_some_and(|thread| thread.need_resched() || thread.has_signal_pending()) {
            has_entered |= kernel_lock_enter();
            exception_return_to_user(frame);
        } else {
            check_return_address(frame);
        }
    }
    has_entered
}

/// Normal return from a Ring 3 exception.
#[inline]
pub fn exception_return_to_user(frame: &mut ExceptionFrame) {
    exception_return_to_user_inner(frame, true);
}

/// Returns from a recovered fault without switching threads between PTE
/// fixup and replay of the faulting instruction.
///
/// A CoW stack write may have faulted in the middle of a `call`. Rescheduling
/// here lets the child progress while the parent still owns the exception
/// frame that must replay this `call`; return address remained null
/// in dump #25. Signals continue to be delivered, only preemption
/// is deferred until next safe kernel entry point.
#[inline]
pub fn exception_return_to_user_after_recovered_fault(frame: &mut ExceptionFrame) {
    exception_return_to_user_inner(frame, false);
}

/// `address`: what the instruction wanted, or where it is.
#[inline]
pub fn queue_signal_for_current(sig: crate::process::signal::Signal, address: u64) {
    let tcb_raw = current_tcb_raw_checked();
    // DIAG-V14-SIGTRACE (bisect #GP1 livelock, run 13/14): bit-for-bit identical #GP1
    // from one run to another, without ever a single <SG pid=... k=...>
    // (printed by deliver_one before any action), proves that delivery
    if tcb_raw == 0 {
        return;
    }
    // SAFETY: verified tcb_raw != 0; points to current thread TCB published
    // by scheduler for this CPU, alive during handler.
    let tcb = unsafe { &*(tcb_raw as *const crate::scheduler::core::task::ThreadControlBlock) };
    let pid = crate::process::core::pid::Pid(tcb.pid.0);
    crate::exophoenix::vote::something_has_failed();
    crate::process::signal::delivery::force_signal(pid, tcb.tid, sig, address);
}

/// Reports the fault of a program: who, where, the 8 bytes there, the registers and the top of the stack.
/// `address`: that of a page fault.
///
/// Reads go through the page tables of the program: what is not there is not shown, and never faults.
pub fn diag_user_exception_dump(tag: &[u8], frame: &ExceptionFrame, address: Option<u64>) {
    // A program can fault as often as it wants: it must not fill the journal, nor slow the others.
    const PERIOD_NS: u64 = 1_000_000_000;
    const PER_PERIOD: u64 = 8;
    static NEXT_NS: AtomicU64 = AtomicU64::new(0);
    static REPORTS: AtomicU64 = AtomicU64::new(0);
    let now = crate::scheduler::timer::monotonic_ns();
    if now >= NEXT_NS.load(Ordering::Relaxed) {
        NEXT_NS.store(now + PERIOD_NS, Ordering::Relaxed);
        REPORTS.store(0, Ordering::Relaxed);
    }
    if REPORTS.fetch_add(1, Ordering::Relaxed) >= PER_PERIOD {
        return;
    }
    let out = crate::arch::x86_64::terminal::debug_write;
    let hex = |val: u64| {
        let lut = b"0123456789abcdef";
        let mut hb = [0u8; 16];
        let mut x = val;
        let mut k = 16;
        while k > 0 {
            k -= 1;
            hb[k] = lut[(x & 0xf) as usize];
            x >>= 4;
        }
        hb
    };

    out(tag);
    // Decimal PID of current thread.
    let tcb_raw = current_tcb_raw_checked();
    let mut v = if tcb_raw != 0 {
        // SAFETY: verified tcb_raw != 0; current TCB published by scheduler.
        unsafe {
            (*(tcb_raw as *const crate::scheduler::core::task::ThreadControlBlock))
                .pid
                .0 as u64
        }
    } else {
        0
    };
    if v == 0 {
        out(b"0");
    } else {
        let mut d = [0u8; 20];
        let mut i = d.len();
        while v != 0 && i > 0 {
            i -= 1;
            d[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        out(&d[i..]);
    }

    if let Some(address) = address {
        out(b" cr2=");
        out(&hex(address));
        out(b" err=");
        out(&hex(frame.error_code));
    }
    out(b" rip=");
    out(&hex(frame.rip));
    out(b" rsp=");
    out(&hex(frame.rsp));
    // Bytes at RIP: nothing is read if they cannot be.
    let mut rb = 0u64;
    if frame.rip >= 0x1000 && frame.rip < 0x0000_8000_0000_0000 {
        let mut buf = [0u8; 8];
        if crate::syscall::validation::copy_from_user(buf.as_mut_ptr(), frame.rip as *const u8, 8).is_ok() {
            rb = u64::from_le_bytes(buf);
        }
    }
    out(b" ripb=");
    out(&hex(rb));
    out(b" rax=");
    out(&hex(frame.rax));
    out(b" rbx=");
    out(&hex(frame.rbx));
    out(b" rcx=");
    out(&hex(frame.rcx));
    out(b" rdx=");
    out(&hex(frame.rdx));
    out(b" rsi=");
    out(&hex(frame.rsi));
    out(b" rdi=");
    out(&hex(frame.rdi));
    out(b" rbp=");
    out(&hex(frame.rbp));
    out(b" r8=");
    out(&hex(frame.r8));
    out(b" r9=");
    out(&hex(frame.r9));
    out(b" r10=");
    out(&hex(frame.r10));
    out(b" r11=");
    out(&hex(frame.r11));
    out(b" r12=");
    out(&hex(frame.r12));
    out(b" r13=");
    out(&hex(frame.r13));
    out(b" r14=");
    out(&hex(frame.r14));
    out(b" r15=");
    out(&hex(frame.r15));
    // 8 user stack words at RSP: return address chain.
    out(b" stk=");
    if frame.rsp >= 0x1000 && frame.rsp < 0x0000_8000_0000_0000 {
        let mut words = [0u64; 8];
        if crate::syscall::validation::copy_from_user(words.as_mut_ptr() as *mut u8, frame.rsp as *const u8, 64).is_ok() {
            for &w in &words {
                out(&hex(w));
                out(b" ");
            }
        }
    }
    // 16 bytes at RDI.
    out(b" rdib=");
    if frame.rdi >= 0x1000 && frame.rdi < 0x0000_8000_0000_0000 {
        let mut bytes = [0u8; 16];
        if crate::syscall::validation::copy_from_user(bytes.as_mut_ptr(), frame.rdi as *const u8, 16).is_ok() {
            let lut = b"0123456789abcdef";
            for &byte in &bytes {
                out(&[lut[(byte >> 4) as usize], lut[(byte & 0xf) as usize]]);
            }
        }
    }
    out(b">\n");
}

#[cfg(all(debug_assertions, exo_kernel_trace))]
pub fn debug_hex64(value: u64) {
    let mut buf = [0u8; 16];
    let mut shift = 60u32;
    for byte in &mut buf {
        let nibble = ((value >> shift) & 0x0f) as u8;
        *byte = if nibble < 10 {
            b'0' + nibble
        } else {
            b'a' + (nibble - 10)
        };
        shift = shift.saturating_sub(4);
    }
    crate::arch::x86_64::terminal::debug_write(&buf);
}

#[cfg(all(debug_assertions, exo_kernel_trace))]
pub fn debug_read_cr3() -> u64 {
    let cr3: u64;
    // SAFETY: reading CR3 in Ring 0, memory-effect-free instruction.
    unsafe {
        core::arch::asm!(
            "mov {v}, cr3",
            v = out(reg) cr3,
            options(nostack, nomem, preserves_flags),
        );
    }
    cr3 & !0xFFFu64
}

// ── Kernel Panic ──────────────────────────────────────────────────────────────

/// Ring 0 fault that a task can cause on its own (bad instruction, bad access).
///
/// What the kernel did is given up, and the rest goes on (`exophoenix/recovery.rs`). Faults that mean the kernel itself can no
/// longer be trusted (#CP, #TS, #DB, #VE) call `kernel_panic_exception` directly.
#[cold]
#[inline(never)]
pub fn kernel_fault_exception(msg: &'static str, frame: &mut ExceptionFrame) {
    if !crate::exophoenix::resurrection::recovery_armed() {
        // SAFETY: interrupts are off in a handler. The one of this fault has its `Landing`, and the one before is that of the
        // work that is given up.
        let reason = unsafe { crate::exophoenix::recovery::give_up(Fault::at(msg, frame), Landing::current().and_then(|own| own.former())) };
        crate::exophoenix::task_kill::report_halt(msg, frame.rip, reason);
    }
    kernel_panic_exception(msg, frame);
}

/// Prints exception info and halts the CPU
///
/// # NO-ALLOC RULE
/// This function CANNOT allocate memory.
/// It displays registers from the frame only.
#[cold]
#[inline(never)]
pub fn kernel_panic_exception(msg: &str, frame: &mut ExceptionFrame) {
    // P5.2: record Ring 0 fatal exception context lock-free into SSR v7 before recovery/halt.
    if crate::exophoenix::ssr::validate_layout_v7().is_ok() {
        crate::exophoenix::ssr::record_emergency_crash(
            0x4558_4350,
            frame.rip,
            read_cr2(),
            current_cpu_id_checked() as u64,
        );
    }

    if crate::exophoenix::resurrection::try_recover_exception(msg, frame) {
        return;
    }

    // Zero-alloc E9 diagnostic output so no fatal Ring 0 exception is ever silent.
    crate::arch::x86_64::terminal::debug_write(b"\n[KERNEL_PANIC_EXC] ");
    crate::arch::x86_64::terminal::debug_write(msg.as_bytes());
    crate::arch::x86_64::exceptions::cpu_faults::df_debug_field(b" rip=0x", frame.rip);
    crate::arch::x86_64::exceptions::cpu_faults::df_debug_field(b" cs=0x", frame.cs);
    crate::arch::x86_64::exceptions::cpu_faults::df_debug_field(b" err=0x", frame.error_code);
    crate::arch::x86_64::exceptions::cpu_faults::df_debug_field(b" cr2=0x", read_cr2());
    crate::arch::x86_64::exceptions::cpu_faults::df_debug_field(
        b" cpu=0x",
        current_cpu_id_checked() as u64,
    );
    crate::arch::x86_64::terminal::debug_write(b"\n");

    crate::exophoenix::spare::take_over();
    // Broadcast panic IPI to all APs to stop them.
    // SAFETY: unrecoverable situation; broadcast_ipi_panic() does not allocate.
    crate::arch::x86_64::apic::ipi::broadcast_ipi_panic();

    // SAFETY: unrecoverable situation — infinite HLT loop.
    crate::arch::x86_64::halt_cpu()
}

// ── Instrumentation ──────────────────────────────────────────────────────────

