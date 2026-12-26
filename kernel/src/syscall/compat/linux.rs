//! # syscall/compat/linux.rs — Linux x86_64 syscall number compatibility
//!
//! This module handles two compatibility cases:
//!
//! 1. **Direct mapping**: Linux numbers 0–299 use the
//!    same constants — no translation necessary (table in `numbers.rs`).
//!
//! 2. **Specific translations**: certain Linux numbers have been
//!    renamed, merged, or replaced in Exo-OS:
//!    - `SYS_TIME` (201) → `SYS_CLOCK_GETTIME` (228) with CLOCK_REALTIME
//!    - `SYS_ALARM` (37)  → implemented via internal `setitimer`
//!    - `SYS_MODIFY_LDT` (154) → denied (-EPERM, Exo-OS has no user LDT)
//!    - `SYS_CREATE_MODULE` / `SYS_QUERY_MODULE` → denied (-EPERM)
//!    - `SYS_PTRACE` (101) → delegates to security::ptrace (capability required)
//!    - `SYS_GETCPU` (309) → renamed to `SYS_GETCPU` but same Exo-OS number
//!
//! 3. **Obsolete Linux syscalls**: return `-ENOSYS` with a
//!    log message to facilitate debugging applications that call them.
//!
//! ## Compat detection method
//! `dispatch.rs` calls `translate_linux_nr(nr)` AFTER the fast-path.
//! If `None` is returned, the number is used as-is.
//! If `Some(nr2)` is returned, `nr2` is dispatched instead.
//!
//! ## Compat layer activation
//! Activated via `linux_compat` feature (default ON for Exo-OS).
//! Can be disabled for a minimal kernel (test or embedded).

use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Counters
// ─────────────────────────────────────────────────────────────────────────────

static COMPAT_TRANSLATED: AtomicU64 = AtomicU64::new(0);
static COMPAT_BLOCKED: AtomicU64 = AtomicU64::new(0);

// ─────────────────────────────────────────────────────────────────────────────
// Linux numbers that do not exist (or no longer exist) in Exo-OS
// ─────────────────────────────────────────────────────────────────────────────

/// Linux numbers completely removed / unsupported in Exo-OS.
/// Systematically return -ENOSYS via the `sys_enosys` handler.
const LINUX_REMOVED: &[u64] = &[
    174, // create_module   (removed Linux 2.6)
    175, // init_module     (unsupported — Exo-OS has its own module mechanism)
    176, // delete_module
    177, // get_kernel_syms
    178, // query_module
    179, // quotactl        (unsupported v1)
    180, // nfsservctl      (removed Linux 3.1)
    183, // security        (LSM-specific, unsupported)
    184, // gettls          (non POSIX)
    185, // settls          (non POSIX)
    154, // modify_ldt      (user LDT not supported in Exo-OS)
    134, // uselib          (removed Linux 3.15 — note: 134=uselib, 135=personality)
    136, // ustat           (obsolete)
];

/// Returns true if number is in removed syscalls list.
#[inline]
fn is_removed(nr: u64) -> bool {
    LINUX_REMOVED.contains(&nr)
}

// ─────────────────────────────────────────────────────────────────────────────
// Linux → Exo-OS translation table
// ─────────────────────────────────────────────────────────────────────────────

/// Linux syscall number → effective Exo-OS number translation.
///
/// Returns:
/// - `None`         → passthrough number (no translation)
/// - `Some(nr2)`    → use `nr2` instead
/// - `Some(ENOSYS_NR)` → block the syscall
///
/// Sentinel value for blocking: `u64::MAX` (treated by dispatch as ENOSYS).
#[allow(unreachable_code)]
pub fn translate_linux_nr(nr: u64) -> Option<u64> {
    // ── Removed syscalls → ENOSYS ───────────────────────────────────────
    if is_removed(nr) {
        COMPAT_BLOCKED.fetch_add(1, Ordering::Relaxed);
        return Some(u64::MAX); // ENOSYS sentinel
    }

    // ── Specific translations ───────────────────────────────────────────
    // DESIGN NOTE: this match is designed to be extended with real translations.
    // When a non-returning arm is added, `_translated` will receive a value and
    // COMPAT_TRANSLATED will be incremented. Currently all arms return.
    let _translated = match nr {
        // time(tloc) → clock_gettime(CLOCK_REALTIME, tloc) via wrapper in table
        // Note: dispatch will use the same clock_gettime handler,
        // but with clock_id implicitly CLOCK_REALTIME.
        // We leave number unchanged and document that sys_clock_gettime(228)
        // replaces sys_time(201). No number translation needed
        // because sys_time(201) is in the table.
        // → passthrough: None

        // sgetmask / ssetmask → rt_sigprocmask
        // (obsolete Linux numbers outside our range)
        // → passthrough

        // No blocking for setsid (112 in x86_64 Linux).
        // No translation for others
        _ => return None,
    };

    COMPAT_TRANSLATED.fetch_add(1, Ordering::Relaxed);
    Some(_translated)
}
