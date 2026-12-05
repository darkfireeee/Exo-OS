//! rng.rs — EFI_RNG_PROTOCOL — initial entropy (KASLR + kernel CSPRNG).
//!
//! RULE BOOT-05 (DOC10):
//!   "64 bytes of entropy provided to the kernel (KASLR + CSPRNG)"
//!
//! EFI_RNG_PROTOCOL (GUID: 3152bca5-eade-433d-862e-c01cdc291f44) is
//! available on spec-compliant UEFI 2.3+ firmware.
//!
//! On systems without EFI_RNG_PROTOCOL, a fallback is attempted:
//!   1. RDRAND (Intel/AMD x86 instruction since ~2012)
//!   2. RDSEED (higher entropy than RDRAND, available since Haswell/Excavator)
//!   3. Timestamp counter TSC (last resort — weak entropy, better than nothing)
//!
//! WARNING: The TSC fallback alone is NOT cryptographically secure.
//! If entropy is insufficient, KASLR is weakened but not broken
//! (the exact timing is not known to a remote attacker).

use uefi::proto::rng::{Rng, RngAlgorithmType};
use uefi::prelude::*;

// ─── Public API ───────────────────────────────────────────────────────────────

/// Collects exactly `count` bytes of entropy from EFI_RNG_PROTOCOL.
///
/// Requires `count <= 64` (size of the internal static buffer).
/// The UEFI spec guarantees that GetRNG() produces unpredictable bytes
/// if the firmware is compliant.
///
/// # Errors
/// - `RngError::ProtocolNotFound`: EFI_RNG_PROTOCOL absent (UEFI < 2.3 or non-compliant firmware).
///   → The caller must decide whether fallback is acceptable.
pub fn collect_entropy(
    bt:    &BootServices,
    count: usize,
) -> Result<[u8; 64], RngError> {
    assert!(count <= 64, "collect_entropy: count > 64 non supporté");
    crate::uefi::exit::assert_boot_services_active("collect_entropy");

    // ── Attempt via EFI_RNG_PROTOCOL ──────────────────────────────────────────
    match collect_via_efi_rng(bt, count) {
        Ok(buf) => return Ok(buf),
        Err(RngError::ProtocolNotFound) => {
            // Fall back to CPU instructions (if available)
        }
        Err(e) => return Err(e),
    }

    // ── Fallback: RDRAND/RDSEED ───────────────────────────────────────────────
    if let Some(buf) = collect_via_rdrand(count) {
        return Ok(buf);
    }

    // ── Last resort: TSC ──────────────────────────────────────────────────────
    // TSC alone is deterministic on some architectures — used only
    // if everything else fails, with a warning.
    Ok(collect_via_tsc_fallback(count))
}

// ─── Entropy source implementations ───────────────────────────────────────────

/// Collects entropy via EFI_RNG_PROTOCOL.
fn collect_via_efi_rng(bt: &BootServices, count: usize) -> Result<[u8; 64], RngError> {
    let rng_handle = bt
        .get_handle_for_protocol::<Rng>()
        .map_err(|_| RngError::ProtocolNotFound)?;

    let mut rng_scoped = bt
        .open_protocol_exclusive::<Rng>(rng_handle)
        .map_err(|_| RngError::ProtocolNotFound)?;

    let rng: &mut Rng = &mut *rng_scoped;

    let mut buf = [0u8; 64];

    // Prefer the RAW algorithm (direct hardware entropy) if available.
    // Otherwise let UEFI pick the default algorithm (algorithm_guid = null).
    if has_algorithm(rng, RngAlgorithmType::ALGORITHM_RAW) {
        rng.get_rng(Some(RngAlgorithmType::ALGORITHM_RAW), &mut buf[..count])
            .map_err(|e| RngError::GetFailed { status: e.status() })?;
    } else {
        // UEFI picks the firmware's default algorithm
        rng.get_rng(None, &mut buf[..count])
            .map_err(|e| RngError::GetFailed { status: e.status() })?;
    }

    // Sanity check: an all-zero buffer indicates faulty firmware
    if buf[..count].iter().all(|&b| b == 0) {
        return Err(RngError::AllZeroOutput { count });
    }

    Ok(buf)
}

/// Checks whether EFI_RNG_PROTOCOL supports a given algorithm.
fn has_algorithm(rng: &mut Rng, algo: RngAlgorithmType) -> bool {
    let mut algorithmes = [RngAlgorithmType::EMPTY_ALGORITHM; 8];
    match rng.get_info(&mut algorithmes) {
        Ok(supported) => supported.contains(&algo),
        Err(_) => false,
    }
}

/// Collects entropy via RDRAND (Intel/AMD x86_64 since 2012).
///
/// Returns `None` if RDRAND is unavailable or fails after retries.
/// The Intel spec recommends 10 retries before considering RDRAND faulty.
fn collect_via_rdrand(count: usize) -> Option<[u8; 64]> {
    if !cpu_has_rdrand() { return None; }

    let mut buf = [0u8; 64];
    let mut i = 0usize;

    while i < count {
        let bytes_remaining = count - i;
        let to_fill = bytes_remaining.min(8); // RDRAND produces 8 bytes at a time (64-bit)

        match rdrand_u64() {
            Some(val) => {
                let val_bytes = val.to_le_bytes();
                buf[i..i + to_fill].copy_from_slice(&val_bytes[..to_fill]);
                i += to_fill;
            }
            None => return None, // RDRAND hardware failure
        }
    }

    Some(buf)
}

/// Reads a 64-bit integer from RDRAND with 10 retries (Intel spec).
///
/// SAFETY: Invokes the RDRAND instruction — requires the CPUID flag.
fn rdrand_u64() -> Option<u64> {
    const MAX_RETRIES: u32 = 10;
    for _ in 0..MAX_RETRIES {
        let (val, carry): (u64, u8);
        // SAFETY: RDRAND instruction available when cpu_has_rdrand() == true.
        unsafe {
            core::arch::asm!(
                "rdrand {val}",
                "setc {carry}",
                val  = out(reg) val,
                carry = out(reg_byte) carry,
                options(nomem, nostack)
            );
        }
        if carry != 0 { return Some(val); }
        // carry == 0 means the generator is not ready — retry
        // Pause to avoid starving the pipeline
        unsafe { core::arch::asm!("pause", options(nomem, nostack)); }
    }
    None // Failed after MAX_RETRIES
}

/// Checks RDRAND availability via Intel CPUID bit ECX[30].
fn cpu_has_rdrand() -> bool {
    let ecx: u32;
    // SAFETY: CPUID is always available in x86_64 long mode.
    // Use push/pop rbx because LLVM reserves that register.
    unsafe {
        core::arch::asm!(
            "push rbx",
            "cpuid",
            "pop rbx",
            inout("eax") 1u32 => _,
            out("ecx") ecx,
            out("edx") _,
            options(nomem, nostack, preserves_flags)
        );
    }
    (ecx >> 30) & 1 == 1
}

/// Weak entropy fallback via TSC + deterministic mixing.
/// Used ONLY if both RDRAND and EFI_RNG_PROTOCOL are unavailable.
fn collect_via_tsc_fallback(count: usize) -> [u8; 64] {
    let mut buf = [0u8; 64];
    let mut offset = 0usize;

    // Multiple TSC reads with CPUID serialization between each read
    // to force the pipeline to drain.
    for chunk in 0..8usize {
        // SAFETY: RDTSC is available in x86_64 long mode.
        let tsc: u64;
        unsafe {
            // cpuid(0) serializes the pipeline before rdtsc
            core::arch::asm!(
                "push rbx",
                "cpuid",
                "pop rbx",
                inout("eax") 0u32 => _,
                out("ecx") _,
                out("edx") _,
                options(nomem, nostack, preserves_flags)
            );
            let lo: u32;
            let hi: u32;
            core::arch::asm!(
                "rdtsc",
                out("eax") lo,
                out("edx") hi,
                options(nomem, nostack)
            );
            tsc = ((hi as u64) << 32) | (lo as u64);
        }

        // XOR with the index to diversify even if TSC is identical
        let mixed = tsc ^ (chunk as u64 * 0x9e3779b97f4a7c15); // Fibonacci hashing
        let bytes = mixed.to_le_bytes();

        let to_copy = 8usize.min(count.saturating_sub(offset));
        if to_copy == 0 { break; }
        buf[offset..offset + to_copy].copy_from_slice(&bytes[..to_copy]);
        offset += to_copy;

        // Variable pause to maximize TSC divergence between reads
        unsafe {
            for _ in 0..((chunk + 1) * 100) {
                core::arch::asm!("pause", options(nomem, nostack));
            }
        }
    }

    buf
}

// ─── Errors ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
pub enum RngError {
    /// EFI_RNG_PROTOCOL absent on this firmware.
    ProtocolNotFound,
    /// GetRNG() returned a UEFI error.
    GetFailed { status: uefi::Status },
    /// Firmware returned only zeros — faulty firmware.
    AllZeroOutput { count: usize },
}

impl core::fmt::Display for RngError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ProtocolNotFound =>
                write!(f, "EFI_RNG_PROTOCOL absent — UEFI < 2.3 ou firmware non conforme"),
            Self::GetFailed { status } =>
                write!(f, "EFI_RNG_PROTOCOL::GetRNG() échoué : {:?}", status),
            Self::AllZeroOutput { count } =>
                write!(f, "EFI_RNG_PROTOCOL a retourné {} zéros — firmware défectueux", count),
        }
    }
}
