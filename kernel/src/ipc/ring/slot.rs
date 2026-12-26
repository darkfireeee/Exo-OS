// kernel/src/ipc/ring/slot.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// SLOT MANAGEMENT — slot management in IPC rings
// (Exo-OS · IPC Layer 2a)
// ═══════════════════════════════════════════════════════════════════════════════
//
// A slot is the atomic communication unit within a ring.
// Each slot has a state (Sequence State) controlling who can
// read or write into it, without locks.
//
// TECHNIQUE: Sequence-based ring (Dmitry Vyukov MPMC Queue).
// A slot's state is encoded in an AtomicU64 containing the slot's
// sequence number. The producer waits for seq == pos, the consumer
// waits for seq == pos + 1.
// ═══════════════════════════════════════════════════════════════════════════════

use crate::ipc::core::transfer::RingSlot;
use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// SlotCell — atomic cell of a ring
// ─────────────────────────────────────────────────────────────────────────────

/// A ring cell: sequence number + data.
/// The sequence number encodes the cell state:
///   - seq == index          -> free (ready for producer)
///   - seq == index + 1      -> data available (ready for consumer)
///   - other                 -> write or read in progress
#[repr(C, align(64))]
pub struct SlotCell {
    /// Atomic sequence number — determines who can access the slot.
    pub sequence: AtomicU64,
    /// Inlined data in the slot.
    pub slot: UnsafeCell<MaybeUninit<RingSlot>>,
    /// Padding to avoid false sharing (fills to 64 bytes minimum).
    _pad: [u8; 0],
}

// SAFETY: SlotCell is accessed only via atomics and sequence agreements.
// UnsafeCell is protected by the sequential protocol.
unsafe impl Send for SlotCell {}
unsafe impl Sync for SlotCell {}

impl SlotCell {
    /// Initializes a cell with its index (initial sequence = index).
    pub const fn new_at(index: u64) -> Self {
        Self {
            sequence: AtomicU64::new(index),
            slot: UnsafeCell::new(MaybeUninit::uninit()),
            _pad: [],
        }
    }

    /// Loads sequence number (Acquire).
    #[inline(always)]
    pub fn load_seq(&self) -> u64 {
        self.sequence.load(Ordering::Acquire)
    }

    /// Stores sequence number (Release).
    #[inline(always)]
    pub fn store_seq(&self, seq: u64) {
        self.sequence.store(seq, Ordering::Release)
    }
}
