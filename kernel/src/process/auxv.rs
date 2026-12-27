//! process/auxv.rs — Auxiliary vector (auxv) for do_exec()
//!
//! ## Spec reference: ExoFS_Syscall_Analyse.md §8 – BUG-04 / TLS execution
//!
//! The auxv vector is a list of pairs (type: u64, value: u64) placed
//! on the userspace stack during `execve()`, after argv and envp.
//!
//! ## AT_* constants
//! All standard Linux AT_* constants plus Exo-OS extensions.
//!
//! ## push_auxv function
//! Builds the auxv vector on the userspace stack and returns the new
//! stack pointer after writing.
//!
//! ## Rule BUG-04
//! AT_SIGNAL_TCB (51) must be included so exo-rt can locate the
//! SignalTcb without a fixed address (SIG-18: never a fixed address, ASLR).

use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Standard Linux AT_* constants
// ─────────────────────────────────────────────────────────────────────────────

/// End of auxv vector.
pub const AT_NULL: u64 = 0;
/// Address of ELF program headers.
pub const AT_PHDR: u64 = 3;
/// Size of a program header entry.
pub const AT_PHENT: u64 = 4;
/// Number of program headers.
pub const AT_PHNUM: u64 = 5;
/// System page size.
pub const AT_PAGESZ: u64 = 6;
/// Base address of ELF interpreter.
pub const AT_BASE: u64 = 7;
/// Program flags.
pub const AT_FLAGS: u64 = 8;
/// Program entry point.
pub const AT_ENTRY: u64 = 9;
/// Real UID.
pub const AT_UID: u64 = 11;
/// Effective UID.
pub const AT_EUID: u64 = 12;
/// Real GID.
pub const AT_GID: u64 = 13;
/// Effective GID.
pub const AT_EGID: u64 = 14;
/// Platform identifying string.
pub const AT_PLATFORM: u64 = 15;
/// HWCAP bitmask of hardware capabilities.
pub const AT_HWCAP: u64 = 16;
/// Clock tick frequency.
pub const AT_CLKTCK: u64 = 17;
/// Non-zero if process should be treated securely (setuid/setgid).
pub const AT_SECURE: u64 = 23;
/// Pointer to 16 bytes of random data (security cookie).
pub const AT_RANDOM: u64 = 25;
/// Extended HWCAP2 bitmask.
pub const AT_HWCAP2: u64 = 26;
/// Filename of program being executed.
pub const AT_EXECFN: u64 = 31;
/// Address of vDSO ELF page (for fast-path clock_gettime).
pub const AT_SYSINFO_EHDR: u64 = 33;

// ─────────────────────────────────────────────────────────────────────────────
// Exo-OS extensions
// ─────────────────────────────────────────────────────────────────────────────

/// Virtual address of SignalTcb (SIG-18 — never fixed, ASLR).
/// Used by exo-rt to locate signal handlers.
pub const AT_SIGNAL_TCB: u64 = 51;

/// Initial process capability token (Exo-OS security layer).
/// Passed by kernel during exec() from init_server.
pub const AT_CAP_TOKEN: u64 = 52;

// ─────────────────────────────────────────────────────────────────────────────
// auxv structure
// ─────────────────────────────────────────────────────────────────────────────

/// An auxiliary vector pair (type, value).
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct AuxEntry {
    pub a_type: u64,
    pub a_val: u64,
}

impl AuxEntry {
    #[inline]
    pub const fn new(a_type: u64, a_val: u64) -> Self {
        Self { a_type, a_val }
    }
    /// Terminating entry.
    #[inline]
    pub const fn null() -> Self {
        Self {
            a_type: AT_NULL,
            a_val: 0,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// auxv vector build parameters
// ─────────────────────────────────────────────────────────────────────────────

/// ELF information required to build the auxv vector.
#[derive(Copy, Clone, Debug, Default)]
pub struct AuxvParams {
    /// Address of program headers (PT_PHDR or computed from EHDR).
    pub phdr_vaddr: u64,
    /// Number of program entries (e_phnum).
    pub phnum: u64,
    /// Program entry point (e_entry, after relocation for PIE).
    pub entry_vaddr: u64,
    /// Interpreter base address (ld-linux, ld-exo).
    pub interp_base: u64,
    /// vDSO ELF page address (for fast-path syscalls).
    pub vdso_ehdr_vaddr: u64,
    /// Address of SignalTcb mapped in userspace (SIG-18).
    pub signal_tcb_vaddr: u64,
    /// Initial capability token.
    pub cap_token: u64,
    /// Process UID/GID.
    /// The real one, then the one that counts.
    pub uids: [u32; 2],
    pub gids: [u32; 2],
    /// Pointer to 16 random bytes ALREADY on the stack.
    pub random_ptr: u64,
    /// Pointer to platform string ("x86_64\0") on the stack.
    pub platform_ptr: u64,
    /// Pointer to executed filename string on the stack.
    pub execfn_ptr: u64,
    /// Non-zero when executed with elevated privilege boundaries (AT_SECURE).
    pub secure: u64,
    /// Extended HWCAP2 bitmask (AT_HWCAP2).
    pub hwcap2: u64,
}

// ─────────────────────────────────────────────────────────────────────────────
// auxv vector construction
// ─────────────────────────────────────────────────────────────────────────────

/// Builds the list of auxv entries from execution parameters.
///
/// Returns a Vec<AuxEntry> to serialize onto the userspace stack.
/// OOM-02: explicit try_reserve.
#[allow(clippy::result_unit_err)]
pub fn build_auxv(params: &AuxvParams) -> Result<Vec<AuxEntry>, ()> {
    let mut v: Vec<AuxEntry> = Vec::new();
    // Maximum known count: ~22 entries + AT_NULL.
    v.try_reserve(24).map_err(|_| ())?;

    v.push(AuxEntry::new(AT_PHDR, params.phdr_vaddr));
    v.push(AuxEntry::new(AT_PHENT, 56)); // Elf64_Phdr = standard 56 bytes
    v.push(AuxEntry::new(AT_PHNUM, params.phnum));
    v.push(AuxEntry::new(AT_PAGESZ, 4096));
    v.push(AuxEntry::new(AT_BASE, params.interp_base));
    v.push(AuxEntry::new(AT_FLAGS, 0));
    v.push(AuxEntry::new(AT_ENTRY, params.entry_vaddr));
    v.push(AuxEntry::new(AT_UID, params.uids[0].into()));
    v.push(AuxEntry::new(AT_EUID, params.uids[1].into()));
    v.push(AuxEntry::new(AT_GID, params.gids[0].into()));
    v.push(AuxEntry::new(AT_EGID, params.gids[1].into()));
    v.push(AuxEntry::new(AT_SECURE, params.secure));
    v.push(AuxEntry::new(AT_RANDOM, params.random_ptr));
    v.push(AuxEntry::new(AT_CLKTCK, 100));
    v.push(AuxEntry::new(AT_HWCAP, 0));
    v.push(AuxEntry::new(AT_HWCAP2, params.hwcap2));

    if params.platform_ptr != 0 {
        v.push(AuxEntry::new(AT_PLATFORM, params.platform_ptr));
    }
    if params.execfn_ptr != 0 {
        v.push(AuxEntry::new(AT_EXECFN, params.execfn_ptr));
    }

    // vDSO: present only if the page address is non-zero.
    if params.vdso_ehdr_vaddr != 0 {
        v.push(AuxEntry::new(AT_SYSINFO_EHDR, params.vdso_ehdr_vaddr));
    }

    // Exo-OS extensions
    if params.signal_tcb_vaddr != 0 {
        v.push(AuxEntry::new(AT_SIGNAL_TCB, params.signal_tcb_vaddr));
    }
    if params.cap_token != 0 {
        v.push(AuxEntry::new(AT_CAP_TOKEN, params.cap_token));
    }

    // Mandatory termination
    v.push(AuxEntry::null());
    Ok(v)
}
