// kernel/src/fs/exofs/epoch/epoch_slots.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Identifier for the 3 on-disk EpochRecord slots (A, B, C)
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// Canonical disk offsets live in `core/constants.rs` and `storage/layout.rs`:
//   Slot A : offset 4 KB           (EPOCH_SLOT_A_OFFSET)
//   Slot B : offset 8 KB           (EPOCH_SLOT_B_OFFSET)
//   Slot C : disk_size - 8 KB      (EPOCH_SLOT_C_FROM_END)

/// Identifier for the 3 on-disk EpochRecord slots.
///
/// Each slot holds one 104-byte `EpochRecord`. The 3 slots rotate on commit
/// to distribute wear and keep previous epochs available.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum EpochSlot {
    /// Slot A: fixed offset 4 KB.
    A = 0,
    /// Slot B: fixed offset 8 KB.
    B = 1,
    /// Slot C: variable offset (`disk_size - 8 KB`).
    C = 2,
}

impl EpochSlot {
    /// Returns the 3 slots as an array (order A, B, C).
    pub fn all() -> [EpochSlot; 3] {
        [EpochSlot::A, EpochSlot::B, EpochSlot::C]
    }
}
