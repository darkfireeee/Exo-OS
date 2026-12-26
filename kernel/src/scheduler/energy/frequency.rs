// kernel/src/scheduler/energy/frequency.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// CPU frequency management — P-states and DVFS
// ═══════════════════════════════════════════════════════════════════════════════
//
// RT scheduling adjusts time budgets taking into account the current
// frequency: a thread whose execution must complete in 1ms at 3GHz
// needs 1.5ms at 2GHz.
//
// There are up to MAX_PSTATES frequency levels available, numbered P0
// (maximum link) to Pn (minimum).
// ═══════════════════════════════════════════════════════════════════════════════

// ─────────────────────────────────────────────────────────────────────────────
// FFI to arch to change P-state
// ─────────────────────────────────────────────────────────────────────────────

extern "C" {
}
