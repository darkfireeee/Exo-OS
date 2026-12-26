// kernel/src/process/state/wakeup.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ProcessWakeupHandler impl DmaWakeupHandler — RULE PROC-02 (DOC4)
// ═══════════════════════════════════════════════════════════════════════════════
//
// Implements the DmaWakeupHandler trait from memory/ so that the DMA subsystem
// can wake a thread waiting for a DMA transaction.
//
// Dependency inversion:
//   memory/ defines DmaWakeupHandler (trait).
//   process/ implements it here (ProcessWakeupHandler).
//   process/mod.rs::init() calls register_with_dma() to register.

use crate::memory::dma::core::wakeup_iface::DmaWakeupHandler;

// ─────────────────────────────────────────────────────────────────────────────
// ProcessWakeupHandler
// ─────────────────────────────────────────────────────────────────────────────

/// DmaWakeupHandler implementation for the process/ module.
/// Single static instance registered with memory/dma/ at init.
pub struct ProcessWakeupHandler;

impl DmaWakeupHandler for ProcessWakeupHandler {
}

/// Static instance registered with memory/dma/.
pub static PROCESS_WAKEUP_HANDLER: ProcessWakeupHandler = ProcessWakeupHandler;

/// Registers PROCESS_WAKEUP_HANDLER with the DMA subsystem.
/// Called from process::init() (RULE PROC-02).
pub fn register_with_dma() {
    // SAFETY: called once from process::init() after scheduler::init().
    unsafe {
        crate::memory::dma::register_wakeup_handler(&PROCESS_WAKEUP_HANDLER);
    }
}
