// kernel/src/ipc/sync/sched_hooks.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// SCHED HOOKS — Scheduler injection points for IPC synchronization
// (Exo-OS · IPC Layer 2a)
// ═══════════════════════════════════════════════════════════════════════════════
//
// This module centralizes scheduler -> IPC integration for actual thread
// blocking. It replaces omnipresent spin-polling in IPC primitives
// (futex, wait_queue, synchronous channel, event, barrier).
//
// ARCHITECTURE:
//   BLOCK_HOOK   : fn() injected by scheduler/ — blocks current thread
//   wake_thread  : calls scheduler/ directly (ipc/ may import it)
//   SLEEP_REGISTRY : tid -> *TCB table to look up TCBs waiting on IPC
//
// RULE: install_block_hook() is called from the kernel init sequence
//       (after scheduler::init), not from the scheduler itself.
//
// LAYER: ipc/ depends on scheduler/ (authorized — see DOC5).
// ═══════════════════════════════════════════════════════════════════════════════

use crate::scheduler::sync::spinlock::SpinLock;

// ─────────────────────────────────────────────────────────────────────────────
// Blocking hook — provided by scheduler at boot
// ─────────────────────────────────────────────────────────────────────────────

/// Hook type: suspends the current thread, returns after wakeup.
pub type BlockFn = unsafe fn();

/// Hook injected by scheduler::init(). None = spin-poll (before init).
static BLOCK_HOOK: SpinLock<Option<BlockFn>> = SpinLock::new(None);

// ─────────────────────────────────────────────────────────────────────────────
// Registry of sleeping IPC threads (tid -> *TCB)
// ─────────────────────────────────────────────────────────────────────────────

// SAFETY: access protected by SpinLock.

// ─────────────────────────────────────────────────────────────────────────────
// Public API
// ─────────────────────────────────────────────────────────────────────────────

/// Installs the blocking hook from the scheduler.
///
/// Called ONCE during the kernel initialization sequence,
/// after `scheduler::init()`, before any blocking IPC usage.
pub fn install_block_hook(block: BlockFn) {
    *BLOCK_HOOK.lock() = Some(block);
}
