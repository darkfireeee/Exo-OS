// drivers/fs/src/fat32/mod.rs
//
// FAT32 — Entry point  (exo-os-driver-fs)
//
// APPLIED RULES:
//   FS-FAT32-01: cluster_count >= 65525 → otherwise reject (WrongFsType)
//   FS-FAT32-02: permissions 0o777 — FAT32 has no UNIX owner
//   FS-FAT32-03: immutable noexec — never execute from FAT32
//   FS-FAT32-04: LFNs reconstructed in reverse order (dir_entry.rs)
//   FS-FAT32-05: FAT1 + FAT2 always written together (fat_table.rs)

pub mod bpb;
pub mod compat;
pub mod fat_table;
pub mod dir_entry;
pub mod cluster;
pub mod alloc;

pub use bpb::{BiosParameterBlock, ParsedBpb, parse_bpb};
pub use compat::{Fat32MountOptions, fat32_verify};
pub use fat_table::{FAT_FREE, FAT_EOC, FAT_BAD, FAT_MASK, is_eoc, is_free, is_bad,
                    read_entry_from_buf, write_entry_to_buf};
pub use dir_entry::{Fat32DirEntry, DirEntryParsed, parse_dir_cluster, lfn_checksum};
pub use cluster::{cluster_to_sector, cluster_is_valid};
pub use alloc::{find_free_cluster, alloc_reset_hint};

// ── FAT32 permissions ────────────────────────────────────────────────────────

/// RULE FS-FAT32-02: permissions 0o777 for all FAT32 files.
/// FAT32 has no concept of UNIX ownership.
pub const FAT32_DEFAULT_PERMISSIONS: u16 = 0o777;

/// RULE FS-FAT32-03: always mount with MS_NOEXEC.
/// Never execute an ELF binary from a FAT32 partition.
pub const FAT32_MOUNT_NOEXEC: bool = true;
