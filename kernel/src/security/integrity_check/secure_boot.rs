// kernel/src/security/integrity_check/secure_boot.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Secure Boot — What was checked before this kernel started
// ═══════════════════════════════════════════════════════════════════════════════
//
// Chain of trust: UEFI Secure Boot checks exo-boot, exo-boot checks the kernel (Ed25519).
//
// A kernel cannot check its own loader: whoever replaced the loader would also replace the
// answer. It can only report what exo-boot says in `BootInfo.boot_flags`. That is worth
// something when both links hold; a signed statement would add nothing, since exo-boot has
// nowhere to hide a private key.
//
// The chain ends at the kernel: the files of the root filesystem are not signed.
//
// RULE SECBOOT-02: Simulated PCR measurements (without TPM) are based on BLAKE3.
// ═══════════════════════════════════════════════════════════════════════════════

use super::super::crypto::blake3::blake3_hash;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// UEFI Secure Boot is enforcing: the firmware checked exo-boot.
/// SYNC: `SECURE_BOOT_ACTIVE` in exo-boot/src/kernel_loader/handoff.rs.
const SECURE_BOOT_ACTIVE: u64 = 1 << 1;
/// exo-boot checked the kernel signature.
/// SYNC: `KERNEL_VERIFIED` in exo-boot/src/kernel_loader/handoff.rs.
const KERNEL_VERIFIED: u64 = 1 << 5;

/// `BootInfo.boot_flags`; stays 0 when another bootloader (GRUB) started the kernel.
static BOOT_FLAGS: AtomicU64 = AtomicU64::new(0);
static BOOT_MEASURED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecureBootError {
    /// At least one link of the chain of trust was not checked.
    ChainNotVerified,
}

const fn chain_verified(flags: u64) -> bool {
    const BOTH: u64 = SECURE_BOOT_ACTIVE | KERNEL_VERIFIED;
    flags & BOTH == BOTH
}

const fn describe(flags: u64) -> &'static str {
    match (flags & KERNEL_VERIFIED != 0, flags & SECURE_BOOT_ACTIVE != 0) {
        (true, true) => "chaine verifiee : firmware -> exo-boot -> noyau",
        (true, false) => "noyau verifie par exo-boot, mais Secure Boot UEFI inactif",
        (false, _) => "noyau NON verifie par le chargeur de demarrage",
    }
}

/// Records what exo-boot checked. Called once, while reading BootInfo.
pub fn record_boot_flags(flags: u64) {
    BOOT_FLAGS.store(flags, Ordering::Release);
}

/// Returns true if the firmware checked exo-boot and exo-boot checked the kernel.
pub fn is_chain_verified() -> bool {
    chain_verified(BOOT_FLAGS.load(Ordering::Acquire))
}

/// Same as [`is_chain_verified`], as a `Result`.
pub fn check_chain_of_trust() -> Result<(), SecureBootError> {
    is_chain_verified().then_some(()).ok_or(SecureBootError::ChainNotVerified)
}

/// State of the boot chain, for the boot log.
pub fn boot_chain_status() -> &'static str {
    describe(BOOT_FLAGS.load(Ordering::Acquire))
}

// ─────────────────────────────────────────────────────────────────────────────
// Simulated PCR — integrity measurement without TPM
// ─────────────────────────────────────────────────────────────────────────────

/// Simulated PCR bank (8 registers × 32 bytes).
struct PcrBank {
    pcr: [[u8; 32]; 8],
}

impl PcrBank {
    const fn new() -> Self {
        Self {
            pcr: [[0u8; 32]; 8],
        }
    }

    /// Extends a PCR: PCR[i] = BLAKE3(PCR[i] || measurement).
    fn extend(&mut self, index: usize, measurement: &[u8]) {
        if index >= 8 {
            return;
        }
        let mut data = [0u8; 32 + 64]; // PCR(32) + measurement(≤64)
        data[..32].copy_from_slice(&self.pcr[index]);
        let mlen = measurement.len().min(64);
        data[32..32 + mlen].copy_from_slice(&measurement[..mlen]);
        self.pcr[index] = blake3_hash(&data[..32 + mlen]);
    }

    fn read(&self, index: usize) -> Option<&[u8; 32]> {
        if index >= 8 {
            None
        } else {
            Some(&self.pcr[index])
        }
    }
}

static PCR_BANK: spin::Mutex<PcrBank> = spin::Mutex::new(PcrBank::new());

/// Reads a simulated PCR register.
pub fn read_pcr(index: usize) -> Option<[u8; 32]> {
    PCR_BANK.lock().read(index).copied()
}

/// Extends a PCR with a measurement.
pub fn extend_pcr(index: usize, measurement: &[u8]) {
    PCR_BANK.lock().extend(index, measurement);
}

/// FIX-17: Measures the loaded kernel `.text` and `.rodata` BLAKE3 digests into
/// simulated PCR[0] and PCR[1] at early boot and records an `ExoLedger` boot-measurement
/// event. A measurement checks nothing: it does not change the state of the chain of trust.
pub fn measure_boot_sections(text_hash: &[u8; 32], rodata_hash: &[u8; 32]) {
    if BOOT_MEASURED.swap(true, Ordering::AcqRel) {
        return;
    }
    {
        let mut bank = PCR_BANK.lock();
        bank.extend(0, text_hash);
        bank.extend(1, rodata_hash);
    }
    crate::security::exoledger::exo_ledger_append(
        crate::security::exoledger::ActionTag::Custom {
            tag: 0x5043_5230, // "PCR0"
            data: u64::from_le_bytes([
                text_hash[0],
                text_hash[1],
                text_hash[2],
                text_hash[3],
                rodata_hash[0],
                rodata_hash[1],
                rodata_hash[2],
                rodata_hash[3],
            ]),
        },
    );
}

/// Returns true if early boot PCR[0..1] measurements were recorded.
pub fn is_boot_measured() -> bool {
    BOOT_MEASURED.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chain_needs_both_links() {
        assert!(chain_verified(SECURE_BOOT_ACTIVE | KERNEL_VERIFIED));
        assert!(!chain_verified(SECURE_BOOT_ACTIVE));
        assert!(!chain_verified(KERNEL_VERIFIED));
        // Every other flag exo-boot may set says nothing about the chain.
        assert!(!chain_verified(!(SECURE_BOOT_ACTIVE | KERNEL_VERIFIED)));
    }

    #[test]
    fn unchecked_kernel_is_never_described_as_verified() {
        assert!(describe(0).contains("NON verifie"));
        assert!(describe(SECURE_BOOT_ACTIVE).contains("NON verifie"));
        assert!(describe(KERNEL_VERIFIED).contains("inactif"));
    }
}
