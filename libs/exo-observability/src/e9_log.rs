//! e9_log.rs — Ultra-fast diagnostic output on QEMU port 0xE9 (#![no_std])
//!
//! Enables near-zero-latency telemetry without allocations or locks,
//! essential for critical Ring 0 / Ring 1 traces and anomaly detection.

/// Writes a raw byte directly to QEMU debug port 0xE9
#[inline(always)]
pub fn write_byte_e9(byte: u8) {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        core::arch::asm!(
            "out dx, al",
            in("dx") 0xE9u16,
            in("al") byte,
            options(nomem, nostack, preserves_flags)
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = byte;
}

/// Writes a string to port 0xE9
#[inline]
pub fn write_str_e9(s: &str) {
    write_bytes_e9(s.as_bytes());
}

/// Writes a byte slice to port 0xE9
#[inline]
pub fn write_bytes_e9(bytes: &[u8]) {
    for &b in bytes {
        write_byte_e9(b);
    }
}
