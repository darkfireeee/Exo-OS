// drivers/fs/src/lib.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// exo-os-driver-fs — Third-party FS drivers  (Exo-OS · separate crate)
// ═══════════════════════════════════════════════════════════════════════════════
//
// This crate contains drivers for THIRD-PARTY filesystems:
//   • ext4  — read/write access for standard Linux ext4 disks
//   • fat32 — read/write access for FAT32 USB drives
//
// ISOLATION:
//   This crate is COMPLETELY INDEPENDENT from the kernel.
//   It does not depend on crate::fs::*, crate::memory::*, etc.
//   It defines its own error types and data structures.
//   The kernel invokes it via the VFS registry (FsTypeRegistry).
//
// DOC6 FS/ v2 — rules FS-EXT4-01..04 and FS-FAT32-01..05.
// ═══════════════════════════════════════════════════════════════════════════════

#![no_std]
#![allow(dead_code)]

extern crate alloc;

/// Classic ext4 driver (standard Linux format — not ext4plus).
pub mod ext4;

/// FAT32 driver (USB drives, universal Windows/Linux/Mac exchange).
pub mod fat32;

// ─────────────────────────────────────────────────────────────────────────────
// Shared error types
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsDriverError {
    /// Invalid format signature (invalid magic).
    BadSignature,
    /// Wrong filesystem type (FAT12/FAT16 instead of FAT32, etc.).
    WrongFsType,
    /// This disk is ext4plus — use the kernel ext4plus driver.
    IsExt4Plus,
    /// Unknown INCOMPAT flags — refusing to mount to protect data.
    UnknownIncompatFlags { flags: u32 },
    /// Dirty journal — mount read-only only.
    JournalNeedsRecovery,
    /// I/O error during read.
    IoError,
    /// Invalid parameter (corrupted BPB, out-of-bounds offset, etc.).
    InvalidParameter,
    /// No space left.
    NoSpace,
    /// Out of memory.
    OutOfMemory,
    /// File/directory not found.
    NotFound,
}

pub type DriverResult<T> = Result<T, FsDriverError>;
