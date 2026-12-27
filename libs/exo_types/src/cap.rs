// libs/exo-types/src/cap.rs
//
// File    : libs/exo_types/src/cap.rs
// Role    : CapToken, CapabilityType, Rights, verify_cap_token() — GI-01 Step 4.
//
// INVARIANTS:
//   - CAP-01 : verify_cap_token() must be the first statement in main.rs
//              of every Ring 1 server. panic! if token is invalid.
//   - CORR-05: enum #[repr(u16)] — NO variants with inline data
//              (E0517: illegal with repr(C/u*)). Parameters (e.g., PCI BDF)
//              are encoded in CapToken.object_id.
//   - CORR-52: verify_cap_token() uses subtle::ConstantTimeEq (constant-time).
//   - B3     : verify_cap_token() shared here — prevents divergence between servers.
//
// SOURCE OF TRUTH:
//   ExoOS_Architecture_v7.md §1.3, ExoOS_Corrections_01 CORR-05,
//   ExoOS_Corrections_06 CORR-17, GI-01_Types_TCB_SSR.md §9

use crate::object_id::ObjectId;
use subtle::ConstantTimeEq;

// ─── Rights — Bitmask of rights granted by a CapToken ───────────────────────

/// Rights associated with a `CapToken`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(transparent)]
pub struct Rights(pub u32);

impl Rights {
    /// Read right.
    pub const READ: Self = Rights(0x01);
    /// Write right.
    pub const WRITE: Self = Rights(0x02);
    /// Execute right.
    pub const EXEC: Self = Rights(0x04);
    /// Inspect right (SYS_EXOFS_GET_CONTENT_HASH).
    pub const INSPECT: Self = Rights(0x08);
    /// Delegation right — transfer this token to another process.
    pub const GRANT: Self = Rights(0x10);
    /// All rights (READ | WRITE | EXEC | INSPECT | GRANT).
    pub const ALL: Self = Rights(0x1F);
    /// No rights.
    pub const NONE: Self = Rights(0x00);

    /// `true` if read is allowed.
    #[inline(always)]
    pub fn can_read(self) -> bool {
        self.0 & Self::READ.0 != 0
    }
    /// `true` if write is allowed.
    #[inline(always)]
    pub fn can_write(self) -> bool {
        self.0 & Self::WRITE.0 != 0
    }
    /// `true` if execution is allowed.
    #[inline(always)]
    pub fn can_exec(self) -> bool {
        self.0 & Self::EXEC.0 != 0
    }
    /// `true` if inspection is allowed.
    #[inline(always)]
    pub fn can_inspect(self) -> bool {
        self.0 & Self::INSPECT.0 != 0
    }

    /// `true` if `self` contains all rights of `other`.
    #[inline(always)]
    pub fn contains(self, other: Rights) -> bool {
        self.0 & other.0 == other.0
    }
}

// ─── CapabilityType — Pure discriminant (CORR-05) ────────────────────────────

/// ExoOS capability type.
///
/// **CORR-05**: `#[repr(u16)]` without data-carrying variants.
/// Parameters (e.g., PCI BDF for `DriverPci`) are encoded in
/// `CapToken.object_id[0..3]`: `bus`, `device`, `function`.
///
/// ❌ ILLEGAL (Rust E0517):
/// ```ignore
/// #[repr(C)]
/// pub enum CapabilityType {
///     Driver { pci_id: u16 },  // ← E0517: variant with data is forbidden with repr(C)
/// }
/// ```
#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityType {
    // 1 was the message router: this number does not serve again.
    /// Memory allocation via memory_server.
    MemoryServer = 2,
    /// Ring 1 PCI driver. BDF encoded in `CapToken.object_id[0..3]`.
    DriverPci = 3,
    /// System administration (SYS_PCI_CLAIM, SYS_PCI_SET_TOPOLOGY...).
    SysDeviceAdmin = 4,
    /// ExoFS access (read/write/stat...).
    ExoFsAccess = 5,
    /// Communication with crypto_server.
    CryptoServer = 6,
    /// ExoPhoenix interface — exo_shield only.
    ExoPhoenix = 7,
    /// VFS access (vfs_server).
    VfsServer = 8,
    /// Scheduling policy (scheduller_server).
    SchedulerServer = 9,
}

impl CapabilityType {
    /// Converts from the u16 discriminant — returns `None` if unknown.
    pub fn from_u16(v: u16) -> Option<Self> {
        match v {
            2 => Some(Self::MemoryServer),
            3 => Some(Self::DriverPci),
            4 => Some(Self::SysDeviceAdmin),
            5 => Some(Self::ExoFsAccess),
            6 => Some(Self::CryptoServer),
            7 => Some(Self::ExoPhoenix),
            8 => Some(Self::VfsServer),
            9 => Some(Self::SchedulerServer),
            _ => None,
        }
    }
}

// ─── CapToken — Capability token ─────────────────────────────────────────────

/// ExoOS capability token.
///
/// **Verification**: via `verify_cap_token()` (constant-time — CORR-52).
/// **Revocation**: instantaneous via `generation` increment (0 = revoked).
///
/// **BDF Encoding** (for `CapabilityType::DriverPci`):
/// - `object_id.0[0]` = `bus`
/// - `object_id.0[1]` = `device`
/// - `object_id.0[2]` = `function`
/// - `object_id.0[3..32]` = zero
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CapToken {
    /// Anti-replay generation — incremented on each issuance. `0` = revoked.
    pub generation: u64,
    /// Target resource. For `DriverPci`: bytes[0..3] = compact BDF.
    pub object_id: ObjectId,
    /// Rights granted on the resource.
    pub rights: u32,
    /// Type discriminant (`CapabilityType as u16`).
    pub type_id: u16,
    /// Alignment padding — RESERVED, must be zero.
    pub _pad: [u8; 2],
}

const _: () = assert!(core::mem::size_of::<CapToken>() == 48);

// ─── verify_cap_token — CAP-01 + CORR-52 ─────────────────────────────────────

/// Verifies that a `CapToken` is valid and matches the expected type.
///
/// **CAP-01**: Must be the **first statement** in `main.rs` of every server.
/// **CORR-52**: Constant-time implementation via `subtle` (timing attack protection).
///
/// # Behavior
/// - Returns `true` if the token is valid.
/// - **`panic!`** if the token is invalid (CAP-01: mandatory immediate halt).
///
/// ❌ COMMON MISTAKES:
/// 1. Comparing `token.type_id == expected as u16` directly →
///    timing attack: branch depends on the secret.
/// 2. Returning `bool` without panicking → the server could start without a valid capability.
/// 3. Calling AFTER an operation → the token must be verified FIRST.
pub fn verify_cap_token(token: &CapToken, expected: CapabilityType) -> bool {
    // Constant-time comparison of type_id (CORR-52)
    let type_match = token
        .type_id
        .to_le_bytes()
        .ct_eq(&(expected as u16).to_le_bytes());

    // generation != 0 → unrevoked token
    let gen_nonzero = !token.generation.to_le_bytes().ct_eq(&[0u8; 8]);

    let result = bool::from(type_match & gen_nonzero);

    if !result {
        // CAP-01: immediate halt if token invalid — no exceptions
        panic!(
            "SECURITY: CapToken invalide (type={:#x}, gen={}) — arrêt immédiat",
            token.type_id, token.generation
        );
    }

    result
}

/// Constructs a `CapToken` for a PCI driver with encoded BDF.
///
/// Used by the kernel when issuing capabilities to drivers.
pub fn make_driver_pci_cap(
    generation: u64,
    bus: u8,
    device: u8,
    function: u8,
    rights: Rights,
) -> CapToken {
    let mut object_id = ObjectId([0u8; 32]);
    object_id.0[0] = bus;
    object_id.0[1] = device;
    object_id.0[2] = function;
    CapToken {
        generation,
        object_id,
        rights: rights.0,
        type_id: CapabilityType::DriverPci as u16,
        _pad: [0u8; 2],
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;

    fn make_valid_token(cap_type: CapabilityType) -> CapToken {
        CapToken {
            generation: 1,
            object_id: ObjectId([0u8; 32]),
            rights: Rights::READ.0,
            type_id: cap_type as u16,
            _pad: [0u8; 2],
        }
    }

    #[test]
    fn valid_token_passes() {
        let token = make_valid_token(CapabilityType::MemoryServer);
        assert!(verify_cap_token(&token, CapabilityType::MemoryServer));
    }

    #[test]
    #[should_panic(expected = "SECURITY: CapToken invalide")]
    fn wrong_type_panics() {
        let token = make_valid_token(CapabilityType::CryptoServer);
        verify_cap_token(&token, CapabilityType::MemoryServer);
    }

    #[test]
    #[should_panic(expected = "SECURITY: CapToken invalide")]
    fn zero_generation_panics() {
        let mut token = make_valid_token(CapabilityType::MemoryServer);
        token.generation = 0; // revoked
        verify_cap_token(&token, CapabilityType::MemoryServer);
    }

    #[test]
    fn cap_token_size() {
        assert_eq!(core::mem::size_of::<CapToken>(), 48);
    }

    #[test]
    fn capability_type_roundtrip() {
        for v in 2u16..=9 {
            assert_eq!(CapabilityType::from_u16(v).map(|kind| kind as u16), Some(v));
        }
        // 1 was the message router.
        for v in [0, 1, 10] {
            assert!(CapabilityType::from_u16(v).is_none());
        }
    }
}
