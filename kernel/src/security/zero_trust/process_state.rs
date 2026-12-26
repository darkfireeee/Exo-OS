// kernel/src/security/zero_trust/process_state.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ZERO-TRUST PROCESS STATE — Persistent per-process security state (TIER 1.1)
// ═══════════════════════════════════════════════════════════════════════════════
//
// The `policy.rs` engine is REAL (Bell-LaPadula/Biba MLS, restrictions, per-
// resource rules) but remained INERT for syscalls: dispatch reconstructed a
// fresh `SecurityContext::new_normal` (restrictions=0, fixed trust) on each call,
// ignoring the actual state of the process → de facto "TRUST_ALL" behavior.
//
// This module holds this actual state and constructs the context consulted at each
// syscall (`dispatch.rs`):
//   • sandbox/pledge restrictions persisted per PID (harden-only);
//   • trust level derived from system state (init/Ring 1/normal).
//
// STORAGE: lock-free array indexed by PID (`[AtomicU64; MAX_TRACKED_PIDS]`).
//   - Default (slot=0) = NO restriction → identical to previous behavior
//     (BOOT-SAFE: nothing is restricted until a process explicitly opts in
//     via `restrict_process`).
//   - Monotonic: `restrict_process` only ADDS restriction bits
//     (RULE ZT-02 / PLEDGE-01: rights can only decrease).
//   - Out-of-bounds PID (>= MAX): untrackable → `restrict_process` fails
//     (fail-closed at opt-in site); reading returns 0 (consistent — such PID
//     could never have been restricted).
//   - Recycling: the slot is reset to 0 upon PID release (cf. lifecycle/wait).
// ═══════════════════════════════════════════════════════════════════════════════

use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};

use super::context::{restriction_flags, PrincipalId, SecurityContext, TrustLevel};
use super::verify::ring1_trusted_mask;
use crate::syscall::numbers;

/// Number of trackable PIDs without lock. Covers the entirety of Exo-OS PID space
/// (PID_MAX = 32,767, thus 32,768 slots to cover PIDs 0..=32767 without fail-open).
pub const MAX_TRACKED_PIDS: usize = 32768;

/// PID of the init process — cannot be restricted (RULE PLEDGE-03).
const INIT_PID: u32 = 1;

/// Restriction state per PID. `0` = no restriction.
static PROCESS_RESTRICTIONS: [AtomicU64; MAX_TRACKED_PIDS] =
    [const { AtomicU64::new(0) }; MAX_TRACKED_PIDS];

/// FIX-07 (RULE PLEDGE-01): Irreversible base pledge restrictions per PID.
/// Preserved across `release_process_quarantine()` so lifting quarantine never
/// erases prior `exo_pledge()` hardening. Cleared ONLY on PID exit/recycling.
static PROCESS_BASE_PLEDGE: [AtomicU64; MAX_TRACKED_PIDS] =
    [const { AtomicU64::new(0) }; MAX_TRACKED_PIDS];

/// Explicit trust override per PID (`0` = dynamic default, `1 + (TrustLevel as u8)` = override).
static PROCESS_TRUST_OVERRIDE: [AtomicU8; MAX_TRACKED_PIDS] =
    [const { AtomicU8::new(0) }; MAX_TRACKED_PIDS];

/// Adds restrictions to process `pid` (monotonic — can only HARDEN).
///
/// Rejects init (PID 1, RULE PLEDGE-03), PID 0, and out-of-range PIDs.
/// Returns `true` if the restriction was applied.
pub fn restrict_process(pid: u32, flags: u64) -> bool {
    if pid == 0 || pid == INIT_PID {
        return false;
    }
    let idx = pid as usize;
    if idx >= MAX_TRACKED_PIDS {
        return false;
    }
    PROCESS_RESTRICTIONS[idx].fetch_or(flags, Ordering::Release);
    true
}

/// FIX-07 (RULE PLEDGE-01): Applies irreversible `exo_pledge()` restrictions to `pid`,
/// persisting them in `PROCESS_BASE_PLEDGE` so a subsequent quarantine/release cycle
/// can never weaken pledged restrictions.
pub fn record_pledge_restrictions(pid: u32, flags: u64) -> bool {
    if pid == 0 || pid == INIT_PID {
        return false;
    }
    let idx = pid as usize;
    if idx >= MAX_TRACKED_PIDS {
        return false;
    }
    PROCESS_BASE_PLEDGE[idx].fetch_or(flags, Ordering::Release);
    PROCESS_RESTRICTIONS[idx].fetch_or(flags, Ordering::Release);
    true
}

/// Active restrictions of process `pid` (0 = none).
#[inline]
pub fn process_restrictions(pid: u32) -> u64 {
    let idx = pid as usize;
    if idx >= MAX_TRACKED_PIDS {
        return 0;
    }
    PROCESS_RESTRICTIONS[idx].load(Ordering::Acquire)
}

/// Sets or clears an explicit trust override for `pid` (used by exo_shield quarantine).
/// Protects kernel (`0`), init (`1`), and `ipc_router` (`2`).
pub fn set_process_trust(pid: u32, trust: Option<TrustLevel>) -> bool {
    if pid <= 2 {
        return false;
    }
    let idx = pid as usize;
    if idx >= MAX_TRACKED_PIDS {
        return false;
    }
    let encoded = match trust {
        None => 0,
        Some(level) => (level as u8).saturating_add(1),
    };
    PROCESS_TRUST_OVERRIDE[idx].store(encoded, Ordering::Release);
    true
}

/// True if `exo_shield`, or anybody else, has lowered the trust in `pid` below that of an ordinary program.
#[inline(always)]
pub fn is_distrusted(pid: u32) -> bool {
    const ORDINARY: u8 = TrustLevel::Normal as u8 + 1;
    PROCESS_TRUST_OVERRIDE.get(pid as usize).is_some_and(|slot| (1..ORDINARY).contains(&slot.load(Ordering::Acquire)))
}

/// Enforces kernel-side Zero-Trust quarantine for `pid` on behalf of `exo_shield`.
pub fn quarantine_process(pid: u32) -> bool {
    if pid <= 2 || (pid as usize) >= MAX_TRACKED_PIDS {
        return false;
    }
    if crate::security::ipc_policy::service_class_of(crate::process::core::pid::Pid(pid))
        == crate::security::ipc_policy::ServiceClass::ExoShield
    {
        return false;
    }
    crate::security::shield_feed::remember(pid);
    let _ = set_process_trust(pid, Some(TrustLevel::Untrusted));
    restrict_process(
        pid,
        restriction_flags::SANDBOX_FULL
            | restriction_flags::NO_FORK
            | restriction_flags::NO_EXEC
            | restriction_flags::NO_NETWORK
            | restriction_flags::FS_READONLY
            | restriction_flags::NO_PROCESS_CREATE,
    )
}

/// Releases a previously quarantined process from kernel-side Zero-Trust confinement.
///
/// FIX-07 (RULE PLEDGE-01): Restores `PROCESS_BASE_PLEDGE` rather than clearing to 0,
/// preserving irreversible `exo_pledge()` restrictions across quarantine release.
pub fn release_process_quarantine(pid: u32) -> bool {
    if pid <= 2 || (pid as usize) >= MAX_TRACKED_PIDS {
        return false;
    }
    let idx = pid as usize;
    let base_pledge = PROCESS_BASE_PLEDGE[idx].load(Ordering::Acquire);
    PROCESS_RESTRICTIONS[idx].store(base_pledge, Ordering::Release);
    PROCESS_TRUST_OVERRIDE[idx].store(0, Ordering::Release);
    true
}

/// Resets a PID's state. Called upon PID release (recycling) so
/// a future process reusing this number starts WITHOUT inherited restrictions.
pub fn clear_process_restrictions(pid: u32) {
    let idx = pid as usize;
    if idx < MAX_TRACKED_PIDS {
        PROCESS_RESTRICTIONS[idx].store(0, Ordering::Release);
        PROCESS_BASE_PLEDGE[idx].store(0, Ordering::Release);
        PROCESS_TRUST_OVERRIDE[idx].store(0, Ordering::Release);
    }
}

/// Fork inheritance: child receives AT LEAST the parent's restrictions
/// (RULE ZT-03 / SAND-03: a child cannot be less restricted than its parent).
pub fn inherit_restrictions(parent_pid: u32, child_pid: u32) {
    let p_idx = parent_pid as usize;
    if p_idx < MAX_TRACKED_PIDS {
        let base = PROCESS_BASE_PLEDGE[p_idx].load(Ordering::Acquire);
        if base != 0 {
            let _ = record_pledge_restrictions(child_pid, base);
        }
    }
    let parent = process_restrictions(parent_pid);
    if parent != 0 {
        let _ = restrict_process(child_pid, parent);
    }
}

/// **Authenticated** trust level of a PID, derived from actual system state.
///
/// - init (PID 1) → System (most privileged process);
/// - explicit quarantine/trust override (if set);
/// - trusted Ring 1 service (mask maintained by `ipc_policy`) → Trusted;
/// - everything else (apps, shell) → Normal.
pub fn trust_for_pid(pid: u32) -> TrustLevel {
    if pid == INIT_PID {
        return TrustLevel::System;
    }
    if let Some(slot) = PROCESS_TRUST_OVERRIDE.get(pid as usize) {
        match slot.load(Ordering::Acquire) {
            1 => return TrustLevel::Untrusted,
            2 => return TrustLevel::Restricted,
            3 => return TrustLevel::Normal,
            4 => return TrustLevel::Trusted,
            5 => return TrustLevel::Kernel,
            6 => return TrustLevel::System,
            _ => {}
        }
    }
    if pid < 64 && (ring1_trusted_mask() & (1u64 << pid)) != 0 {
        return TrustLevel::Trusted;
    }
    if pid >= 64
        && crate::security::ipc_policy::can_inject_src_pid(crate::process::core::pid::Pid(pid))
    {
        return TrustLevel::Trusted;
    }
    TrustLevel::Normal
}

/// Constructs the ACTUAL `SecurityContext` of the calling process: trust level
/// derived from system state + persisted restrictions. Replaces the inert
/// `new_normal` previously hardcoded in dispatch (TIER 1.1).
pub fn context_for_caller(pid: u32, tid: u32) -> SecurityContext {
    let principal = PrincipalId {
        uid: 0,
        gid: 0,
        pid,
        tid,
        ns_id: 0,
    };
    SecurityContext::for_process(principal, trust_for_pid(pid), process_restrictions(pid))
}

/// Mask of restrictions that FORBID syscall `nr`. If caller holds
/// one of these restrictions, the syscall is rejected by `policy::check_restrictions`.
///
/// Mapping (Linux-compat numbers, cf. [`crate::syscall::numbers`]):
///   - process creation (fork/clone/vfork) → `NO_FORK | NO_PROCESS_CREATE`
///   - exec (execve)                       → `NO_EXEC | SANDBOX_FULL`
///   - network (socket/connect/bind/listen/ → `NO_NETWORK`
///     accept/sendto/recvfrom/…)
#[inline]
pub fn syscall_restriction_mask(nr: u64) -> u64 {
    use restriction_flags::*;
    match nr {
        numbers::SYS_FORK | numbers::SYS_CLONE | numbers::SYS_VFORK => {
            NO_FORK | NO_PROCESS_CREATE
        }
        numbers::SYS_EXECVE => NO_EXEC | SANDBOX_FULL,
        numbers::SYS_SOCKET
        | numbers::SYS_CONNECT
        | numbers::SYS_BIND
        | numbers::SYS_LISTEN
        | numbers::SYS_ACCEPT
        | numbers::SYS_SENDTO
        | numbers::SYS_RECVFROM
        | numbers::SYS_SENDMSG
        | numbers::SYS_RECVMSG
        | numbers::SYS_SOCKETPAIR
        | numbers::SYS_NET_RESOLVE => NO_NETWORK,
        // FIX-07: Quarantined / fully sandboxed processes cannot escape via
        // IPC, mmap/mprotect, signals (kill/tkill/tgkill), prctl/ptrace/ioctl,
        // sendfile/splice, driver syscalls (530..=549), or ExoPhoenix hooks.
        numbers::SYS_KILL
        | numbers::SYS_TKILL
        | numbers::SYS_TGKILL
        | numbers::SYS_PRCTL
        | numbers::SYS_PTRACE
        | numbers::SYS_MMAP
        | numbers::SYS_MPROTECT
        | numbers::SYS_IOCTL
        | numbers::SYS_EXO_IPC_SEND
        | numbers::SYS_EXO_IPC_CALL
        | numbers::SYS_EXO_IPC_CREATE
        | numbers::SYS_EXO_IPC_DESTROY
        | numbers::SYS_EXO_IPC_LOOKUP
        | numbers::SYS_EXOPHOENIX_TEST
        | numbers::SYS_PHOENIX_FORCE => SANDBOX_FULL,
        numbers::SYS_IRQ_REGISTER..=numbers::SYS_IOPORT_WRITE => SANDBOX_FULL,
        numbers::SYS_SENDFILE | numbers::SYS_SPLICE => SANDBOX_FULL | NO_FS,
        numbers::SYS_OPEN
        | numbers::SYS_OPENAT
        | numbers::SYS_OPENAT2
        | numbers::SYS_STAT
        | numbers::SYS_LSTAT
        | numbers::SYS_NEWFSTATAT
        | numbers::SYS_STATFS
        | numbers::SYS_STATX
        | numbers::SYS_ACCESS
        | numbers::SYS_FACCESSAT
        | numbers::SYS_READLINK
        | numbers::SYS_READLINKAT
        | numbers::SYS_GETDENTS
        | numbers::SYS_GETDENTS64
        | numbers::SYS_EXOFS_PATH_RESOLVE
        | numbers::SYS_EXOFS_OBJECT_OPEN
        | numbers::SYS_EXOFS_OBJECT_READ
        | numbers::SYS_EXOFS_OBJECT_STAT
        | numbers::SYS_EXOFS_GET_CONTENT_HASH
        | numbers::SYS_EXOFS_RELATION_QUERY
        | numbers::SYS_EXOFS_OPEN_BY_PATH
        | numbers::SYS_EXOFS_READDIR => NO_FS,
        numbers::SYS_CREAT
        | numbers::SYS_UNLINK
        | numbers::SYS_UNLINKAT
        | numbers::SYS_MKDIR
        | numbers::SYS_MKDIRAT
        | numbers::SYS_RMDIR
        | numbers::SYS_RENAME
        | numbers::SYS_RENAMEAT
        | numbers::SYS_RENAMEAT2
        | numbers::SYS_LINK
        | numbers::SYS_LINKAT
        | numbers::SYS_SYMLINK
        | numbers::SYS_SYMLINKAT
        | numbers::SYS_CHMOD
        | numbers::SYS_FCHMOD
        | numbers::SYS_FCHMODAT
        | numbers::SYS_CHOWN
        | numbers::SYS_FCHOWN
        | numbers::SYS_LCHOWN
        | numbers::SYS_FCHOWNAT
        | numbers::SYS_TRUNCATE
        | numbers::SYS_FTRUNCATE
        | numbers::SYS_FALLOCATE
        | numbers::SYS_UTIME
        | numbers::SYS_UTIMES
        | numbers::SYS_FUTIMESAT
        | numbers::SYS_UTIMENSAT
        | numbers::SYS_MKNOD
        | numbers::SYS_MKNODAT
        | numbers::SYS_EXOFS_OBJECT_WRITE
        | numbers::SYS_EXOFS_OBJECT_CREATE
        | numbers::SYS_EXOFS_OBJECT_DELETE
        | numbers::SYS_EXOFS_OBJECT_SET_META
        | numbers::SYS_EXOFS_SNAPSHOT_CREATE
        | numbers::SYS_EXOFS_SNAPSHOT_MOUNT
        | numbers::SYS_EXOFS_RELATION_CREATE
        | numbers::SYS_EXOFS_GC_TRIGGER
        | numbers::SYS_EXOFS_EPOCH_COMMIT => NO_FS | FS_READONLY,
        _ => 0,
    }
}

/// Translates a bitmask of **pledge promises** (OpenBSD-like, `pledge_flags`) into
/// **zero-trust restrictions**: any capacity NOT promised becomes an enforced
/// restriction at the syscall boundary (cf. `syscall_restriction_mask`). TIER 2.10 —
/// bridge between userspace `pledge()` API and TIER 1.1 enforcement.
///
/// Mapping (missing promise → restriction):
///   - `PROC` (process creation) absent → `NO_FORK | NO_PROCESS_CREATE`
///   - `EXEC` absent                    → `NO_EXEC`
///   - `INET` (network) absent           → `NO_NETWORK`
///
/// Only actually enforced capabilities are mapped (fork/exec/network);
/// other pledges (rpath/wpath/…) will be added when per-syscall FS/IO
/// enforcement exists. Conservative: never restricts more than known flags.
pub fn pledge_promises_to_restrictions(promises: u64) -> u64 {
    use crate::security::isolation::pledge::pledge_flags;
    use restriction_flags::*;
    let mut r = 0u64;
    if promises & pledge_flags::PROC == 0 {
        r |= NO_FORK | NO_PROCESS_CREATE;
    }
    if promises & pledge_flags::EXEC == 0 {
        r |= NO_EXEC;
    }
    if promises & (pledge_flags::INET | pledge_flags::UNIX) == 0 {
        r |= NO_NETWORK;
    }
    if promises & pledge_flags::INET == 0 {
        r |= NO_INET;
    }
    if promises & (pledge_flags::RPATH | pledge_flags::WPATH | pledge_flags::CPATH) == 0 {
        r |= NO_FS;
    } else if promises & (pledge_flags::WPATH | pledge_flags::CPATH) == 0 {
        r |= FS_READONLY;
    }
    if promises & pledge_flags::UNIX_ABSTRACT == 0 {
        r |= NO_UNIX_ABSTRACT;
    }
    if promises & pledge_flags::DLOPEN == 0 {
        r |= NO_DLOPEN;
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    // Test PIDs chosen high to avoid collisions with any potential
    // system PIDs (and remaining < MAX_TRACKED_PIDS).
    const P_A: u32 = 700;
    const P_B: u32 = 701;
    const P_CHILD: u32 = 702;

    fn reset(pids: &[u32]) {
        for &p in pids {
            clear_process_restrictions(p);
        }
    }

    /// Default = no restriction (boot-safe). `restrict_process` hardens; init
    /// and out-of-range PIDs are rejected.
    #[test]
    fn restrict_is_monotonic_and_guarded() {
        reset(&[P_A]);
        assert_eq!(process_restrictions(P_A), 0, "défaut = non restreint");

        assert!(restrict_process(P_A, restriction_flags::NO_FORK));
        assert!(process_restrictions(P_A) & restriction_flags::NO_FORK != 0);

        // Monotonic addition: the first restriction remains present.
        assert!(restrict_process(P_A, restriction_flags::NO_NETWORK));
        let r = process_restrictions(P_A);
        assert!(r & restriction_flags::NO_FORK != 0 && r & restriction_flags::NO_NETWORK != 0);

        // init cannot be restricted (RULE PLEDGE-03).
        assert!(!restrict_process(INIT_PID, restriction_flags::NO_FORK));
        assert_eq!(process_restrictions(INIT_PID), 0);

        // Out-of-range PID → untrackable.
        assert!(!restrict_process(
            MAX_TRACKED_PIDS as u32,
            restriction_flags::NO_FORK
        ));
        assert_eq!(process_restrictions(MAX_TRACKED_PIDS as u32 + 5), 0);

        reset(&[P_A]);
    }

    /// Recycling (clear) starts from a blank slate.
    #[test]
    fn clear_resets_slot() {
        reset(&[P_B]);
        assert!(restrict_process(P_B, restriction_flags::SANDBOX_FULL));
        assert!(process_restrictions(P_B) != 0);
        clear_process_restrictions(P_B);
        assert_eq!(process_restrictions(P_B), 0);
    }

    /// Fork child inherits (at least) parent restrictions.
    #[test]
    fn child_inherits_parent_restrictions() {
        reset(&[P_A, P_CHILD]);
        assert!(restrict_process(P_A, restriction_flags::NO_EXEC));
        inherit_restrictions(P_A, P_CHILD);
        assert!(
            process_restrictions(P_CHILD) & restriction_flags::NO_EXEC != 0,
            "le fils doit hériter NO_EXEC"
        );
        reset(&[P_A, P_CHILD]);
    }

    /// Syscall->restriction mapping covers create-process / exec / network.
    #[test]
    fn syscall_mask_maps_dangerous_syscalls() {
        use restriction_flags::*;
        assert!(syscall_restriction_mask(numbers::SYS_FORK) & NO_FORK != 0);
        assert!(syscall_restriction_mask(numbers::SYS_CLONE) & NO_PROCESS_CREATE != 0);
        assert!(syscall_restriction_mask(numbers::SYS_EXECVE) & NO_EXEC != 0);
        assert!(syscall_restriction_mask(numbers::SYS_SOCKET) & NO_NETWORK != 0);
        // Benign syscall (read=0) is never filtered by this mechanism.
        assert_eq!(syscall_restriction_mask(numbers::SYS_READ), 0);
    }

    /// `trust_for_pid`: init = System, unknown = Normal.
    #[test]
    fn trust_derivation_init_and_default() {
        assert_eq!(trust_for_pid(INIT_PID), TrustLevel::System);
        assert_eq!(trust_for_pid(P_A), TrustLevel::Normal);
    }

    /// TIER 2.10 — `pledge()`: missing promise becomes an enforced restriction;
    /// all promises → nothing to restrict.
    #[test]
    fn pledge_maps_absent_promises_to_restrictions() {
        use crate::security::isolation::pledge::pledge_flags;
        use restriction_flags::*;

        // STDIO alone (not PROC/EXEC/INET) → fork+exec+network restricted.
        let r = pledge_promises_to_restrictions(pledge_flags::STDIO);
        assert!(r & NO_FORK != 0 && r & NO_PROCESS_CREATE != 0);
        assert!(r & NO_EXEC != 0);
        assert!(r & NO_NETWORK != 0);

        // PROC|EXEC|INET|RPATH|WPATH|CPATH|UNIX_ABSTRACT|DLOPEN promised → no restriction.
        let none = pledge_promises_to_restrictions(
            pledge_flags::PROC
                | pledge_flags::EXEC
                | pledge_flags::INET
                | pledge_flags::RPATH
                | pledge_flags::WPATH
                | pledge_flags::CPATH
                | pledge_flags::UNIX_ABSTRACT
                | pledge_flags::DLOPEN,
        );
        assert_eq!(none, 0);

        // Missing UNIX_ABSTRACT / DLOPEN → restricted by default (S2/S3).
        let base_no_abs = pledge_promises_to_restrictions(
            pledge_flags::PROC | pledge_flags::EXEC | pledge_flags::UNIX | pledge_flags::RPATH,
        );
        assert_eq!(base_no_abs & NO_NETWORK, 0);
        assert!(base_no_abs & NO_UNIX_ABSTRACT != 0);
        assert!(base_no_abs & NO_DLOPEN != 0);

        // RPATH without WPATH/CPATH → FS_READONLY only (not NO_FS).
        let ro = pledge_promises_to_restrictions(
            pledge_flags::PROC | pledge_flags::EXEC | pledge_flags::INET | pledge_flags::RPATH,
        );
        assert_eq!(ro & NO_FS, 0);
        assert!(ro & FS_READONLY != 0);

        // INET alone → network allowed, fork/exec restricted.
        let net_only = pledge_promises_to_restrictions(pledge_flags::INET);
        assert_eq!(net_only & NO_NETWORK, 0);
        assert!(net_only & NO_FORK != 0 && net_only & NO_EXEC != 0);
    }

    /// FIX-07 / VAR-08: Quarantined process is blocked on IPC, mmap, kill, prctl, ptrace,
    /// and lifting quarantine restores prior `exo_pledge()` restrictions (RULE PLEDGE-01).
    #[test]
    fn fix07_quarantine_blocks_escape_syscalls_and_release_preserves_pledge() {
        use super::super::verify::{verify_syscall, AccessError};
        use restriction_flags::*;

        const P_VAR08: u32 = 718;
        reset(&[P_VAR08]);

        // 1. Process pledges NO_NETWORK | NO_EXEC.
        assert!(record_pledge_restrictions(
            P_VAR08,
            NO_NETWORK | NO_EXEC | PLEDGE_ACTIVE
        ));

        // 2. exo_shield quarantines the PID.
        assert!(quarantine_process(P_VAR08));
        let ctx_q = context_for_caller(P_VAR08, P_VAR08);
        assert_eq!(verify_syscall(&ctx_q, numbers::SYS_EXO_IPC_SEND), Err(AccessError::Denied));
        assert_eq!(verify_syscall(&ctx_q, numbers::SYS_MMAP), Err(AccessError::Denied));
        assert_eq!(verify_syscall(&ctx_q, numbers::SYS_KILL), Err(AccessError::Denied));
        assert_eq!(verify_syscall(&ctx_q, numbers::SYS_PRCTL), Err(AccessError::Denied));
        assert_eq!(verify_syscall(&ctx_q, numbers::SYS_PTRACE), Err(AccessError::Denied));
        assert_eq!(verify_syscall(&ctx_q, numbers::SYS_DMA_ALLOC), Err(AccessError::Denied));

        // It can still end: nothing else frees what it holds, nor wakes its parent.
        assert!(verify_syscall(&ctx_q, numbers::SYS_EXIT).is_ok());
        assert!(verify_syscall(&ctx_q, numbers::SYS_EXIT_GROUP).is_ok());
        // Nothing more: neither writing, nor ending someone else.
        assert_eq!(verify_syscall(&ctx_q, numbers::SYS_WRITE), Err(AccessError::Denied));
        assert_eq!(verify_syscall(&ctx_q, numbers::SYS_TGKILL), Err(AccessError::Denied));

        // 3. Release quarantine -> SANDBOX_FULL lifted, but prior pledge MUST survive!
        assert!(release_process_quarantine(P_VAR08));
        let r_after = process_restrictions(P_VAR08);
        assert_eq!(r_after & SANDBOX_FULL, 0, "quarantine bit lifted");
        assert_ne!(r_after & NO_NETWORK, 0, "PLEDGE-01: NO_NETWORK must survive release");
        assert_ne!(r_after & NO_EXEC, 0, "PLEDGE-01: NO_EXEC must survive release");
        let ctx_after = context_for_caller(P_VAR08, P_VAR08);
        assert_eq!(verify_syscall(&ctx_after, numbers::SYS_SOCKET), Err(AccessError::Denied));
        assert_eq!(verify_syscall(&ctx_after, numbers::SYS_EXECVE), Err(AccessError::Denied));
        assert!(verify_syscall(&ctx_after, numbers::SYS_MMAP).is_ok());

        reset(&[P_VAR08]);
    }
}
