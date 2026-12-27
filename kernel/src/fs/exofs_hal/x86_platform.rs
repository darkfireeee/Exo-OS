//! x86_64 implementation of ExoFS platform hooks (`BootTrace`, `MonotonicClock`,
//! ``, `AuditSink`).
//!
//! All low-level CPU instructions are delegated to `crate::arch::x86_64` —
//! zero inline `asm!` lives in `fs/`.

use crate::fs::exofs::platform::{BootTrace};

/// Concrete x86_64 kernel platform adapter for ExoFS.
pub struct X86ExofsPlatform;

/// Static singleton platform implementation used by default in Ring 0.
pub static X86_EXOFS_PLATFORM: X86ExofsPlatform = X86ExofsPlatform;

impl BootTrace for X86ExofsPlatform {
    #[inline(always)]
    fn write_byte(&self, byte: u8) {
        crate::arch::x86_64::debug_e9_byte(byte);
    }
}

/// Emits a 2-byte diagnostic marker on the platform boot trace sink.
#[inline(always)]
pub fn boot_trace_pair(prefix: u8, tag: u8) {
    X86_EXOFS_PLATFORM.write_pair(prefix, tag);
}
