// libs/exo-types/src/epoll.rs
//
// File    : libs/exo_types/src/epoll.rs
// Role    : EpollEventAbi — Linux ABI for epoll — GI-01 Step 7.
//
// INVARIANTS:
//   - CORR-06: #[repr(C, packed)] + data stored as [u8;8] to avoid UB E0793.
//   - TL-36  : size_of::<EpollEventAbi>() == 12 (exact Linux ABI).
//   - data_u64() / set_data_u64(): only safe accessor methods for the data field.
//
// RUST E0793 UB ISSUE (reminder):
//   In a `repr(packed)` struct, accessing an unaligned `u64` field via reference
//   = Undefined Behavior since Rust 1.72 (compilation error E0793).
//   Solution: store `data` as `[u8; 8]` with pass-by-value accessors.
//
// SOURCE OF TRUTH:
//   ExoFS_Translation_Layer_v5_FINAL.md §1.1, ExoOS_Corrections_04 CORR-06,
//   GI-01_Types_TCB_SSR.md §6

/// Exact Linux ABI for `epoll_event` — **12 bytes** (no implicit alignment).
///
/// **CORR-06**: `data` is stored as `[u8; 8]` to avoid E0793 UB (Rust 1.72+).
///
/// ❌ COMMON MISTAKE after migration:
/// ```ignore
/// let d = epoll_event.data;          // UB if repr(packed) + unaligned u64 field
/// let d = &epoll_event.data_bytes;   // OK — it is a [u8;8], always 1-byte aligned
/// let d = epoll_event.data_u64();    // ✅ CORRECT — safe unaligned read
/// ```
#[repr(C, packed)]
#[derive(Clone, Copy, Debug)]
pub struct EpollEventAbi {
    /// Bitmask of monitored/returned events (EPOLLIN, EPOLLOUT, etc.).
    pub events: u32,
    /// User data — **DO NOT access directly** (packed UB).
    /// Use `data_u64()` and `set_data_u64()`.
    data_bytes: [u8; 8],
}

// Compile-time Linux ABI assertions (TL-36)
const _: () = assert!(
    core::mem::size_of::<EpollEventAbi>() == 12,
    "EpollEventAbi doit faire 12B (ABI Linux epoll_event)"
);
const _: () = assert!(
    core::mem::offset_of!(EpollEventAbi, data_bytes) == 4,
    "data_bytes doit être à l'offset 4"
);

impl EpollEventAbi {
    /// Reads the `u32` value of the `events` field by copy (no unaligned reference).
    #[inline(always)]
    pub const fn events_u32(&self) -> u32 {
        self.events
    }

    /// Writes the `u32` value of the `events` field.
    #[inline(always)]
    pub fn set_events_u32(&mut self, ev: u32) {
        self.events = ev;
    }

    /// Reads the `u64` value of the `data` field — **always safe** (explicit unaligned read).
    #[inline(always)]
    pub const fn data_u64(&self) -> u64 {
        // SAFETY: from_ne_bytes on [u8;8] = safe unaligned read in Rust.
        // No reference to the field — avoids E0793.
        u64::from_ne_bytes(self.data_bytes)
    }

    /// Writes the `u64` value of the `data` field — **always safe**.
    #[inline(always)]
    pub fn set_data_u64(&mut self, v: u64) {
        self.data_bytes = v.to_ne_bytes();
    }

    /// Explicit unaligned read alias (CORR-06).
    #[inline(always)]
    pub const fn read_data(&self) -> u64 {
        self.data_u64()
    }

    /// Explicit unaligned write alias (CORR-06).
    #[inline(always)]
    pub fn write_data(&mut self, v: u64) {
        self.set_data_u64(v);
    }

    /// Full constructor.
    #[inline]
    pub const fn new(events: u32, data: u64) -> Self {
        EpollEventAbi {
            events,
            data_bytes: data.to_ne_bytes(),
        }
    }
}

// ─── epoll constants ──────────────────────────────────────────────────────────
/// Data available for reading.
pub const EPOLLIN: u32 = 0x0000_0001;
/// Urgent data available.
pub const EPOLLPRI: u32 = 0x0000_0002;
/// Ready for writing.
pub const EPOLLOUT: u32 = 0x0000_0004;
/// Error condition.
pub const EPOLLERR: u32 = 0x0000_0008;
/// Hang up (connection closed).
pub const EPOLLHUP: u32 = 0x0000_0010;
/// Peer closed the socket (read-only).
pub const EPOLLRDHUP: u32 = 0x0000_2000;
/// Edge Triggered mode.
pub const EPOLLET: u32 = 0x8000_0000;
/// Disarmed after the first event.
pub const EPOLLONESHOT: u32 = 0x4000_0000;

/// Add a descriptor to the epoll instance.
pub const EPOLL_CTL_ADD: u32 = 1;
/// Remove a descriptor from the epoll instance.
pub const EPOLL_CTL_DEL: u32 = 2;
/// Modify monitored events for a descriptor.
pub const EPOLL_CTL_MOD: u32 = 3;
/// O_CLOEXEC flag for epoll_create1.
pub const EPOLL_CLOEXEC: i32 = 0o2000000;

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_size_12() {
        assert_eq!(core::mem::size_of::<EpollEventAbi>(), 12);
    }

    #[test]
    fn data_roundtrip() {
        let mut e = EpollEventAbi::new(EPOLLIN, 0xDEAD_BEEF_CAFE_BABE);
        assert_eq!(e.data_u64(), 0xDEAD_BEEF_CAFE_BABE);
        e.set_data_u64(42);
        assert_eq!(e.data_u64(), 42);
    }

    #[test]
    fn data_offset_4() {
        assert_eq!(core::mem::offset_of!(EpollEventAbi, data_bytes), 4);
    }
}
