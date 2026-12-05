// drivers/fs/src/fat32/compat.rs
//
// FAT32 — Compatibility verification  (exo-os-driver-fs)
// RULE FS-FAT32-01: Validate BPB + cluster_count.
// RULE FS-FAT32-03: noexec enforced — never execute from FAT32.

use crate::FsDriverError;
use super::bpb::ParsedBpb;

/// FAT32 mount options.
/// RULE FS-FAT32-03: `noexec` is always `true`, never disableable.
#[derive(Clone, Debug)]
pub struct Fat32MountOptions {
    pub read_only: bool,
    /// ALWAYS true — RULE FS-FAT32-03 (immutable MS_NOEXEC).
    pub noexec:    bool,
}

impl Fat32MountOptions {
    pub fn default_secure() -> Self {
        Self { read_only: false, noexec: true }
    }
}

/// Checks that a FAT32 volume is mountable.
pub fn fat32_verify(bpb: &ParsedBpb, opts: &mut Fat32MountOptions) -> Result<(), FsDriverError> {
    if bpb.cluster_count < 65525 {
        return Err(FsDriverError::WrongFsType);
    }
    if bpb.sec_per_cluster == 0 || bpb.num_fats == 0 {
        return Err(FsDriverError::InvalidParameter);
    }
    // RULE FS-FAT32-03: immutable noexec.
    opts.noexec = true;
    Ok(())
}
