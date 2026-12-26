// kernel/src/memory/integrity/canary.rs
//
// Stack canary — generation, per-CPU storage and verification.
//
// Principle:
//   - At init, a pseudo-random value is generated via RDTSC + XOR.
//   - This value is placed into the table CANARY_TABLE[cpu_id] (read-only
//     after init).
//   - The prologue of each instrumented function reads the current value and
//     pushes it onto its stack frame. The epilogue re-checks.
//   - In case of divergence -> `canary_violation_handler`.
//
// Exo-OS adds a second level: "thread canary" stored in the TCB,
// initialized with the value cpu_canary XOR tid.
//
// LAYER 0 — no dependency on scheduler/process/ipc/fs.

use core::sync::atomic::{AtomicBool, AtomicU64};
// FIX-CANARY-01: import MAX_CPUS from canonical source.
// Prevents silent divergence if MAX_CPUS changes in constants.rs.
use crate::memory::core::constants::MAX_CPUS;

// ─────────────────────────────────────────────────────────────────────────────
// Per-CPU Canary Table
// ─────────────────────────────────────────────────────────────────────────────

/// A slot in the canary table.
/// `align(64)` avoids false sharing between adjacent CPUs.
#[repr(C, align(64))]
struct CanarySlot {
    value: AtomicU64,
    generation: AtomicU64,
    initialized: AtomicBool,
    _pad: [u8; 39],
}

/// CPU canary table — MAX_CPUS * 64 bytes = 16 KiB.
struct CanaryTable {
    slots: [CanarySlot; MAX_CPUS],
}

/// # SAFETY: access by exclusive cpu_id -> Sync guaranteed by usage protocol.
unsafe impl Sync for CanaryTable {}

/// Const construction of the table.
/// Stable Rust does not yet support `[CanarySlot::uninit(); N]` for N > 0
/// with non-Copy types. We bypass with a repetition macro.
macro_rules! canary_table_init {
    () => {
        CanaryTable {
            slots: {
                // SAFETY: CanarySlot #[repr(C)] without invalid padding; zeroes = CANARY_UNINIT initial.
                unsafe { core::mem::transmute::<[u8; MAX_CPUS * 64], [CanarySlot; MAX_CPUS]>([0u8; MAX_CPUS * 64]) }
            }
        }
    }
}

// FIX-CANARY-01: compile-time assertions — detect any divergence
// if MAX_CPUS or CanarySlot change.
const _: () = assert!(
    core::mem::size_of::<CanarySlot>() == 64,
    "FIX-CANARY-01: CanarySlot doit faire exactement 64 octets (cache line)"
);
const _: () = assert!(
    core::mem::size_of::<CanaryTable>() == MAX_CPUS * 64,
    "FIX-CANARY-01: CanaryTable doit faire MAX_CPUS * 64 octets"
);
