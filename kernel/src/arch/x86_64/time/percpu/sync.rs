// kernel/src/arch/x86_64/time/percpu/sync.rs
//
// ════════════════════════════════════════════════════════════════════════════════
// Inter-processor TSC synchronization (SMP boot)
// ════════════════════════════════════════════════════════════════════════════════
//
// ## Problem
//   On multi-socket systems and after INIT/SIPI, CPUs can hold different
//   TSC values. Reading RDTSC on CPU 2 might return a value shifted
//   by ±50,000 ns relative to the BSP.
//
//   RULE TSC-SYNC-01: Measure the TSC offset of each AP (Application Processor)
//     relative to the BSP (Bootstrap Processor) during SMP boot.
//
// ## Method: IPI Round-Trip Timing
//   1. BSP records tsc_bsp_start = RDTSCP()
//   2. BSP sends an IPI to the AP
//   3. AP responds with its value tsc_ap = RDTSCP() upon receiving the IPI
//   4. BSP records tsc_bsp_end = RDTSCP()
//   5. Estimated propagation = (tsc_bsp_end - tsc_bsp_start) / 2
//   6. Offset = tsc_ap - (tsc_bsp_start + propagation) [in TSC cycles]
//
//   For ktime: if offset > 0 -> AP is ahead  -> subtract offset.
//              if offset < 0 -> AP is behind -> add |offset|.
//
// ## Modern processor alternative
//   On multi-socket Intel with TSC_ADJUST MSR (Skylake+), offsets are
//   managed by firmware (BIOS resets TSC to 0 via INIT). In this case,
//   we verify consistency and adopt the BIOS offset if < threshold.
//
// ## Phase 1 Limitation
//   IPI infrastructure (LAPIC ICR) is not yet available.
//   We use a simplified mechanism: the BSP reads TSC right before
//   unlocking the AP, the AP reads its own right after wake-up.
//   Precision is ~100–500 ns (sufficient to correct microsecond skews).
//
// ════════════════════════════════════════════════════════════════════════════════

use crate::arch::x86_64::time::ktime;

// ── Inter-CPU communication area ──────────────────────────────────────────────
//
// These arrays are shared between BSP and APs during the sync procedure.
// Usage: each AP writes into the slot corresponding to its CPU ID.

// ── BSP init ──────────────────────────────────────────────────────────────────

/// Initializes BSP per-CPU data (CPU 0).
/// BSP offset is always 0 (reference).
pub fn init_bsp_percpu() {
    // SAFETY: cpu_id = 0, offset = 0. BSP is always the reference.
    unsafe {
        ktime::store_tsc_offset(0, 0);
    }
}
