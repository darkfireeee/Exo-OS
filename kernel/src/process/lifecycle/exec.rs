// kernel/src/process/lifecycle/exec.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// execve() — Replacing process image (Exo-OS Layer 1.5)
// ═══════════════════════════════════════════════════════════════════════════════
//
// RULE PROC-01: process/ (layer 1.5) cannot import fs/ (layer 3).
// SOLUTION: ElfLoader trait registered by fs/ at boot.
//
// Sequence do_execve():
//   1. Check permissions (creds).
//   2. Call ElfLoader::load_elf() to load binary.
//   3. Close O_CLOEXEC fds.
//   4. Reset virtual address space.
//   5. Update TCB (entry_point, initial_rsp, TLS).
//   6. Update PCB (flags, counters).
//   7. Reset signals (handlers → SIG_DFL).
//   8. Return to userspace.
// ═══════════════════════════════════════════════════════════════════════════════

use crate::memory::virt::UserAddressSpace;
use crate::memory::virt::VmaFlags;
use crate::memory::VirtAddr;
use crate::process::core::pcb::{process_flags, ProcessControlBlock};
use crate::process::core::tcb::ProcessThread;
use crate::process::lifecycle::next_program::{self, NextProgram};
use crate::process::signal::mask::block_all_except_kill;
use alloc::boxed::Box;
use core::sync::atomic::Ordering;
use spin::Once;

// ─────────────────────────────────────────────────────────────────────────────
// Trait ElfLoader — RULE PROC-01: fs/ layer abstraction
// ─────────────────────────────────────────────────────────────────────────────

/// Parameters resulting from ELF loading.
#[derive(Debug, Clone)]
pub struct ElfLoadResult {
    /// Entry address (entry point of the binary).
    pub entry_point: u64,
    /// Initial stack pointer (RSP at startup).
    pub initial_stack_top: u64,
    /// First userspace argument (RDI) injected at entry point.
    pub entry_arg0: u64,
    /// Base of loaded static TLS (.tdata/.tbss segment).
    pub tls_base: u64,
    /// Start address of brk heap (just after .bss segment).
    pub brk_start: u64,
    /// Physical address (CR3) of the newly created address space.
    pub cr3: u64,
    /// Opaque pointer to UserAddressSpace created by fs/.
    pub addr_space_ptr: usize,
    /// Virtual address of mapped SignalTcb (0 if absent) — for PROC-VMA/V-17.
    pub signal_tcb_vaddr: u64,
    /// BLAKE3 of the main executable's bytes (not the interpreter): the
    /// executable identity used as network policy subject. All zero if unknown.
    pub image_id: [u8; 32],
    /// Whether it came with the system. Otherwise nobody has said that it is good.
    pub is_of_the_system: bool,
}

/// Errors returned by ElfLoader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfLoadError {
    /// File not found.
    NotFound,
    /// Invalid or corrupted ELF format.
    InvalidElf,
    /// Permission denied.
    PermissionDenied,
    /// Not enough memory to load.
    OutOfMemory,
    /// Unsupported architecture.
    UnsupportedArch,
    /// Interpreter (PT_INTERP) not found.
    InterpreterNotFound,
    /// Somebody has the file open to write it.
    Busy,
}

/// execve errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecError {
    /// ELF unloadable (wrapper).
    ElfLoadFailed(ElfLoadError),
    /// SCM / capability denied.
    PermissionDenied,
    /// Module signature invalid or missing (FIX-EXEC-SIG).
    SignatureVerificationFailed,
    /// Argument list too long (E2BIG).
    ArgListTooLong,
    /// File name too long.
    NameTooLong,
    /// Process already exiting.
    ProcessExiting,
    /// Multi-threaded exec denied until THREAD-06 terminates other threads.
    ThreadGroupNotSingle,
    /// Kernel allocation failed after ELF loading.
    OutOfMemory,
    /// No ElfLoader registered.
    NoLoader,
}

/// Trait that `fs/` must implement and register via `register_elf_loader()`.
///
/// The process/ layer does NOT know fs/ types — only this trait.
pub trait ElfLoader: Send + Sync {
    /// Loads an ELF from the given path into current address space.
    ///
    /// # Arguments
    /// * `path`   — absolute path in VFS.
    /// * `argv`   — argument vector (argv[0] = binary).
    /// * `envp`   — environment variables.
    /// * `cr3_in` — CR3 of existing address space to reset.
    ///
    /// # Returns
    /// `ElfLoadResult` describing populated address space.
    fn load_elf(
        &self,
        path: &str,
        argv: &[&str],
        envp: &[&str],
        cr3_in: u64,
    ) -> Result<ElfLoadResult, ElfLoadError>;
}

// ─────────────────────────────────────────────────────────────────────────────
// Global ELF loader registry
// ─────────────────────────────────────────────────────────────────────────────

#[link_section = ".data.settled"]
static ELF_LOADER: Once<&'static dyn ElfLoader> = Once::new();

/// Registers ELF loader (called once from fs/ at boot).
///
/// # Safety
/// `loader` must have `'static` lifetime (typically a reference
/// to a statically allocated object in fs/).
pub fn register_elf_loader(loader: &'static dyn ElfLoader) {
    ELF_LOADER.call_once(|| loader);
}

/// Loads an ELF binary for userspace bootstrap, before a calling thread
/// exists. This path is only used to build PID 1.
pub fn load_elf_for_boot(
    path: &str,
    argv: &[&str],
    envp: &[&str],
) -> Result<ElfLoadResult, ExecError> {
    if path.len() > 4096 {
        return Err(ExecError::NameTooLong);
    }
    let total_arg_len: usize = argv.iter().map(|s| s.len() + 1).sum::<usize>()
        + envp.iter().map(|s| s.len() + 1).sum::<usize>();
    if total_arg_len > 128 * 1024 {
        return Err(ExecError::ArgListTooLong);
    }

    let loader = ELF_LOADER.get().ok_or(ExecError::NoLoader)?;
    loader
        .load_elf(path, argv, envp, 0)
        .map_err(ExecError::ElfLoadFailed)
}

// ─────────────────────────────────────────────────────────────────────────────
// do_execve — main implementation
// ─────────────────────────────────────────────────────────────────────────────

/// Executes a new ELF binary in the context of the current thread.
///
/// This function is called from the execve() syscall after validation
/// of user parameters.
///
/// # Safety
/// `thread` must point to the calling thread's ProcessThread.
/// The address space will be rebuilt — no userspace access after the call.
struct ExecFlagGuard<'a>(&'a ProcessControlBlock);

impl Drop for ExecFlagGuard<'_> {
    fn drop(&mut self) {
        self.0
            .flags
            .fetch_and(!(process_flags::EXECING | process_flags::REPLACED), Ordering::Release);
    }
}

/// After a fault of the kernel in the middle of an `execve`: `true` if it can be made again. What was read of the new program is
/// lost. The former one may have no other thread any more, nor all its files: `REPLACED` stays, and it does not go on if the new
/// one cannot start this time.
pub fn undo(thread: &ProcessThread, pcb: &ProcessControlBlock) -> bool {
    if next_program::is_under_way(pcb) {
        return false;
    }
    pcb.flags.fetch_and(!process_flags::EXECING, Ordering::Release);
    // Its signals were kept away meanwhile.
    crate::process::signal::wait::undo_temporary_mask(thread);
    true
}

/// Terminates sibling threads before replacing the process address space (POSIX execve).
fn terminate_other_threads_for_exec(pcb: &ProcessControlBlock, survivor: &ProcessThread) {
    let survivor_ptr = survivor as *const ProcessThread as *mut ProcessThread;
    if pcb.thread_count.load(Ordering::Acquire) > 1 {
        crate::process::signal::delivery::end_the_other_threads(pcb, survivor);

        // They must all be gone: the address space that they use, maybe on another processor, is
        // about to go. A thread dies when it next enters the kernel, which this makes it do.
        while pcb.thread_count.load(Ordering::Acquire) > 1 {
            // SAFETY: a system call that holds no lock.
            if !unsafe { crate::scheduler::core::switch::cooperative_reschedule() } {
                crate::scheduler::timer::sleep_ns(50_000);
            }
        }
    }
    pcb.set_main_thread_ptr(survivor_ptr);
}

/// FIX-17: Evaluates binary execution trust/signature policy before committing `execve`.
///
/// `path` is absolute, and without links: the one that the program gave could name the same file otherwise.
///
/// - Never allows executing binaries from `noexec` mounts (`/tmp`, `/mnt/usb`).
/// - Under `strict_exec_signatures`, denies unsigned binaries outside read-only system
///   paths (`/bin`, `/sbin`, `/lib`) and enforces `check_chain_of_trust()` when attested.
pub fn verify_exec_path_policy(
    path: impl AsRef<[u8]>,
    strict_signatures: bool,
    chain_verified: bool,
) -> Result<(), ExecError> {
    let bytes = path.as_ref();
    if crate::syscall::fs_bridge::is_noexec_mount_path(bytes) {
        return Err(ExecError::SignatureVerificationFailed);
    }
    if strict_signatures {
        if !crate::syscall::fs_bridge::is_trusted_system_exec_path(bytes) {
            return Err(ExecError::SignatureVerificationFailed);
        }
        if chain_verified && crate::security::check_chain_of_trust().is_err() {
            return Err(ExecError::SignatureVerificationFailed);
        }
    }
    Ok(())
}

#[cfg(test)]
mod fix17_exec_policy_tests {
    use super::{verify_exec_path_policy, ExecError};

    #[test]
    fn var13_exec_rejects_noexec_and_untrusted_strict_paths() {
        assert_eq!(
            verify_exec_path_policy("/tmp/dropper", false, false),
            Err(ExecError::SignatureVerificationFailed)
        );
        assert_eq!(
            verify_exec_path_policy("/mnt/usb/payload", false, false),
            Err(ExecError::SignatureVerificationFailed)
        );
        assert_eq!(
            verify_exec_path_policy("/home/user/untrusted", true, false),
            Err(ExecError::SignatureVerificationFailed)
        );
        assert_eq!(verify_exec_path_policy("/sbin/exo-init-server", true, false), Ok(()));
        assert_eq!(verify_exec_path_policy("/bin/exosh", true, false), Ok(()));
    }
}

pub fn do_execve(
    thread: &mut ProcessThread,
    pcb: &ProcessControlBlock,
    path: &str,
    argv: &[&str],
    envp: &[&str],
) -> Result<(), ExecError> {
    // Verify that the process is not exiting.
    if pcb.is_exiting() {
        return Err(ExecError::ProcessExiting);
    }
    if (pcb.flags.fetch_or(process_flags::EXECING, Ordering::AcqRel) & process_flags::EXECING) != 0 {
        return Err(ExecError::ThreadGroupNotSingle);
    }
    let _exec_guard = ExecFlagGuard(pcb);
    if pcb.pid.0 != 0 {
        if crate::security::zero_trust::verify_syscall(pcb.pid.0, crate::syscall::numbers::SYS_EXECVE).is_err() {
            return Err(ExecError::PermissionDenied);
        }
    }

    // Validate path and argument length.
    if path.len() > 4096 {
        return Err(ExecError::NameTooLong);
    }
    let total_arg_len: usize = argv.iter().map(|s| s.len() + 1).sum::<usize>()
        + envp.iter().map(|s| s.len() + 1).sum::<usize>();
    if total_arg_len > 128 * 1024 {
        return Err(ExecError::ArgListTooLong);
    }

    // Get ELF loader (registered from fs/ at boot).
    let loader = ELF_LOADER.get().ok_or(ExecError::NoLoader)?;
    let saved_signal_mask = thread.sched_tcb.signal_mask.load(Ordering::Acquire);
    let old_as_ptr = pcb.address_space.load(Ordering::Acquire);

    // Step 3 (LAC-08 / PROC-03): block ALL signals except SIGKILL/SIGSTOP
    // BEFORE ELF loading. Prevents a signal delivered between load_elf() and
    // reset_signals_on_exec() from invoking the old handler in a
    // partially replaced address space. The calling mask comes back after that.
    thread.mask_before.store(saved_signal_mask, Ordering::Release);
    block_all_except_kill(&thread.sched_tcb);

    // Load new binary into address space.
    let cr3_current = thread.sched_tcb.cr3_phys;
    let elf_result = match loader.load_elf(path, argv, envp, cr3_current) {
        Ok(result) => result,
        Err(err) => {
            thread
                .sched_tcb
                .signal_mask
                .store(saved_signal_mask, Ordering::Release);
            thread.mask_before.store(crate::process::signal::wait::NO_SAVED_MASK, Ordering::Release);
            return Err(ExecError::ElfLoadFailed(err));
        }
    };

    #[cfg(target_os = "none")]
    unsafe {
        crate::memory::virt::address_space::KERNEL_AS
            .sync_kernel_half_into(crate::memory::core::PhysAddr::new(elf_result.cr3));
    }

    // PROC-VMA (V-17): mark SignalTcb VMA as DONTEXPAND (and not DONTCOPY to
    // preserve the SignalTcb page in CoW during a subsequent fork()).
    // Prevents an attacker from using mremap to expand the SignalTcb VMA.
    if elf_result.signal_tcb_vaddr != 0 {
        // SAFETY: addr_space_ptr created by ElfLoader::load_elf() as Box<UserAddressSpace>;
        // we are the sole holder of this AS (old AS has been replaced).
        let addr_space = unsafe { &*(elf_result.addr_space_ptr as *const UserAddressSpace) };
        addr_space.set_vma_flags(
            VirtAddr::new(elf_result.signal_tcb_vaddr),
            VmaFlags::DONTEXPAND,
        );
    }

    // From here on, nothing asks for memory: the former program is about to go.
    let next = Box::new(NextProgram::new(elf_result, path, argv, saved_signal_mask, old_as_ptr));

    // Terminate sibling threads before mutating shared FD/signal state (POSIX execve).
    pcb.flags.fetch_or(process_flags::REPLACED, Ordering::AcqRel);
    terminate_other_threads_for_exec(pcb, thread);

    crate::process::core::pcb::file_table::close_files_for_exec(pcb.pid.0, &pcb.files);

    next_program::begin(thread, pcb, next);
    Ok(())
}
