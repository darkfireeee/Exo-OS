// SPDX-License-Identifier: GPL-3.0
// ExoFS — object_kind/code.rs
// CodeDescriptor — executable objects (ELFs verified by BlobId + signature).
//
// Rules:
//   HASH-01  : BlobId = Blake3(raw data)
//   SEC-04   : content never logged
//   ONDISK-01: CodeDescriptorDisk #[repr(C, packed)]
//   ARITH-02 : checked_add / saturating_* everywhere

use core::fmt;
use core::mem;

use crate::fs::exofs::core::{
    blake3_hash, compute_blob_id, BlobId, DiskOffset, EpochId, ExofsError, ExofsResult, ObjectId,
};

// ── Constants ───────────────────────────────────────────────────────────────────

/// ELF magic (\x7fELF).
pub const ELF_MAGIC: [u8; 4] = [0x7F, b'E', b'L', b'F'];

/// Magic of a CodeDescriptorDisk.
pub const CODE_DESCRIPTOR_MAGIC: u32 = 0xC0DE_0100;

/// Format version of CodeDescriptorDisk.
pub const CODE_DESCRIPTOR_VERSION: u8 = 1;

/// Maximum size of an executable (256 MiB).
pub const CODE_MAX_SIZE: u64 = 256 * 1024 * 1024;

/// Length of code signature (Ed25519 = 64 bytes, max slot).
pub const CODE_SIGNATURE_LEN: usize = 64;

/// Length of stored public key.
pub const CODE_PUBKEY_LEN: usize = 32;

// ── Code Flags ─────────────────────────────────────────────────────────────────

pub const CODE_FLAG_ELF_VERIFIED: u16 = 1 << 0; // ELF headers verified
pub const CODE_FLAG_SIGNATURE_VALID: u16 = 1 << 1; // Ed25519 signature verified
pub const CODE_FLAG_PRIVILEGED: u16 = 1 << 2; // Can execute in Ring 0
pub const CODE_FLAG_STRIPPED: u16 = 1 << 3; // Debug sections stripped
pub const CODE_FLAG_PIE: u16 = 1 << 4; // Position-Independent Exec
pub const CODE_FLAG_SEALED: u16 = 1 << 5; // Immutable, never recompiled
pub const CODE_FLAG_TRUSTED: u16 = 1 << 6; // Approved by Trusted CA

// ── ELF class & machine ────────────────────────────────────────────────────────

/// ELF class (EI_CLASS).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ElfClass {
    Class32 = 1,
    Class64 = 2,
    Unknown = 0xFF,
}

impl ElfClass {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Class32,
            2 => Self::Class64,
            _ => Self::Unknown,
        }
    }
}

/// ELF machine architecture (e_machine, 16-bit).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum ElfMachine {
    X86 = 0x0003,
    X86_64 = 0x003E,
    Arm = 0x0028,
    Arm64 = 0x00B7,
    RiscV = 0x00F3,
    Unknown = 0xFFFF,
}

impl ElfMachine {
    pub fn from_u16(v: u16) -> Self {
        match v {
            0x0003 => Self::X86,
            0x003E => Self::X86_64,
            0x0028 => Self::Arm,
            0x00B7 => Self::Arm64,
            0x00F3 => Self::RiscV,
            _ => Self::Unknown,
        }
    }
}

// ── CodeDescriptorDisk ─────────────────────────────────────────────────────────

/// On-disk representation of an executable code descriptor (192 bytes).
///
/// Layout:
/// ```text
///   0..  3  magic        u32
///   4.. 35  blob_id      [u8;32]
///  36.. 67  object_id    [u8;32]
///  68.. 75  disk_offset  u64
///  76.. 83  size         u64
///  84.. 91  epoch_create u64
///  92.. 93  flags        u16
///  94       elf_class    u8       (EI_CLASS)
///  95       version      u8
///  96.. 97  elf_machine  u16
///  98.. 99  _pad0        [u8;2]
/// 100..131  signature    [u8;32]  (Ed25519 signature hash)
/// 132..163  pubkey_hash  [u8;32]  (Blake3 of public key)
/// 164..175  _pad1        [u8;12]
/// 176..191  checksum     [u8;16]  (truncated Blake3 of the first 176 bytes)
/// ```
#[repr(C, packed)]
#[derive(Copy, Clone)]
pub struct CodeDescriptorDisk {
    pub magic: u32,
    pub blob_id: [u8; 32],
    pub object_id: [u8; 32],
    pub disk_offset: u64,
    pub size: u64,
    pub epoch_create: u64,
    pub flags: u16,
    pub elf_class: u8,
    pub version: u8,
    pub elf_machine: u16,
    pub _pad0: [u8; 2],
    pub signature: [u8; 32], // hash of Ed25519 signature
    pub pubkey_hash: [u8; 32],
    pub _pad1: [u8; 12],
    pub checksum: [u8; 16],
}

const _: () = assert!(
    mem::size_of::<CodeDescriptorDisk>() == 192,
    "CodeDescriptorDisk doit être 192 octets (ONDISK-01)"
);

impl CodeDescriptorDisk {
    pub fn compute_checksum(&self) -> [u8; 16] {
        let raw: &[u8; 192] =
            // SAFETY: pointer derived from a slice whose length was verified.
            unsafe { &*(self as *const CodeDescriptorDisk as *const [u8; 192]) };
        let full = blake3_hash(&raw[..176]);
        let mut out = [0u8; 16];
        out.copy_from_slice(&full[..16]);
        out
    }

    pub fn verify(&self) -> ExofsResult<()> {
        if { self.magic } != CODE_DESCRIPTOR_MAGIC {
            return Err(ExofsError::Corrupt);
        }
        if { self.version } != CODE_DESCRIPTOR_VERSION {
            return Err(ExofsError::IncompatibleVersion);
        }
        let computed = self.compute_checksum();
        if { self.checksum } != computed {
            return Err(ExofsError::Corrupt);
        }
        Ok(())
    }
}

impl fmt::Debug for CodeDescriptorDisk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CodeDescriptorDisk {{ size: {}, flags: {:#x}, elf_class: {} }}",
            { self.size },
            { self.flags },
            { self.elf_class },
        )
    }
}

// ── CodeValidationResult ───────────────────────────────────────────────────────

/// Result of validating a Code object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeValidationResult {
    /// Full validation succeeded.
    Valid,
    /// Missing or invalid ELF magic.
    BadElfMagic,
    /// Unsupported ELF class.
    UnsupportedElfClass,
    /// Unrecognized machine architecture.
    UnknownMachine,
    /// Too large (> CODE_MAX_SIZE).
    TooLarge,
    /// BlobId does not match data.
    BlobIdMismatch,
    /// Invalid or missing signature.
    SignatureInvalid,
    /// Object marked as partial (incomplete upload).
    Partial,
}

impl fmt::Display for CodeValidationResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Valid => write!(f, "valid"),
            Self::BadElfMagic => write!(f, "bad ELF magic"),
            Self::UnsupportedElfClass => write!(f, "unsupported ELF class"),
            Self::UnknownMachine => write!(f, "unknown ELF machine"),
            Self::TooLarge => write!(f, "code too large"),
            Self::BlobIdMismatch => write!(f, "blob_id mismatch"),
            Self::SignatureInvalid => write!(f, "signature invalid"),
            Self::Partial => write!(f, "partial upload"),
        }
    }
}

// ── In-memory CodeDescriptor ───────────────────────────────────────────────────

/// In-memory descriptor of an ExoFS Code object.
pub struct CodeDescriptor {
    /// BlobId of the code (raw Blake3).
    pub blob_id: BlobId,
    /// Owning object.
    pub object_id: ObjectId,
    /// Payload disk offset.
    pub disk_offset: DiskOffset,
    /// Size in bytes.
    pub size: u64,
    /// Creation epoch.
    pub epoch_create: EpochId,
    /// Flags (CODE_FLAG_*).
    pub flags: u16,
    /// ELF class.
    pub elf_class: ElfClass,
    /// Machine architecture.
    pub elf_machine: ElfMachine,
    /// Hash of signing public key.
    pub pubkey_hash: [u8; 32],
    /// Hash of Ed25519 signature.
    pub signature: [u8; 32],
}

impl CodeDescriptor {
    // ── Constructors ───────────────────────────────────────────────────────────

    /// Creates a new CodeDescriptor after basic ELF validation.
    ///
    /// Does NOT verify the signature (must be done separately).
    pub fn new(
        data: &[u8],
        object_id: ObjectId,
        disk_offset: DiskOffset,
        epoch: EpochId,
    ) -> ExofsResult<Self> {
        if data.len() as u64 > CODE_MAX_SIZE {
            return Err(ExofsError::Overflow);
        }
        // Minimal ELF validation.
        let vr = validate_elf_header(data);
        if vr != CodeValidationResult::Valid {
            return Err(ExofsError::InvalidArgument);
        }
        // HASH-01: BlobId on raw data.
        let blob_id = compute_blob_id(data);
        let elf_class = if data.len() > 4 {
            ElfClass::from_u8(data[4])
        } else {
            ElfClass::Unknown
        };
        let elf_machine = if data.len() > 19 {
            let m = u16::from_le_bytes([data[18], data[19]]);
            ElfMachine::from_u16(m)
        } else {
            ElfMachine::Unknown
        };
        Ok(Self {
            blob_id,
            object_id,
            disk_offset,
            size: data.len() as u64,
            epoch_create: epoch,
            flags: CODE_FLAG_ELF_VERIFIED,
            elf_class,
            elf_machine,
            pubkey_hash: [0u8; 32],
            signature: [0u8; 32],
        })
    }

    /// Reconstructs from on-disk (HDR-03: verify() first).
    pub fn from_disk(d: &CodeDescriptorDisk) -> ExofsResult<Self> {
        d.verify()?;
        Ok(Self {
            blob_id: BlobId(d.blob_id),
            object_id: ObjectId(d.object_id),
            disk_offset: DiskOffset(d.disk_offset),
            size: d.size,
            epoch_create: EpochId(d.epoch_create),
            flags: d.flags,
            elf_class: ElfClass::from_u8(d.elf_class),
            elf_machine: ElfMachine::from_u16(d.elf_machine),
            pubkey_hash: d.pubkey_hash,
            signature: d.signature,
        })
    }

    // ── Serialization ──────────────────────────────────────────────────────────

    pub fn to_disk(&self) -> CodeDescriptorDisk {
        let mut d = CodeDescriptorDisk {
            magic: CODE_DESCRIPTOR_MAGIC,
            blob_id: self.blob_id.0,
            object_id: self.object_id.0,
            disk_offset: self.disk_offset.0,
            size: self.size,
            epoch_create: self.epoch_create.0,
            flags: self.flags,
            elf_class: self.elf_class as u8,
            version: CODE_DESCRIPTOR_VERSION,
            elf_machine: self.elf_machine as u16,
            _pad0: [0; 2],
            signature: self.signature,
            pubkey_hash: self.pubkey_hash,
            _pad1: [0; 12],
            checksum: [0; 16],
        };
        d.checksum = d.compute_checksum();
        d
    }

    // ── Verification ──────────────────────────────────────────────────────────

    /// Verifies that `data` matches the BlobId and validates ELF headers.
    ///
    /// SEC-04: data is not logged on error.
    pub fn verify_content(&self, data: &[u8]) -> ExofsResult<CodeValidationResult> {
        if data.len() as u64 > CODE_MAX_SIZE {
            return Ok(CodeValidationResult::TooLarge);
        }
        let computed = compute_blob_id(data);
        if computed != self.blob_id {
            return Ok(CodeValidationResult::BlobIdMismatch);
        }
        let vr = validate_elf_header(data);
        if vr != CodeValidationResult::Valid {
            return Ok(vr);
        }
        Ok(CodeValidationResult::Valid)
    }

    /// Records a public key hash and Ed25519 signature hash.
    ///
    /// Ed25519 verification is performed BEFORE this call by
    /// scheduler/security; here we only store the hashes.
    pub fn record_signature(&mut self, pubkey_hash: [u8; 32], sig_hash: [u8; 32]) {
        self.pubkey_hash = pubkey_hash;
        self.signature = sig_hash;
        self.flags |= CODE_FLAG_SIGNATURE_VALID;
    }

    /// Marks this code as approved (CODE_FLAG_TRUSTED).
    pub fn mark_trusted(&mut self) {
        self.flags |= CODE_FLAG_TRUSTED;
    }

    /// True if the signature is marked valid.
    #[inline]
    pub fn has_valid_signature(&self) -> bool {
        self.flags & CODE_FLAG_SIGNATURE_VALID != 0
    }

    /// True if this code can execute in Ring 0 (kernel).
    #[inline]
    pub fn is_privileged(&self) -> bool {
        self.flags & CODE_FLAG_PRIVILEGED != 0
    }

    // ── Validation ────────────────────────────────────────────────────────────

    pub fn validate(&self) -> ExofsResult<()> {
        if self.size == 0 || self.size > CODE_MAX_SIZE {
            return Err(ExofsError::InvalidArgument);
        }
        if matches!(self.elf_class, ElfClass::Unknown) {
            return Err(ExofsError::InvalidArgument);
        }
        Ok(())
    }
}

impl fmt::Display for CodeDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CodeDescriptor {{ size: {}, machine: {:?}, class: {:?}, \
             flags: {:#x}, trusted: {} }}",
            self.size,
            self.elf_machine,
            self.elf_class,
            self.flags,
            self.flags & CODE_FLAG_TRUSTED != 0,
        )
    }
}

impl fmt::Debug for CodeDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

// ── ELF utility functions ──────────────────────────────────────────────────────

/// Validates the minimal ELF headers of a buffer.
///
/// Returns `CodeValidationResult::Valid` if OK, otherwise the rejection reason.
pub fn validate_elf_header(data: &[u8]) -> CodeValidationResult {
    if data.len() < 64 {
        return CodeValidationResult::BadElfMagic;
    }
    if data[0..4] != ELF_MAGIC {
        return CodeValidationResult::BadElfMagic;
    }
    match ElfClass::from_u8(data[4]) {
        ElfClass::Unknown => return CodeValidationResult::UnsupportedElfClass,
        _ => {}
    }
    if (data.len() as u64) > CODE_MAX_SIZE {
        return CodeValidationResult::TooLarge;
    }
    CodeValidationResult::Valid
}

/// Verifies that `data` is a valid ELF and matches `blob_id`.
///
/// Used by object_loader before memory mapping.
/// SEC-04: data is not logged.
pub fn code_is_valid(data: &[u8], blob_id: &BlobId) -> bool {
    if validate_elf_header(data) != CodeValidationResult::Valid {
        return false;
    }
    let computed = compute_blob_id(data);
    &computed == blob_id
}

// ── CodeStats ──────────────────────────────────────────────────────────────────

/// Aggregated statistics for Code objects.
#[derive(Default, Debug)]
pub struct CodeStats {
    pub total: u64,
    pub privileged: u64,
    pub trusted: u64,
    pub signed: u64,
    pub pie_count: u64,
    pub x86_64_count: u64,
    pub arm64_count: u64,
    pub total_bytes: u64,
}

impl CodeStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, c: &CodeDescriptor) {
        self.total = self.total.saturating_add(1);
        self.total_bytes = self.total_bytes.saturating_add(c.size);
        if c.is_privileged() {
            self.privileged = self.privileged.saturating_add(1);
        }
        if c.flags & CODE_FLAG_TRUSTED != 0 {
            self.trusted = self.trusted.saturating_add(1);
        }
        if c.has_valid_signature() {
            self.signed = self.signed.saturating_add(1);
        }
        if c.flags & CODE_FLAG_PIE != 0 {
            self.pie_count = self.pie_count.saturating_add(1);
        }
        if matches!(c.elf_machine, ElfMachine::X86_64) {
            self.x86_64_count = self.x86_64_count.saturating_add(1);
        }
        if matches!(c.elf_machine, ElfMachine::Arm64) {
            self.arm64_count = self.arm64_count.saturating_add(1);
        }
    }
}

impl fmt::Display for CodeStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CodeStats {{ total: {}, privileged: {}, trusted: {}, \
             signed: {}, PIE: {}, bytes: {} }}",
            self.total,
            self.privileged,
            self.trusted,
            self.signed,
            self.pie_count,
            self.total_bytes,
        )
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn make_fake_elf() -> alloc::vec::Vec<u8> {
        let mut elf = alloc::vec![0u8; 64];
        elf[0..4].copy_from_slice(&ELF_MAGIC);
        elf[4] = 2; // ELF64
        elf[18] = 0x3E;
        elf[19] = 0x00; // x86_64
        elf
    }

    #[test]
    fn test_validate_elf_too_short() {
        assert_ne!(validate_elf_header(b"ELF"), CodeValidationResult::Valid);
    }

    #[test]
    fn test_validate_elf_bad_magic() {
        let data = [0u8; 64];
        assert_eq!(
            validate_elf_header(&data),
            CodeValidationResult::BadElfMagic
        );
    }

    #[test]
    fn test_validate_elf_ok() {
        let elf = make_fake_elf();
        assert_eq!(validate_elf_header(&elf), CodeValidationResult::Valid);
    }

    #[test]
    fn test_code_descriptor_disk_size() {
        assert_eq!(mem::size_of::<CodeDescriptorDisk>(), 192);
    }

    #[test]
    fn test_code_is_valid_tampered() {
        let elf = make_fake_elf();
        let id = compute_blob_id(&elf);
        let mut tampered = elf.clone();
        tampered[63] ^= 0xFF;
        assert!(!code_is_valid(&tampered, &id));
    }
}
