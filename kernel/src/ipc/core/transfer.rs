// kernel/src/ipc/core/transfer.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// MESSAGE TRANSFER ENGINE — IPC message transfer engine
// (Exo-OS · IPC Layer 2a)
// ═══════════════════════════════════════════════════════════════════════════════
//
// This module implements the core of message transfer between
// address spaces. It supports two modes:
//
//   1. COPY     — physical copy of data (for small messages <= MAX_MSG_SIZE)
//   2. ZEROCOPY — physical page sharing (NO_COW, zero-copy, for large volumes)
//
// RULES:
//   • Zero heap allocation in this file (critical NO-ALLOC Zone)
//   • All unsafe documented with // SAFETY:
//   • No imports of fs/, process/ (layer 2a)
//   • Systematic bounds checking before any copy
// ═══════════════════════════════════════════════════════════════════════════════

use super::constants::{MAX_MSG_SIZE, MSG_HEADER_SIZE, RING_SLOT_SIZE};
use super::types::{MessageId, MsgFlags};

// ─────────────────────────────────────────────────────────────────────────────
// MessageHeader — inline header in each ring slot
// ─────────────────────────────────────────────────────────────────────────────

/// Message header inlined in the ring slot.
/// Exactly 16 bytes — statically verified.
#[derive(Copy, Clone, Debug)]
#[repr(C, align(8))]
pub struct MessageHeader {
    /// Unique message identifier.
    pub msg_id: u64,
    /// Flags (RT, ZEROCOPY, BROADCAST…).
    pub flags: u32,
    /// Payload length (0..=MAX_MSG_SIZE).
    pub len: u16,
    /// Padding to align on 16 bytes.
    pub _pad: u16,
}

const _: () = assert!(
    core::mem::size_of::<MessageHeader>() == MSG_HEADER_SIZE,
    "MessageHeader doit faire exactement MSG_HEADER_SIZE bytes"
);

impl MessageHeader {
    /// Creates a header for an inline message.
    #[inline(always)]
    pub fn new_inline(id: MessageId, flags: MsgFlags, len: usize) -> Self {
        debug_assert!(len <= MAX_MSG_SIZE, "payload dépasse MAX_MSG_SIZE");
        Self {
            msg_id: id.get(),
            flags: flags.0,
            len: len as u16,
            _pad: 0,
        }
    }

    /// Returns true if message is zero-copy.
    #[inline(always)]
    pub fn is_zerocopy(&self) -> bool {
        (self.flags & MsgFlags::ZEROCOPY.0) != 0
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// RingSlot — complete slot in ring (header + inlined payload)
// ─────────────────────────────────────────────────────────────────────────────

/// A complete slot in the communication ring.
/// Fixed size RING_SLOT_SIZE = MSG_HEADER_SIZE + MAX_MSG_SIZE.
#[repr(C, align(64))]
pub struct RingSlot {
    pub header: MessageHeader,
    pub payload: [u8; MAX_MSG_SIZE],
}

const _: () = assert!(
    core::mem::size_of::<RingSlot>() == RING_SLOT_SIZE,
    "RingSlot doit faire RING_SLOT_SIZE bytes"
);

// ─────────────────────────────────────────────────────────────────────────────
// ZeroCopyRef — physical reference for zero-copy transfer
// ─────────────────────────────────────────────────────────────────────────────

/// Physical reference to a shared buffer (zero-copy IPC).
/// The underlying page is mapped in both address spaces
/// with the NO_COW flag (managed by shared_memory/pool.rs).
#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct ZeroCopyRef {
    /// Physical address of the buffer (PAGE_SIZE-aligned).
    pub phys_addr: u64,
    /// Buffer length in bytes.
    pub length: u32,
    /// Index in SHM pool (for release).
    pub pool_idx: u32,
}

// ─────────────────────────────────────────────────────────────────────────────
// Compile-time invariant validation
// ─────────────────────────────────────────────────────────────────────────────

const _: () = assert!(
    core::mem::size_of::<ZeroCopyRef>() == 16,
    "ZeroCopyRef doit faire 16 bytes"
);
