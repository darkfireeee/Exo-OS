// kernel/src/memory/dma/core/wakeup_iface.rs
//
// DMA wakeup interface — CRITICAL ARCHITECTURAL RULE.
//
// The DMA subsystem (Layer 0) must be able to wake up processes
// upon transfer completion WITHOUT depending on process/ or scheduler/.
// This is resolved via dependency inversion:
//   — DMA defines the `DmaWakeupHandler` trait here (Layer 0).
//   — process/ implements this trait and registers it via `register_wakeup_handler()`.
//
// LAYER 0 — no dependencies towards scheduler/ipc/fs/process.

use core::sync::atomic::{AtomicUsize, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// WAKEUP TRAIT
// ─────────────────────────────────────────────────────────────────────────────

/// Trait that the process/ subsystem must implement to receive
/// DMA transfer completion notifications.
///
/// This trait is intentionally minimal to limit coupling.
pub trait DmaWakeupHandler: Send + Sync {
}

// ─────────────────────────────────────────────────────────────────────────────
// GLOBAL HANDLER REGISTRY
// ─────────────────────────────────────────────────────────────────────────────

/// Atomic pointer to active handler.
/// Encodes `*const dyn DmaWakeupHandler` via two words (fat pointer = 2 × usize).
///
/// In no_std/bare-metal the fat pointer is encoded as two adjacent AtomicUsize.
/// The registry is write-once: dynamic swapping is not supported.
struct WakeupHandlerSlot {
    data: AtomicUsize,
    vtbl: AtomicUsize,
    registered: AtomicUsize, // 0=nop, 1=real handler
}

// SAFETY: Slot is write-once; reads are protected by Acquire fence.
unsafe impl Sync for WakeupHandlerSlot {}

static WAKEUP_SLOT: WakeupHandlerSlot = WakeupHandlerSlot {
    data: AtomicUsize::new(0),
    vtbl: AtomicUsize::new(0),
    registered: AtomicUsize::new(0),
};

/// Registers the DMA wakeup handler.
///
/// # Safety
/// - Must be called exactly once, at boot, from process/ or kernel init.
/// - `handler` must have static lifetime (`'static`).
/// - No DMA transaction may be in progress during the call.
pub unsafe fn register_wakeup_handler(handler: &'static dyn DmaWakeupHandler) {
    let fat: (*const (), *const ()) = core::mem::transmute(handler);
    WAKEUP_SLOT.data.store(fat.0 as usize, Ordering::Release);
    WAKEUP_SLOT.vtbl.store(fat.1 as usize, Ordering::Release);
    WAKEUP_SLOT.registered.store(1, Ordering::Release);
}
