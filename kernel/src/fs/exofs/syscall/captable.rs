//! captable.rs — REAL capability binding for ExoFS (TIER 0 security v0.2.0).
//!
//! Replaces the fake `verify_cap` (self-declared bitmask passed by the caller) with a
//! lookup in the calling process's **real** capability table
//! (`pcb.cap_table`, already in the PCB, inherited on fork).
//!
//! Model: **object_id-keyed**. An ExoFS capability = `(object_id -> rights, generation)`
//! with `type_tag = FileInode`. Rights are the **raw ExoFS bits** stored in the
//! cap's `rights` field (`CapTable` is bit-agnostic; `Rights::contains`
//! is a proper bitwise subset test). Mint on open, check on every
//! operation, revoke by generation.
//!
//! RULE SEC-CAP-01: no privileged ExoFS operation may authorize itself on a
//!                  caller-provided bitmask — always consult `cap_table`.

use crate::fs::exofs::core::types::BlobId;
use crate::process::core::pid::Pid;
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::security::capability::{CapObjectType, ObjectId as CapObjectId, Rights};

use super::validation::{required_right_for, CapabilityType, EACCES, EPERM};

/// "Filesystem root" object — target of capabilities for global operations
/// (gc, quota, snapshot, import) that do not apply to a specific object.
/// Granted to init (PID1) at boot, delegated to authorized services.
pub const FS_ROOT_OBJECT_ID: u64 = 0;

/// Caller process PID (current TCB via percpu). `None` outside process context
/// (internal kernel call, or host test where `gs` is not a TCB -> do NOT read `gs`).
///
/// SEMANTICS: in production ExoFS syscalls are ALWAYS called from the
/// userspace dispatch (a current process exists). `None` only occurs in
/// kernel/test context = **privileged** -> `grant`/`check` helpers treat `None` as
/// "allowed/no-op" (cf. RULE SEC-CAP-01, audit assumption H1).
#[cfg(test)]
#[inline]
fn caller_pid() -> Option<u32> {
    None
}

#[cfg(not(test))]
#[inline]
fn caller_pid() -> Option<u32> {
    // SAFETY: read the current TCB pointer published by the scheduler in percpu.
    let tcb_raw = unsafe { crate::arch::x86_64::smp::percpu::read_current_tcb() };
    if tcb_raw == 0 {
        return None;
    }
    // SAFETY: tcb_raw != 0; points to the live TCB of the current thread.
    let tcb = unsafe { &*(tcb_raw as *const crate::scheduler::core::task::ThreadControlBlock) };
    Some(tcb.pid.0)
}

#[inline]
fn cap_oid(object_id: u64) -> CapObjectId {
    CapObjectId::from_raw(object_id)
}

/// Converts an ExoFS BlobId into a u64 key for `cap_table`.
///
/// The ExoFS `ObjectId` is a 32-byte blake3 hash (content-addressed). `CapTable`
/// is indexed by `u64` -> derive a stable key = the first 8 bytes of the hash
/// (sufficient collision resistance, as the hash is already cryptographic).
#[inline]
pub fn object_id_of_blob(blob_id: &BlobId) -> u64 {
    let oid = crate::fs::exofs::core::types::object_id_from_blob_id(blob_id);
    u64::from_le_bytes([
        oid.0[0], oid.0[1], oid.0[2], oid.0[3], oid.0[4], oid.0[5], oid.0[6], oid.0[7],
    ])
}

/// Grants the current process an ExoFS capability on `object_id` with `exofs_rights`
/// (raw ExoFS bits). Idempotent: re-granting updates the rights.
pub fn grant_object_cap(object_id: u64, exofs_rights: u32) -> Result<(), i64> {
    let pid = match caller_pid() {
        Some(p) => p,
        None => return Ok(()), // kernel/test context (privileged) -> no-op
    };
    let pcb = PROCESS_REGISTRY.find_by_pid(Pid(pid)).ok_or(EPERM)?;
    pcb.cap_table
        .grant(
            cap_oid(object_id),
            Rights::from_bits_truncate(exofs_rights),
            CapObjectType::FileInode,
        )
        .map(|_| ())
        .map_err(|_| EPERM)
}

/// Grants an ExoFS capability to an **explicit** PID (init bootstrap, delegation).
pub fn grant_object_cap_to(pid: u32, object_id: u64, exofs_rights: u32) -> Result<(), i64> {
    let pcb = PROCESS_REGISTRY.find_by_pid(Pid(pid)).ok_or(EPERM)?;
    pcb.cap_table
        .grant(
            cap_oid(object_id),
            Rights::from_bits_truncate(exofs_rights),
            CapObjectType::FileInode,
        )
        .map(|_| ())
        .map_err(|_| EPERM)
}

/// Verifies that the current process holds a `FileInode` capability on `object_id`
/// covering **at least** the `required` rights (ExoFS bits). Returns `EACCES` otherwise.
pub fn check_object_cap(object_id: u64, required: u32) -> Result<(), i64> {
    let pid = match caller_pid() {
        Some(p) => p,
        None => return Ok(()), // kernel/test context (privileged) -> allowed
    };
    let pcb = PROCESS_REGISTRY.find_by_pid(Pid(pid)).ok_or(EPERM)?;
    if pcb.cap_table.check_object(
        cap_oid(object_id),
        Rights::from_bits_truncate(required),
        CapObjectType::FileInode,
    ) {
        Ok(())
    } else {
        Err(EACCES)
    }
}

/// **fd** variant: derives `object_id` from the ExoFS fd table.
pub fn check_object_cap_fd(fd: u32, required: u32) -> Result<(), i64> {
    let blob_id = super::object_fd::OBJECT_TABLE
        .blob_id_of(fd)
        .map_err(|_| EPERM)?;
    check_object_cap(object_id_of_blob(&blob_id), required)
}

/// Variant for an already resolved **blob_id** (paths).
pub fn check_object_cap_blob(blob_id: &BlobId, required: u32) -> Result<(), i64> {
    check_object_cap(object_id_of_blob(blob_id), required)
}

/// Variant for **global** operations (gc/quota/snapshot/import): requires a
/// capability on the root object `FS_ROOT_OBJECT_ID`.
pub fn check_fs_root_cap(required: u32) -> Result<(), i64> {
    check_object_cap(FS_ROOT_OBJECT_ID, required)
}

// ─────────────────────────────────────────────────────────────────────────────
// Wrappers by CapabilityType (minimal churn at call sites — replace verify_cap)
// ─────────────────────────────────────────────────────────────────────────────

/// Op on an **fd**: checks the fd object's cap for the required right.
#[inline]
pub fn check_fd(fd: u32, cap: CapabilityType) -> Result<(), i64> {
    check_object_cap_fd(fd, required_right_for(cap))
}

/// Op on a resolved **blob_id** (path): checks the cap for the required right.
#[inline]
pub fn check_blob(blob_id: &BlobId, cap: CapabilityType) -> Result<(), i64> {
    check_object_cap_blob(blob_id, required_right_for(cap))
}

/// **Global** op (gc/quota/snapshot/import): requires the cap on FS_ROOT.
#[inline]
pub fn check_root(cap: CapabilityType) -> Result<(), i64> {
    check_fs_root_cap(required_right_for(cap))
}

/// Releases an object's capability (close/delete). Best-effort.
pub fn revoke_object_cap(object_id: u64) {
    if let Some(pid) = caller_pid() {
        if let Some(pcb) = PROCESS_REGISTRY.find_by_pid(Pid(pid)) {
            let _ = pcb.cap_table.remove(cap_oid(object_id));
        }
    }
}

/// ExoFS rights granted on open, derived from POSIX open flags.
///
/// FIX-10: protected system paths (`/etc`, `/sbin`, `/bin`, `/lib`, `/usr`, `/boot`)
/// never receive write/create/delete rights for a non-root caller.
pub fn rights_from_open_flags_for_path(flags: u32, path: &[u8], is_root: bool) -> u32 {
    use super::object_fd::open_flags;
    use crate::fs::exofs::core::rights::{
        RIGHT_CREATE, RIGHT_DELETE, RIGHT_INSPECT_CONTENT, RIGHT_LIST, RIGHT_READ, RIGHT_SETMETA,
        RIGHT_STAT, RIGHT_WRITE,
    };
    let mut r = RIGHT_STAT | RIGHT_LIST;
    if open_flags::can_read(flags) {
        r |= RIGHT_READ | RIGHT_INSPECT_CONTENT;
    }
    let protected = crate::syscall::fs_bridge::path_ops::operations::is_protected_system_path(path);
    if open_flags::can_write(flags) && (is_root || !protected) {
        r |= RIGHT_WRITE | RIGHT_CREATE | RIGHT_DELETE | RIGHT_SETMETA;
    }
    r
}

/// Compat wrapper for opening an object without a known path (checks raw flags).
pub fn rights_from_open_flags(flags: u32) -> u32 {
    rights_from_open_flags_for_path(flags, b"/tmp/anon", true)
}

// ─────────────────────────────────────────────────────────────────────────────
// TIER 0.6 — end-to-end tests of the ExoFS capability foundation
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tier06_e2e_tests {
    //! End-to-end proof of the exact requested scenario (PLAN-SECURITE-V020 §0.6):
    //!   1. process WITHOUT cap -> operation **denied**;
    //!   2. cap granted (minted on open, rights **derived from real flags**) -> **allowed**,
    //!      and bounded (RDONLY does not allow WRITE, cap only covers the target object);
    //!   3. revocation (close/delete) -> **denied** again.
    //!
    //! Exercises the REAL `rights_from_open_flags` derivation and the REAL `CapTable`
    //! (== `pcb.cap_table` in production). `grant_object_cap`/`check_object_cap` helpers
    //! are pid-gated (no-op in host tests, cf. `caller_pid()`), so we target the table
    //! directly — the exact object those helpers manipulate in production.
    use super::*;
    use crate::fs::exofs::core::rights::{
        RIGHT_CREATE, RIGHT_DELETE, RIGHT_INSPECT_CONTENT, RIGHT_LIST, RIGHT_READ, RIGHT_SETMETA,
        RIGHT_STAT, RIGHT_WRITE,
    };
    use crate::fs::exofs::syscall::object_fd::open_flags;
    use crate::security::capability::CapTable;

    #[inline]
    fn r(bits: u32) -> Rights {
        Rights::from_bits_truncate(bits)
    }

    /// Derivation of rights from open flags is accurate and **bounded**.
    #[test]
    fn open_flags_derive_exact_rights() {
        // RDONLY: read + metadata, NO write rights.
        let ro = rights_from_open_flags(open_flags::O_RDONLY);
        assert_eq!(ro & RIGHT_READ, RIGHT_READ);
        assert_eq!(ro & RIGHT_INSPECT_CONTENT, RIGHT_INSPECT_CONTENT);
        assert_eq!(ro & (RIGHT_STAT | RIGHT_LIST), RIGHT_STAT | RIGHT_LIST);
        assert_eq!(ro & RIGHT_WRITE, 0, "RDONLY ne doit JAMAIS accorder WRITE");
        assert_eq!(ro & (RIGHT_CREATE | RIGHT_DELETE | RIGHT_SETMETA), 0);

        // RDWR: read + full write.
        let rw = rights_from_open_flags(open_flags::O_RDWR);
        assert_eq!(rw & RIGHT_READ, RIGHT_READ);
        assert_eq!(rw & RIGHT_WRITE, RIGHT_WRITE);
        assert_eq!(
            rw & (RIGHT_CREATE | RIGHT_DELETE | RIGHT_SETMETA),
            RIGHT_CREATE | RIGHT_DELETE | RIGHT_SETMETA
        );

        // WRONLY: write without read.
        let wo = rights_from_open_flags(open_flags::O_WRONLY);
        assert_eq!(wo & RIGHT_WRITE, RIGHT_WRITE);
        assert_eq!(wo & RIGHT_READ, 0, "WRONLY ne doit pas accorder READ");
    }

    /// E2E: **denied without cap -> allowed after mint (open) -> denied after revocation (close)**.
    #[test]
    fn e2e_deny_then_grant_then_revoke() {
        const OID: u64 = 0x000A_11CE; // object_id (key derived from path blake3)
        let table = CapTable::new(); // == pcb.cap_table of a fresh process

        // (1) WITHOUT cap: every operation is denied.
        assert!(
            !table.check_object(cap_oid(OID), r(RIGHT_READ), CapObjectType::FileInode),
            "un process sans capability ne doit RIEN pouvoir lire"
        );

        // (2) MINT on open (RDONLY): grant exact rights derived from flags.
        let granted = rights_from_open_flags(open_flags::O_RDONLY);
        table
            .grant(cap_oid(OID), r(granted), CapObjectType::FileInode)
            .expect("mint open cap");
        // READ allowed...
        assert!(table.check_object(cap_oid(OID), r(RIGHT_READ), CapObjectType::FileInode));
        // ...but WRITE denied (cap bounded by RDONLY open flags).
        assert!(
            !table.check_object(cap_oid(OID), r(RIGHT_WRITE), CapObjectType::FileInode),
            "une cap RDONLY ne doit JAMAIS autoriser l'écriture"
        );
        // ...and a neighboring object remains inaccessible (cap covers ONLY OID).
        assert!(!table.check_object(cap_oid(OID + 1), r(RIGHT_READ), CapObjectType::FileInode));

        // (3) REVOCATION (close/delete): cap disappears -> denied again.
        table.remove(cap_oid(OID)).expect("revoke on close");
        assert!(
            !table.check_object(cap_oid(OID), r(RIGHT_READ), CapObjectType::FileInode),
            "après close/révocation, l'accès doit être refusé"
        );
    }

    /// E2E: an RDWR cap actually authorizes writing (privilege escalation works).
    #[test]
    fn e2e_rdwr_grants_write() {
        const OID: u64 = 0x0000_0B0B;
        let table = CapTable::new();
        let granted = rights_from_open_flags(open_flags::O_RDWR);
        table
            .grant(cap_oid(OID), r(granted), CapObjectType::FileInode)
            .unwrap();
        assert!(table.check_object(cap_oid(OID), r(RIGHT_WRITE), CapObjectType::FileInode));
        assert!(table.check_object(
            cap_oid(OID),
            r(RIGHT_READ | RIGHT_WRITE),
            CapObjectType::FileInode
        ));
    }
}
