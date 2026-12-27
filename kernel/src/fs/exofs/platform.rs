//! # fs/exofs/platform.rs — Portable Platform Abstraction Seam for ExoFS
//!
//! Defines the trait boundary separating ExoFS core logic from Ring 0 hardware
//! details (diagnostic trace port, monotonic clock, hardware RNG, audit sink,
//! and block storage backend).
//!
//! Concrete x86_64 implementations live outside `fs/exofs/` in `crate::fs::exofs_hal`.

/// Early boot diagnostic byte sink (e.g. QEMU port 0xE9 in `exofs_hal`).
pub trait BootTrace: Sync {
    fn write_byte(&self, byte: u8);

    #[inline(always)]
    fn write_pair(&self, prefix: u8, tag: u8) {
        self.write_byte(prefix);
        self.write_byte(tag);
    }
}

/// Emits a 2-byte diagnostic marker through the platform boot trace sink.
#[inline(always)]
pub fn boot_trace_pair(prefix: u8, tag: u8) {
    crate::fs::exofs_hal::x86_platform::boot_trace_pair(prefix, tag);
}
