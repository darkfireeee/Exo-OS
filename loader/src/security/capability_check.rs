// loader/src/security/capability_check.rs
//
// FIX-APP-09 (Security_Application_Audit §GAP-09): replaces the 4-line stub
// with real module signature verification via detect_signature_note().
//
// In v0.2.0, the loader detects the presence of an EXOSIG note in the binary.
// An unsigned binary can still execute (ALLOW_UNSIGNED flag) but emits
// a warning log via debug port 0xE9.
// In production, set LOADER_REQUIRE_SIGNATURE=1 in exo-boot.cfg to block it.

use super::verify_signature::{detect_signature_note, SignatureState};

pub const CAP_EXEC: u64 = 1 << 0;
pub const CAP_EXEC_SIGNED: u64 = 1 << 1; // binary with valid Ed25519 signature
pub const CAP_EXEC_UNSIGNED: u64 = 1 << 2; // binary allowed without signature (dev only)

/// Execution verification result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecCheckResult {
    /// Signed binary — execution allowed.
    SignedOk,
    /// Unsigned binary — allowed in dev mode (warning emitted).
    UnsignedAllowed,
    /// Execution denied (strict production mode).
    Denied,
}

#[inline(always)]
fn loader_log_byte(b: u8) {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        let msg = [b];
        core::arch::asm!(
            "syscall",
            in("rax") 350u64, // SYS_EXO_LOG
            in("rdi") msg.as_ptr() as u64,
            in("rsi") 1u64,
            lateout("rax") _,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = b;
}

/// Checks whether an ELF binary can be executed.
///
/// FIX-16: cryptographically verifies the Ed25519 + BLAKE3 signature of the EXOSIG note.
/// - `SignatureState::Valid`   -> `SignedOk`
/// - `SignatureState::Invalid` -> ALWAYS `Denied` (even in dev mode: tampering detected)
/// - `SignatureState::Unsigned` -> `Denied` if `require_signature`, otherwise `UnsignedAllowed`
pub fn check_exec_permission(image: &[u8], require_signature: bool) -> ExecCheckResult {
    match detect_signature_note(image) {
        SignatureState::Valid => ExecCheckResult::SignedOk,
        SignatureState::Invalid => {
            loader_log_byte(b'X');
            ExecCheckResult::Denied
        }
        SignatureState::Unsigned => {
            if require_signature {
                loader_log_byte(b'U');
                ExecCheckResult::Denied
            } else {
                loader_log_byte(b'u');
                ExecCheckResult::UnsignedAllowed
            }
        }
    }
}

/// Compatibility with the legacy API (used by the loader's ELF linker).
#[inline(always)]
pub fn may_exec(mask: u64) -> bool {
    mask & CAP_EXEC != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn var13_forged_exosig_is_always_denied_even_in_dev_mode() {
        let forged = b"\x7fELF\x02\x01\x01\0EXOSIG\0\0forged_payload";
        assert_eq!(check_exec_permission(forged, false), ExecCheckResult::Denied);
        assert_eq!(check_exec_permission(forged, true), ExecCheckResult::Denied);
    }

    #[test]
    fn var13_unsigned_denied_when_signature_required() {
        let unsigned = b"\x7fELF\x02\x01\x01\0plain_binary";
        assert_eq!(check_exec_permission(unsigned, true), ExecCheckResult::Denied);
        assert_eq!(
            check_exec_permission(unsigned, false),
            ExecCheckResult::UnsignedAllowed
        );
    }
}
