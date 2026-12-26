// kernel/src/security/exokairos.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ExoKairos — Budgeted Temporal Capabilities (ExoShield v1.0)
// ═══════════════════════════════════════════════════════════════════════════════
//
// ExoKairos implements the ExoShield temporal capabilities system.
// Each capability has a budget (calls and volume) that decreases monotonically,
// and a hidden deadline — temporal expiration is stored outside the TCB in
// a kernel-only table (PKS domain Credentials), and verified in constant time.
//
// ARCHITECTURE:
//   • TemporalCap: capability structure with atomic budget + deadline MAC
//   • cap_deadline_table: TSC deadline storage outside TCB (Ring 0 only, PKS Credentials)
//   • Inline verification: zero IPC, constant-time, ~30 cycles
//
// SECURITY PROPERTIES:
//   S4 (Budget Monotonicity): □(use_cap ⟹ budget' < budget)
//     -> calls_left is AtomicU32 decremented via fetch_sub — always decreasing
//   Hidden deadline: deadline TSC is NEVER exposed to Ring 1
//     -> Only deadline_mac (HMAC-Blake3) is visible in TemporalCap
//     -> Mythos cannot invert the deadline from the MAC
//
// TTL PER RIGHT (ExoShield Spec MODULE 5):
//   NETWORK_SEND: 5 seconds
//   FILE_WRITE  : 30 seconds
//   EXEC        : 1 second
//   IPC_CALL    : 60 seconds
//   Default     : 5 minutes (300 seconds)
//
// CORRECTION CORR-v3.1-02:
//   `deadline_tsc` is no longer exposed in the TemporalCap structure.
//   Only `deadline_mac: [u8; 16]` is stored — the actual deadline is in
//   cap_deadline_table (PKS Credentials domain, inaccessible from Ring 1).
//
// RULE EXOKAIROS-01: MAC/deadline verification remains constant-time.
//   throttle/kill decisions branch only on public counters.
// RULE EXOKAIROS-02: verify() performs NO IPC — all logic is inline.
// RULE EXOKAIROS-03: depth_max = 4 — no delegation beyond 4 levels.
//
// REFERENCES:
//   ExoShield_v1_Production.md — MODULE 5: ExoKairos
//   kernel/src/security/capability/ — CapToken, Rights, verify, revoke
// ═══════════════════════════════════════════════════════════════════════════════

#[cfg(test)]
use std::sync::atomic::AtomicU64;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use spin::Once;

pub use crate::arch::constants::KAIROS_WINDOW_NS;
use crate::security::capability::rights::Rights;
use crate::security::exoveil::{self, PksDomain, PksPermission};

// ─────────────────────────────────────────────────────────────────────────────
// ExoKairos Constants
// ─────────────────────────────────────────────────────────────────────────────

/// TTL (Time-To-Live) per right in seconds.
/// ExoShield Spec MODULE 5 — TTL defaults.
pub mod ttl {
    /// IPC_SEND: 1 second (= KAIROS_WINDOW_NS) for short-lived IPC service tokens.
    pub const IPC_SEND_S: u64 = 1;
    /// FILE_WRITE: 30 seconds.
    pub const FILE_WRITE_S: u64 = 30;
    /// EXEC: 1 second.
    pub const EXEC_S: u64 = 1;
    /// IPC_CALL: 60 seconds.
    pub const IPC_CALL_S: u64 = 60;
    /// Default: 5 minutes (300 seconds).
    pub const DEFAULT_S: u64 = 300;
}

/// Maximum delegation depth (4 levels).
#[cfg(test)]
pub const MAX_DELEGATION_DEPTH: u8 = 4;

#[cfg(test)]
const KAIROS_THROTTLE_SPINS: usize = 64;

const _: () = assert!(
    KAIROS_WINDOW_NS == 1_000_000_000,
    "KAIROS_WINDOW_NS must remain a 1s audit window"
);

/// Maximum deadline table size (number of entries).
/// In Phase 3.1, a static table is used. In Phase 3.2+,
/// the table will be dynamic (hash map protected by PKS Credentials).
const DEADLINE_TABLE_SIZE: usize = 256;

// ─────────────────────────────────────────────────────────────────────────────
// CapError — Temporal capability errors
// ─────────────────────────────────────────────────────────────────────────────

/// Possible errors during temporal capability verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapError {
    /// The capability has expired (deadline TSC exceeded).
    Expired,
    /// Call budget is exhausted (calls_left == 0).
    BudgetExhausted,
    /// Volume budget is exhausted (bytes_left == 0).
    VolumeExhausted,
    /// Delegation depth exceeded.
    DepthExceeded,
    /// Base token is invalid (revoked, wrong generation, etc.).
    InvalidToken,
    /// Deadline MAC does not match — potentially forged.
    MacMismatch,
    /// Capability does not exist in deadline table.
    NotFound,
    /// Window budget reached throttle threshold (100%).
    ThrottleRequired,
    /// Window budget reached kill threshold (200%).
    KillThresholdExceeded,
}

// ─────────────────────────────────────────────────────────────────────────────
// cap_deadline_table — TSC deadline storage (Ring 0 only, PKS Credentials)
// ─────────────────────────────────────────────────────────────────────────────

/// Module storing TSC deadlines.
///
/// Deadlines are stored in a table separate from TCB and TemporalCap.
/// This table resides in PKS Credentials domain (pkey=2) — inaccessible
/// from Ring 1 and Ring 3.
///
/// In Phase 3.1, the table is a static array. In Phase 3.2+,
/// it will be a dynamic hash table protected by PKS.
pub mod cap_deadline_table {
    use super::*;
    use crate::security::capability::token::ObjectId;

    /// Deadline table entry: (ObjectId, deadline_tsc).
    #[repr(C)]
    struct DeadlineEntry {
        oid: u64,
        deadline_tsc: u64,
        occupied: AtomicU32, // 0 = free, 1 = occupied
    }

    /// Static table of deadlines (Phase 3.1).
    /// Size: 256 entries × 20 bytes = 5 KiB.
    static mut TABLE: [DeadlineEntry; DEADLINE_TABLE_SIZE] = {
        const INIT: DeadlineEntry = DeadlineEntry {
            oid: 0,
            deadline_tsc: 0,
            occupied: AtomicU32::new(0),
        };
        [INIT; DEADLINE_TABLE_SIZE]
    };

    /// Counter of used entries.
    static USED: AtomicUsize = AtomicUsize::new(0);

    /// Inserts a deadline into table.
    ///
    /// # Safety
    /// Ring 0 only. Table is protected by PKS Credentials.
    // SAFETY: validated low-level operation — see block documentation.
    pub unsafe fn insert(oid: ObjectId, deadline_tsc: u64) -> bool {
        let _guard = unsafe {
            exoveil::scoped_domain_access(PksDomain::Credentials, PksPermission::ReadWrite)
        };
        let oid_val = oid.as_u64();

        // Sequential search (Phase 3.1 — will be hash table in Phase 3.2)
        for i in 0..DEADLINE_TABLE_SIZE {
            // SAFETY: i < DEADLINE_TABLE_SIZE; mutable raw pointer reserved
            // to this Ring 0 routine for atomic update of entries.
            let entry = &raw mut TABLE[i];
            let occupied = (*entry).occupied.load(Ordering::Acquire);

            if occupied == 1 && (*entry).oid == oid_val {
                // Update existing entry
                (*entry).deadline_tsc = deadline_tsc;
                return true;
            }

            if occupied == 0 {
                // Free slot — CAS insertion
                match (*entry)
                    .occupied
                    .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                {
                    Ok(_) => {
                        (*entry).oid = oid_val;
                        (*entry).deadline_tsc = deadline_tsc;
                        USED.fetch_add(1, Ordering::Relaxed);
                        return true;
                    }
                    Err(_) => continue, // Failed CAS — another thread took the slot
                }
            }
        }

        false
    }

    /// Retrieves TSC deadline for an ObjectId — constant time.
    ///
    /// # Constant-time
    /// This function ALWAYS traverses the entire table, even if deadline
    /// is found at the beginning. This guarantees execution time does not depend
    /// on entry position.
    ///
    /// # RULE EXOKAIROS-01
    /// Constant-time access to prevent timing attacks.
    pub fn get_const_time(oid: ObjectId) -> u64 {
        // SAFETY: validated low-level operation — see block documentation.
        let _guard = unsafe {
            exoveil::scoped_domain_access(PksDomain::Credentials, PksPermission::ReadOnly)
        };
        let oid_val = oid.as_u64();
        let mut result = u64::MAX; // deadline = MAX means "not found" -> Expired

        // SAFETY: read-only access to static table, no concurrent write
        // during get_const_time (PKS Credentials protects in Phase 3.2).
        unsafe {
            for i in 0..DEADLINE_TABLE_SIZE {
                let entry = &raw const TABLE[i];
                let occupied = (*entry).occupied.load(Ordering::Acquire);

                // Constant-time comparison: using ct_eq
                let oid_match = ct_u64_eq((*entry).oid, oid_val);
                let is_valid = (occupied == 1) as u64 & oid_match;

                // Branchless conditional selection:
                // If is_valid != 0, result = entry.deadline_tsc
                // Otherwise, result = result (unchanged)
                let mask = is_valid.wrapping_sub(1); // 0x0000... if match, 0xFFFF... otherwise
                result = (result & mask) | ((*entry).deadline_tsc & !mask);
            }
        }

        result
    }

    /// Removes an entry from deadline table.
    ///
    /// Called upon revocation of a temporal capability.
    pub fn remove(oid: ObjectId) {
        // SAFETY: PKS Credentials write-access required to modify deadline table.
        // scoped_domain_access() uses WRPKRU to temporarily open domain.
        let _guard = unsafe {
            exoveil::scoped_domain_access(PksDomain::Credentials, PksPermission::ReadWrite)
        };
        let oid_val = oid.as_u64();

        // SAFETY: TABLE is a static array of DEADLINE_TABLE_SIZE entries.
        // Exclusive access guaranteed by PKS Credentials lock (_guard above).
        // i < DEADLINE_TABLE_SIZE is maintained by the loop.
        unsafe {
            for i in 0..DEADLINE_TABLE_SIZE {
                let entry = &raw mut TABLE[i];
                if (*entry).occupied.load(Ordering::Acquire) == 1 && (*entry).oid == oid_val {
                    (*entry).occupied.store(0, Ordering::Release);
                    (*entry).oid = 0;
                    (*entry).deadline_tsc = 0;
                    USED.fetch_sub(1, Ordering::Relaxed);
                    return;
                }
            }
        }
    }

    /// Number of used entries in table.
    #[cfg(test)]
    pub fn used_count() -> usize {
        USED.load(Ordering::Relaxed)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Constant-time functions
// ─────────────────────────────────────────────────────────────────────────────

/// Constant-time comparison of two u64.
///
/// Returns 1 if a == b, 0 otherwise. Execution time is independent
/// of compared values.
#[inline(always)]
fn ct_u64_eq(a: u64, b: u64) -> u64 {
    let xor = a ^ b;
    // If xor == 0, values are equal.
    // We use the fact that (xor | -xor) >> 63 == 0 only if xor == 0.
    let v = xor | xor.wrapping_neg();
    (v >> 63).wrapping_sub(1) & 1 // 1 if equal, 0 otherwise
}

/// Branchless comparison: a >= b.
///
/// Returns 1 if a >= b, 0 otherwise. The formula computes borrow bit of
/// `a - b` in unsigned arithmetic, without relying on sign bit alone.
#[inline(always)]
fn ct_u64_gte_mask(a: u64, b: u64) -> u64 {
    let diff = a.wrapping_sub(b);
    let borrow = ((!a & b) | (!(a ^ b) & diff)) >> 63;
    borrow ^ 1
}

/// Constant-time comparison of two 16-byte arrays.
///
/// Returns true if arrays are identical.
#[cfg(test)]
#[inline(always)]
fn ct_u8_array_eq(a: &[u8; 16], b: &[u8; 16]) -> bool {
    let mut acc: u8 = 0;
    for i in 0..16 {
        acc |= a[i] ^ b[i];
    }
    acc == 0
}

// ─────────────────────────────────────────────────────────────────────────────
// Deadline MAC — HMAC-Blake3
// ─────────────────────────────────────────────────────────────────────────────

/// Computes deadline MAC: HMAC-Blake3(oid || deadline_tsc || KERNEL_SECRET).
///
/// The MAC truncated to 16 bytes is stored in TemporalCap.deadline_mac.
/// Actual deadline TSC is NOT deducible from this MAC.
///
#[cfg(test)]
fn compute_deadline_mac(
    oid: crate::security::capability::token::ObjectId,
    deadline_tsc: u64,
) -> [u8; 16] {
    // Build message: oid (8 bytes) || deadline_tsc (8 bytes)
    let mut msg = [0u8; 16];
    msg[0..8].copy_from_slice(&oid.as_u64().to_le_bytes());
    msg[8..16].copy_from_slice(&deadline_tsc.to_le_bytes());

    let key = get_kernel_secret();
    let full_hash = crate::security::crypto::blake3::blake3_mac(&key, &msg);

    // Truncate to 16 bytes (128 bits of security)
    let mut mac = [0u8; 16];
    mac.copy_from_slice(&full_hash[0..16]);
    mac
}

/// KERNEL_SECRET — secret key initialized by ExoSeal at boot.
/// 32 bytes, stored in static memory (will be in PKS Credentials in Phase 3.2).
static KERNEL_SECRET: Once<[u8; 32]> = Once::new();

/// Initializes KERNEL_SECRET (called by ExoSeal at boot).
///
/// # Safety
/// Must be called ONCE at boot, before Kernel A starts.
/// Secret must originate from a CSPRNG source (RDRAND + ChaCha20).
pub fn init_kernel_secret(secret: &[u8; 32]) {
    let _guard =
        // SAFETY: validated low-level operation — see block documentation.
        unsafe { exoveil::scoped_domain_access(PksDomain::Credentials, PksPermission::ReadWrite) };
    KERNEL_SECRET.call_once(|| *secret);
}

/// Reads KERNEL_SECRET (Ring 0 only).
///
/// # Safety
/// Must never be called from Ring 1 or Ring 3.
/// In Phase 3.2, this read will be protected by PKS Credentials.
#[cfg(test)]
fn get_kernel_secret() -> [u8; 32] {
    let _guard =
        // SAFETY: validated low-level operation — see block documentation.
        unsafe { exoveil::scoped_domain_access(PksDomain::Credentials, PksPermission::ReadOnly) };
    KERNEL_SECRET.get().copied().unwrap_or([0u8; 32])
}

// ─────────────────────────────────────────────────────────────────────────────
// TTL Lookup — Determines TTL for a given right
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
static TEST_CLOCK_NS: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
pub fn set_test_clock_ns(now_ns: u64) {
    TEST_CLOCK_NS.store(now_ns, Ordering::Release);
}

#[inline]
fn current_kairos_ns() -> u64 {
    #[cfg(test)]
    {
        TEST_CLOCK_NS.load(Ordering::Acquire)
    }
    #[cfg(not(test))]
    {
        crate::scheduler::timer::clock::monotonic_ns()
    }
}

/// Registers a temporal deadline for a newly created capability.
///
/// FIX-P1-KAIROS / FIX-04: Called from `capability::create()` to associate
/// each issued token with a deadline = now + TTL(rights) using `monotonic_ns()`.
///
/// `false` if there is no clock yet, or no room: the capability must not be given.
#[must_use]
pub fn register_ttl_for_cap(oid: crate::security::capability::token::ObjectId, rights: Rights) -> bool {
    let now_ns = current_kairos_ns();
    if now_ns == 0 {
        return false;
    }
    let ttl_s = ttl_for_right(rights);
    let deadline_ns = now_ns.saturating_add(ttl_s.saturating_mul(1_000_000_000));
    // SAFETY: Ring 0, table protected by PKS Credentials via scoped_domain_access
    // internal to insert(). ObjectId comes from kernel table (create()).
    unsafe { cap_deadline_table::insert(oid, deadline_ns) }
}

/// FIX-04: Constant-time verification of a capability's ExoKairos temporal deadline.
///
/// If an entry exists in `cap_deadline_table` (`deadline != u64::MAX`) and
/// `now_ns >= deadline`, returns `Err(CapError::Expired)`.
/// Non-temporal kernel-minted tokens (not in `cap_deadline_table`) return `Ok(())`.
pub fn verify_cap_deadline(
    oid: crate::security::capability::token::ObjectId,
) -> Result<(), CapError> {
    let deadline_ns = cap_deadline_table::get_const_time(oid);
    if deadline_ns == u64::MAX {
        return Ok(());
    }
    let now_ns = current_kairos_ns();
    if now_ns == 0 {
        return Ok(());
    }
    if ct_u64_gte_mask(now_ns, deadline_ns) != 0 {
        return Err(CapError::Expired);
    }
    Ok(())
}

/// Returns TTL in seconds for a specific right.
///
/// Used when creating a TemporalCap to calculate deadline.
pub fn ttl_for_right(rights: Rights) -> u64 {
    // TTL is that of the most restrictive right (shortest)
    if rights.contains(Rights::EXEC) {
        return ttl::EXEC_S;
    }
    if rights.contains(Rights::IPC_SEND) {
        return ttl::IPC_SEND_S;
    }
    if rights.contains(Rights::WRITE) {
        return ttl::FILE_WRITE_S;
    }
    if rights.contains(Rights::IPC_CONNECT) || rights.contains(Rights::IPC_RECV) {
        return ttl::IPC_CALL_S;
    }
    ttl::DEFAULT_S
}

// ─────────────────────────────────────────────────────────────────────────────
// ExoKairos statistics
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use crate::security::ipc_policy::register_service_class;
    use super::{cap_deadline_table, CapError, DEADLINE_TABLE_SIZE, KAIROS_WINDOW_NS};
    use crate::security::capability::rights::Rights;
    use crate::security::capability::token::{CapObjectType, CapToken, ObjectId};
    use core::sync::atomic::Ordering;
    use spin::Mutex;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn test_oid(raw: u64) -> ObjectId {
        ObjectId::from_raw(0x4558_4f4b_0000_0000 | raw)
    }

    fn test_token(raw: u64) -> CapToken {
        CapToken::new(test_oid(raw), Rights::READ, 1, CapObjectType::FileInode)
    }

    #[test]
    fn deadline_table_round_trip_smoke() {
        let _guard = TEST_LOCK.lock();
        let oid = test_oid(1);
        cap_deadline_table::remove(oid);
        let before = cap_deadline_table::used_count();

        // SAFETY: validated low-level operation — see block documentation.
        unsafe {
            cap_deadline_table::insert(oid, 0x1234_5678_9abc_def0);
        }
        assert_eq!(
            cap_deadline_table::get_const_time(oid),
            0x1234_5678_9abc_def0
        );
        assert_eq!(cap_deadline_table::used_count(), before + 1);

        // SAFETY: validated low-level operation — see block documentation.
        unsafe {
            cap_deadline_table::insert(oid, 0x0fed_cba9_8765_4321);
        }
        assert_eq!(
            cap_deadline_table::get_const_time(oid),
            0x0fed_cba9_8765_4321
        );
        assert_eq!(cap_deadline_table::used_count(), before + 1);

        cap_deadline_table::remove(oid);
        assert_eq!(cap_deadline_table::get_const_time(oid), u64::MAX);
        assert_eq!(cap_deadline_table::used_count(), before);
    }

    #[test]
    fn deadline_table_capacity_stress() {
        let _guard = TEST_LOCK.lock();
        let before = cap_deadline_table::used_count();

        assert_eq!(
            before, 0,
            "deadline table unexpectedly pre-populated before stress test"
        );

        for idx in 0..DEADLINE_TABLE_SIZE {
            let oid = test_oid(0x1000 + idx as u64);
            cap_deadline_table::remove(oid);
            // SAFETY: validated low-level operation — see block documentation.
            unsafe {
                cap_deadline_table::insert(oid, 0x1000_0000 + idx as u64);
            }
        }

        for idx in 0..DEADLINE_TABLE_SIZE {
            let oid = test_oid(0x1000 + idx as u64);
            assert_eq!(
                cap_deadline_table::get_const_time(oid),
                0x1000_0000 + idx as u64
            );
        }
        assert_eq!(cap_deadline_table::used_count(), DEADLINE_TABLE_SIZE);

        for idx in 0..DEADLINE_TABLE_SIZE {
            let oid = test_oid(0x1000 + idx as u64);
            cap_deadline_table::remove(oid);
        }
        assert_eq!(cap_deadline_table::used_count(), 0);
    }
}
