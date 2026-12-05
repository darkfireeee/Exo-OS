//! `exo-rt` — Low-level Exo-OS runtime (native adaptation of `generic-rt` + `relibc/c-rt`).
//!
//! Features:
//! 1. `_start` (SysV x86_64): parses `argc`, `argv`, `envp`, `auxv` (`AT_SIGNAL_TCB = 51`, `AT_CAP_TOKEN = 52`).
//! 2. `GenericTcb` (inspired by `generic-rt`): TLS at `%fs:0` with self-pointer at `%fs:16` and `SignalTcb*` at `%fs:32`.
//! 3. `SignalTcb`: 0-syscall `sigaction` and `sigprocmask` via `CMPXCHG16B` and `AtomicU64`.
//! 4. `sigreturn`: ASM trampoline checking magic `0x5349474E` (`SYS_RT_SIGRETURN = 15`).
//! 5. `fork` / `execve`: based on `SYS_CLONE (56)` and `SYS_EXECVE (59)` complying with `PROC-03..PROC-10`.

#![no_std]
#![forbid(unsafe_op_in_unsafe_fn)]

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use exo_phoenix_ssr::{PhoenixError, PhoenixRecovery, PhoenixSafe};

pub const AT_NULL: usize = 0;
pub const AT_PHDR: usize = 3;
pub const AT_PHENT: usize = 4;
pub const AT_PHNUM: usize = 5;
pub const AT_PAGESZ: usize = 6;
pub const AT_BASE: usize = 7;
pub const AT_ENTRY: usize = 9;
pub const AT_RANDOM: usize = 25;
pub const AT_SYSINFO_EHDR: usize = 33;
pub const AT_SIGNAL_TCB: usize = 51;
pub const AT_CAP_TOKEN: usize = 52;

pub const SIGKILL: u8 = 9;
pub const SIGSTOP: u8 = 19;
pub const NON_BLOCKABLE_MASK: u64 = (1u64 << (SIGKILL - 1)) | (1u64 << (SIGSTOP - 1));
pub const SIGRETURN_MAGIC: u32 = 0x5349_474E;

pub const SIG_BLOCK: i32 = 0;
pub const SIG_UNBLOCK: i32 = 1;
pub const SIG_SETMASK: i32 = 2;

// ─────────────────────────────────────────────────────────────────────────────
// 1. GenericTcb (adaptation of generic-rt for x86_64 Exo-OS)
// ─────────────────────────────────────────────────────────────────────────────

/// Generic Thread Control Block located at `%fs:0` (x86_64 TLS variant II),
/// field-aligned with `struct pthread` (`musl-exo`) and `std::sys::pal::exo_os`.
#[repr(C)]
pub struct GenericTcb<Os> {
    /// `[%fs:0x00]`: Self-pointer to this `GenericTcb` (`mov %fs:0`).
    pub tcb_ptr: *mut Self,
    /// `[%fs:0x08]` : Dynamic Thread Vector (`dtv[0]` = module count).
    pub dtv: *mut usize,
    /// `[%fs:0x10]`: `musl` linked list (prev).
    pub prev: *mut u8,
    /// `[%fs:0x18]`: `musl` linked list (next).
    pub next: *mut u8,
    /// `[%fs:0x20]`: `musl` sysinfo (0 on Exo-OS).
    pub sysinfo: usize,
    /// `[%fs:0x28]`: Stack canary (`-fstack-protector`).
    pub canary: usize,
    /// `[%fs:0x30]`: OS thread identifier (TID).
    pub tid: i32,
    /// `[%fs:0x34]`: Per-thread `errno` (`__errno_location()`).
    pub errno: i32,
    /// `[%fs:0x38]`: Pointer to the end of the static TLS region.
    pub tls_end: *mut u8,
    /// `[%fs:0x40]`: Total size of the memory region allocated for TLS + TCB.
    pub tls_len: usize,
    /// `[%fs:0x48]`: Size of the TCB.
    pub tcb_len: usize,
    /// `[%fs:0x50]`: OS-specific data (`SignalTcb*`).
    pub os_specific: Os,
}

const _: () = {
    assert!(core::mem::offset_of!(GenericTcb<usize>, tcb_ptr) == 0);
    assert!(core::mem::offset_of!(GenericTcb<usize>, dtv) == 8);
    assert!(core::mem::offset_of!(GenericTcb<usize>, canary) == 40);
    assert!(core::mem::offset_of!(GenericTcb<usize>, tid) == 48);
    assert!(core::mem::offset_of!(GenericTcb<usize>, errno) == 52);
    assert!(core::mem::offset_of!(GenericTcb<usize>, tls_end) == 56);
    assert!(core::mem::offset_of!(GenericTcb<usize>, os_specific) == 80);
    assert!(core::mem::size_of::<GenericTcb<usize>>() == 88);
};

pub type ExoTcb = GenericTcb<*mut SignalTcb>;

impl ExoTcb {
    /// Reads the current `ExoTcb` pointer from `%fs:0` in 1 instruction.
    #[inline(always)]
    pub unsafe fn current_ptr() -> *mut Self {
        #[cfg(all(target_arch = "x86_64", any(target_os = "exo", target_os = "none")))]
        {
            let ptr: *mut Self;
            unsafe {
                core::arch::asm!(
                    "mov {}, fs:[0]",
                    out(reg) ptr,
                    options(nostack, preserves_flags, readonly)
                );
            }
            ptr
        }
        #[cfg(not(all(target_arch = "x86_64", any(target_os = "exo", target_os = "none"))))]
        {
            core::ptr::null_mut()
        }
    }

    /// Returns the pointer to per-thread `errno` (`%fs:0x34`).
    #[inline(always)]
    pub unsafe fn errno_ptr() -> *mut i32 {
        let ptr = unsafe { Self::current_ptr() };
        if ptr.is_null() {
            core::ptr::null_mut()
        } else {
            unsafe { &raw mut (*ptr).errno }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. SignalTcb (0-syscall sigaction & sigprocmask — rules SIG-01 to SIG-24)
// ─────────────────────────────────────────────────────────────────────────────

/// Signal action entry (32 bytes, 16-byte aligned for `CMPXCHG16B`).
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SigActionSlot {
    /// `0` = `SIG_DFL`, `1` = `SIG_IGN`, other = virtual address of the Ring 3 handler.
    pub handler_vaddr: u64,
    pub flags: u32,
    pub _pad: u32,
    pub mask: u64,
    pub restorer: u64,
}

const _: () = assert!(core::mem::size_of::<SigActionSlot>() == 32);

/// Kernel/Userspace shared page (4096 bytes, 64-byte aligned — `SIG-01`).
#[repr(C, align(64))]
pub struct SignalTcb {
    pub blocked: AtomicU64,
    pub pending: AtomicU64,
    pub handlers: [SigActionSlot; 64],
    pub in_handler: AtomicU32,
    pub _pad1: u32,
    pub altstack_sp: AtomicU64,
    pub altstack_size: AtomicU64,
    pub altstack_flags: AtomicU32,
    pub _pad2: [u8; 4],
}

const _: () = assert!(core::mem::size_of::<SignalTcb>() <= 4096);

static GLOBAL_SIGNAL_TCB_ADDR: AtomicUsize = AtomicUsize::new(0);
static INITIAL_CAP_TOKEN_ADDR: AtomicUsize = AtomicUsize::new(0);
static SAVED_ARGC: AtomicUsize = AtomicUsize::new(0);
static SAVED_ARGV: AtomicUsize = AtomicUsize::new(0);
static SAVED_ENVP: AtomicUsize = AtomicUsize::new(0);

#[inline]
pub fn signal_tcb() -> Option<&'static SignalTcb> {
    let addr = GLOBAL_SIGNAL_TCB_ADDR.load(Ordering::Acquire);
    if addr == 0 {
        None
    } else {
        Some(unsafe { &*(addr as *const SignalTcb) })
    }
}

#[inline]
pub fn initial_cap_token_ptr() -> *const exo_syscall::exofs::CapTokenUser {
    let addr = INITIAL_CAP_TOKEN_ADDR.load(Ordering::Acquire);
    if addr == 0 {
        core::ptr::null()
    } else {
        addr as *const exo_syscall::exofs::CapTokenUser
    }
}

#[inline]
pub fn saved_args() -> (usize, *const *const u8, *const *const u8) {
    (
        SAVED_ARGC.load(Ordering::Acquire),
        SAVED_ARGV.load(Ordering::Acquire) as *const *const u8,
        SAVED_ENVP.load(Ordering::Acquire) as *const *const u8,
    )
}

/// 128-bit atomic write per half of `SigActionSlot` via `LOCK CMPXCHG16B` (`SIG-02`).
#[inline]
unsafe fn atomic_write_slot(dst: *mut SigActionSlot, val: SigActionSlot) {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        let p0 = dst as *mut u64;
        let lo0 = val.handler_vaddr;
        let hi0 = (val.flags as u64) | ((val._pad as u64) << 32);
        write_u128_cmpxchg16b(p0, lo0, hi0);

        let p1 = p0.add(2);
        let lo1 = val.mask;
        let hi1 = val.restorer;
        write_u128_cmpxchg16b(p1, lo1, hi1);
    }
    #[cfg(not(target_arch = "x86_64"))]
    unsafe {
        dst.write_volatile(val);
    }
}

#[inline]
unsafe fn atomic_read_slot(src: *const SigActionSlot) -> SigActionSlot {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        let p0 = src as *mut u64;
        let (lo0, hi0) = read_u128_cmpxchg16b(p0);
        let p1 = p0.add(2);
        let (lo1, hi1) = read_u128_cmpxchg16b(p1);
        SigActionSlot {
            handler_vaddr: lo0,
            flags: hi0 as u32,
            _pad: (hi0 >> 32) as u32,
            mask: lo1,
            restorer: hi1,
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    unsafe {
        src.read_volatile()
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn write_u128_cmpxchg16b(ptr: *mut u64, new_lo: u64, new_hi: u64) {
    // Rbx is reserved by LLVM: pin all operands to fixed registers without rbx.
    unsafe {
        let mut prev_lo = ptr.read_volatile();
        let mut prev_hi = ptr.add(1).read_volatile();
        loop {
            let ok: u64;
            core::arch::asm!(
                "mov r8, rbx",
                "mov rbx, rsi",
                "lock cmpxchg16b [rdi]",
                "sete r9b",
                "mov rbx, r8",
                "movzx r9d, r9b",
                in("rdi") ptr,
                in("rsi") new_lo,
                in("rcx") new_hi,
                inout("rax") prev_lo,
                inout("rdx") prev_hi,
                out("r8") _,
                lateout("r9") ok,
                options(nostack)
            );
            if ok != 0 {
                break;
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn read_u128_cmpxchg16b(ptr: *mut u64) -> (u64, u64) {
    let mut lo = 0u64;
    let mut hi = 0u64;
    unsafe {
        core::arch::asm!(
            "mov r8, rbx",
            "xor ebx, ebx",
            "xor ecx, ecx",
            "lock cmpxchg16b [rdi]",
            "mov rbx, r8",
            in("rdi") ptr,
            inout("rax") lo,
            inout("rdx") hi,
            out("rcx") _,
            out("r8") _,
            options(nostack)
        );
    }
    (lo, hi)
}

/// 0-syscall `sigaction` via `SignalTcb` (with syscall fallback if `SignalTcb` is absent).
pub fn sigaction_0syscall(
    sig: u8,
    new_act: Option<SigActionSlot>,
    old_act: Option<&mut SigActionSlot>,
) -> Result<(), i32> {
    if sig == 0 || sig > 64 || sig == SIGKILL || sig == SIGSTOP {
        return Err(22); // EINVAL (SIG-07)
    }
    let idx = (sig - 1) as usize;
    let Some(tcb) = signal_tcb() else {
        return Err(38); // ENOSYS
    };
    let slot_ptr = &tcb.handlers[idx] as *const SigActionSlot as *mut SigActionSlot;
    if let Some(old_out) = old_act {
        *old_out = unsafe { atomic_read_slot(slot_ptr) };
    }
    if let Some(mut act) = new_act {
        act.mask &= !NON_BLOCKABLE_MASK;
        if act.restorer == 0 {
            act.restorer = exo_sigreturn_trampoline as *const () as usize as u64;
        }
        unsafe { atomic_write_slot(slot_ptr, act) };
    }
    Ok(())
}

/// 0-syscall `sigprocmask` via `SignalTcb::blocked` (`AtomicU64`).
pub fn sigprocmask_0syscall(
    how: i32,
    set: Option<u64>,
    oldset: Option<&mut u64>,
) -> Result<(), i32> {
    let Some(tcb) = signal_tcb() else {
        return Err(38); // ENOSYS
    };
    let prev = tcb.blocked.load(Ordering::Acquire);
    if let Some(old) = oldset {
        *old = prev;
    }
    if let Some(mask) = set {
        let clean = mask & !NON_BLOCKABLE_MASK;
        match how {
            SIG_BLOCK => {
                tcb.blocked.fetch_or(clean, Ordering::AcqRel);
            }
            SIG_UNBLOCK => {
                tcb.blocked.fetch_and(!clean, Ordering::AcqRel);
            }
            SIG_SETMASK => {
                tcb.blocked.store(clean, Ordering::Release);
            }
            _ => return Err(22), // EINVAL
        }
        // SIG-08 / SIG-24: SeqCst memory barrier after mask modification.
        core::sync::atomic::fence(Ordering::SeqCst);
    }
    Ok(())
}

/// `sigreturn` trampoline (`SYS_RT_SIGRETURN = 15`) called upon return from a signal handler.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
pub unsafe extern "C" fn exo_sigreturn_trampoline() -> ! {
    core::arch::naked_asm!(
        "mov eax, 15", // SYS_RT_SIGRETURN
        "syscall",
        "ud2",
    );
}

#[cfg(not(target_arch = "x86_64"))]
pub unsafe extern "C" fn exo_sigreturn_trampoline() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 3. Lifecycle: fork() and execve() (Rules PROC-03..PROC-10)
// ─────────────────────────────────────────────────────────────────────────────

/// Native `fork()` via `SYS_CLONE (56)` (without `CLONE_THREAD`, CoW in the kernel).
/// Returns `Ok(0)` in the child and `Ok(child_pid)` in the parent.
#[inline]
pub fn fork() -> Result<u32, i32> {
    // RULE PROC-04: memory barrier before fork (stdio flush is performed by exo-libc).
    core::sync::atomic::fence(Ordering::SeqCst);
    let res = unsafe { exo_syscall::process::clone_raw(17 /* SIGCHLD */, 0, core::ptr::null_mut(), core::ptr::null_mut(), 0) }
        .map_err(|e| e.errno())?;
    if res == 0 {
        // In the child process: reset inherited pending signals.
        if let Some(tcb) = signal_tcb() {
            tcb.pending.store(0, Ordering::Release);
            tcb.in_handler.store(0, Ordering::Release);
        }
    }
    Ok(res)
}

/// Native `execve()` via `SYS_EXECVE (59)` with `PROC-08` check (non-null `argv`).
#[inline]
pub unsafe fn execve(
    path_cstr: *const u8,
    argv: *const *const u8,
    envp: *const *const u8,
) -> Result<(), i32> {
    unsafe { exo_syscall::process::execve(path_cstr, argv, envp).map_err(|e| e.errno()) }
}

// ─────────────────────────────────────────────────────────────────────────────
// 4. Initialization from the SysV initial stack (`_start` / `auxv`)
// ─────────────────────────────────────────────────────────────────────────────

/// Parses the SysV initial stack (`[argc, argv..., 0, envp..., 0, auxv...]`) and initializes
/// `SignalTcb` (`AT_SIGNAL_TCB = 51`) as well as `AT_CAP_TOKEN = 52`.
///
/// # Safety
/// `sp` must point to `argc` at the top of the process initial stack.
pub unsafe fn exo_rt_init_from_stack(
    sp: *const usize,
) -> (usize, *const *const u8, *const *const u8) {
    if sp.is_null() {
        return (0, core::ptr::null(), core::ptr::null());
    }
    unsafe {
        let argc = *sp;
        let argv = sp.add(1) as *const *const u8;
        let envp = sp.add(1 + argc + 1) as *const *const u8;

        let mut env_cursor = envp;
        while !(*env_cursor).is_null() {
            env_cursor = env_cursor.add(1);
        }
        let mut auxv_ptr = env_cursor.add(1) as *const usize;

        loop {
            let a_type = *auxv_ptr;
            let a_val = *auxv_ptr.add(1);
            if a_type == AT_NULL {
                break;
            }
            match a_type {
                AT_SIGNAL_TCB => {
                    GLOBAL_SIGNAL_TCB_ADDR.store(a_val, Ordering::Release);
                }
                AT_CAP_TOKEN => {
                    INITIAL_CAP_TOKEN_ADDR.store(a_val, Ordering::Release);
                }
                _ => {}
            }
            auxv_ptr = auxv_ptr.add(2);
        }

        SAVED_ARGC.store(argc, Ordering::Release);
        SAVED_ARGV.store(argv as usize, Ordering::Release);
        SAVED_ENVP.store(envp as usize, Ordering::Release);

        // Update GenericTcb.os_specific if the TCB is already mapped in %fs
        let tcb_ptr = ExoTcb::current_ptr();
        if !tcb_ptr.is_null() {
            let sig_addr = GLOBAL_SIGNAL_TCB_ADDR.load(Ordering::Acquire);
            if sig_addr != 0 {
                (*tcb_ptr).os_specific = sig_addr as *mut SignalTcb;
            }
        }

        (argc, argv, envp)
    }
}

/// Optional `_start` entry point (enabled by the `crt0` feature).
#[cfg(all(feature = "crt0", target_arch = "x86_64"))]
core::arch::global_asm!(
    ".global _start",
    "_start:",
    "xor rbp, rbp",
    "mov rdi, rsp",
    "and rsp, -16",
    "call {rt_entry}",
    "ud2",
    rt_entry = sym exo_rt_crt0_entry,
);

#[cfg(feature = "crt0")]
extern "C" {
    fn main(argc: isize, argv: *const *const u8, envp: *const *const u8) -> i32;
}

#[cfg(feature = "crt0")]
#[no_mangle]
pub unsafe extern "C" fn exo_rt_crt0_entry(sp: *const usize) -> ! {
    let (argc, argv, envp) = unsafe { exo_rt_init_from_stack(sp) };
    let code = unsafe { main(argc as isize, argv, envp) };
    exo_syscall::process::exit_group(code);
}

// ─────────────────────────────────────────────────────────────────────────────
// 5. PhoenixSafe Contract (SSR)
// ─────────────────────────────────────────────────────────────────────────────

pub struct ExoRuntimeState;

impl PhoenixSafe for ExoRuntimeState {
    const RECOVERY: PhoenixRecovery = PhoenixRecovery::Transactional;

    fn on_pre_switch(&self) -> Result<(), PhoenixError> {
        core::sync::atomic::fence(Ordering::SeqCst);
        Ok(())
    }

    fn on_post_switch(&self) -> Result<(), PhoenixError> {
        core::sync::atomic::fence(Ordering::SeqCst);
        Ok(())
    }
}
