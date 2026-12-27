//! test_mount_size.rs — Mount-size calculation and GPT partition bounds tests.
//!
//! Covers the 6 scenarios required for `exofs-ramdisk-mount`:
//! 1. Raw disk smaller than 512 MiB (8 MiB): accepted, size matches disk, epoch restored on reboot.
//! 2. Raw disk larger than 512 MiB (simulated 1 GiB sparse device): accepted, size matches disk.
//! 3. No disk registered: `prepare_mount_device()` returns `Ok(None)`, no synthetic size invented.
//! 4. Valid GPT ExoFS ROOT partition: size matches partition, `PartitionOffsetDevice` view installed.
//! 5. GPT ExoFS ROOT partition exceeding disk (by 1 block and largely): `Err(InvalidSize)`,
//!    global disk unregistered, raw disk (MBR/GPT) untouched.
//! 6. GPT ExoFS ROOT partition whose `start_lba + sectors` overflows `u64`: `Err(InvalidSize)`,
//!    no panic, global disk unregistered.

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use spin::Mutex;

use exo_partition::crc32::crc32;
use exo_partition::gpt::GPT_SIGNATURE;
use exo_partition::guid::{Guid, GUID_ESP, GUID_EXOOS_ROOT};
use exo_partition::mbr::{MBR_SIGNATURE, MBR_TYPE_GPT_PROTECTIVE};

use super::support::{install_mock_disk, reset_state, MockBlockDevice};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::{DiskOffset, ExofsError, ExofsResult};
use crate::fs::exofs::epoch::epoch_barriers::register_nvme_flush_fn;
use crate::fs::exofs::lifecycle::prepare_mount_device;
use crate::fs::exofs::recovery::boot_recovery::{boot_recovery_sequence, BlockDevice};
use crate::fs::exofs::storage::partition_scan::scan_root;
use crate::fs::exofs::storage::virtio_adapter;
use crate::fs::exofs::syscall::epoch_commit::{
    commit_current_epoch, current_epoch, reset_epoch_counter,
};
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::fs::exofs::syscall::object_store::OBJECT_STORE;

const BLOCK_SIZE: u32 = 512;
const BS: usize = BLOCK_SIZE as usize;

/// Sparse in-memory block device that simulates large capacities (e.g., 1 GiB)
/// without allocating backing memory for untouched blocks.
struct SparseBlockDevice {
    block_size: u32,
    total_blocks: u64,
    blocks: Mutex<BTreeMap<u64, Vec<u8>>>,
}

impl SparseBlockDevice {
    fn new(block_size: u32, total_blocks: u64) -> Self {
        Self {
            block_size,
            total_blocks,
            blocks: Mutex::new(BTreeMap::new()),
        }
    }
}

impl BlockDevice for SparseBlockDevice {
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
        let bs = self.block_size as usize;
        if buf.len() != bs {
            return Err(ExofsError::InvalidArgument);
        }
        if lba >= self.total_blocks {
            return Err(ExofsError::IoError);
        }
        let guard = self.blocks.lock();
        if let Some(stored) = guard.get(&lba) {
            buf.copy_from_slice(stored);
        } else {
            buf.fill(0);
        }
        Ok(())
    }

    fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
        let bs = self.block_size as usize;
        if buf.len() != bs {
            return Err(ExofsError::InvalidArgument);
        }
        if lba >= self.total_blocks {
            return Err(ExofsError::IoError);
        }
        self.blocks.lock().insert(lba, buf.to_vec());
        Ok(())
    }

    fn block_size(&self) -> u32 {
        self.block_size
    }

    fn total_blocks(&self) -> u64 {
        self.total_blocks
    }

    fn flush(&self) -> ExofsResult<()> {
        Ok(())
    }
}

fn teardown() {
    reset_state();
    reset_epoch_counter();
}

/// Writes `bytes` at byte offset `off` within logical block `lba`.
fn put_bytes(disk: &dyn BlockDevice, lba: u64, off: usize, bytes: &[u8]) {
    let mut blk = vec![0u8; BS];
    disk.read_block(lba, &mut blk)
        .expect("read_block failed in put_bytes");
    blk[off..off + bytes.len()].copy_from_slice(bytes);
    disk.write_block(lba, &blk)
        .expect("write_block failed in put_bytes");
}

/// Reads LBAs 0, 1, and 2 (protective MBR, GPT header, GPT entry table) to verify
/// that rejected mounts leave the raw disk untouched.
fn snapshot_gpt_blocks(disk: &dyn BlockDevice) -> [Vec<u8>; 3] {
    let mut out = [vec![0u8; BS], vec![0u8; BS], vec![0u8; BS]];
    for (lba, slot) in out.iter_mut().enumerate() {
        disk.read_block(lba as u64, slot)
            .expect("read_block failed in snapshot_gpt_blocks");
    }
    out
}

/// Writes a valid GPT (protective MBR + header + 4-entry table with real CRC-32)
/// containing an ESP entry and an ExoFS ROOT entry spanning `root_start..=root_end`.
fn write_gpt(disk: &dyn BlockDevice, root_start: u64, root_end: u64) {
    // Protective MBR (LBA 0).
    put_bytes(disk, 0, 446 + 4, &[MBR_TYPE_GPT_PROTECTIVE]);
    put_bytes(disk, 0, 446 + 12, &0xFFFF_FFFFu32.to_le_bytes());
    put_bytes(disk, 0, 510, &MBR_SIGNATURE.to_le_bytes());

    // Partition entry table (LBA 2), 4 entries of 128 B = 512 B.
    let entry_size = 128usize;
    let num_entries = 4u32;
    let mut table = vec![0u8; entry_size * num_entries as usize];
    let mut mk = |slot: usize, ty: &Guid, start: u64, end: u64| {
        let o = slot * entry_size;
        table[o..o + 16].copy_from_slice(&ty.0);
        table[o + 16..o + 32].copy_from_slice(&[(slot as u8) + 1; 16]);
        table[o + 32..o + 40].copy_from_slice(&start.to_le_bytes());
        table[o + 40..o + 48].copy_from_slice(&end.to_le_bytes());
    };
    mk(0, &GUID_ESP, 2048, 2048 + 1024 - 1);
    mk(1, &GUID_EXOOS_ROOT, root_start, root_end);
    let table_crc = crc32(&table);

    // Primary GPT header (LBA 1).
    let mut hdr = vec![0u8; 92];
    hdr[0..8].copy_from_slice(GPT_SIGNATURE);
    hdr[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    hdr[12..16].copy_from_slice(&92u32.to_le_bytes());
    hdr[24..32].copy_from_slice(&1u64.to_le_bytes());
    hdr[32..40].copy_from_slice(&(disk.total_blocks() - 1).to_le_bytes());
    hdr[40..48].copy_from_slice(&34u64.to_le_bytes());
    hdr[48..56].copy_from_slice(&(disk.total_blocks() - 34).to_le_bytes());
    hdr[56..72].copy_from_slice(&[0xCD; 16]);
    hdr[72..80].copy_from_slice(&2u64.to_le_bytes());
    hdr[80..84].copy_from_slice(&num_entries.to_le_bytes());
    hdr[84..88].copy_from_slice(&(entry_size as u32).to_le_bytes());
    hdr[88..92].copy_from_slice(&table_crc.to_le_bytes());
    let hcrc = crc32(&hdr[..92]);
    hdr[16..20].copy_from_slice(&hcrc.to_le_bytes());

    put_bytes(disk, 1, 0, &hdr);
    put_bytes(disk, 2, 0, &table);
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 1: Small raw disk (< 512 MiB) accepted and epoch restored across reboot
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn mount_small_disk_accepted_and_epoch_restored() {
    reset_state();
    reset_epoch_counter();

    const BLOCKS_8_MIB: usize = 16_384;
    const SIZE_8_MIB: u64 = (BLOCKS_8_MIB as u64) * (BLOCK_SIZE as u64);

    let _dev = install_mock_disk(BLOCK_SIZE, BLOCKS_8_MIB);
    register_nvme_flush_fn(virtio_adapter::flush_global_disk);

    let mount_size =
        prepare_mount_device().expect("8 MiB raw disk must be accepted by prepare_mount_device");
    assert_eq!(mount_size, Some(SIZE_8_MIB));
    boot_recovery_sequence().expect("initial boot_recovery_sequence must succeed on 8 MiB disk");

    // Commit one epoch to disk slots.
    let committed = commit_current_epoch().expect("commit on 8 MiB disk failed");
    assert_eq!(committed.new_epoch, 2);

    // Simulate a reboot: clear RAM state while keeping the same disk registered.
    BLOB_CACHE.flush_all_force();
    OBJECT_TABLE.reset_all();
    OBJECT_STORE.reset_all();
    reset_epoch_counter();
    assert_eq!(current_epoch(), 1);

    // Remount and recover: size must still be 8 MiB and epoch must be restored to 2.
    let reboot_size =
        prepare_mount_device().expect("prepare_mount_device on reboot must accept 8 MiB disk");
    assert_eq!(reboot_size, Some(SIZE_8_MIB));
    boot_recovery_sequence().expect("boot_recovery_sequence on reboot must succeed");
    assert_eq!(
        current_epoch(),
        2,
        "epoch must be restored from disk slot instead of resetting to 1"
    );

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 2: Large raw disk (> 512 MiB, simulated 1 GiB without allocating 1 GiB)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn mount_large_disk_accepted() {
    reset_state();
    reset_epoch_counter();

    const BLOCKS_1_GIB: u64 = 2_097_152;
    const SIZE_1_GIB: u64 = BLOCKS_1_GIB * (BLOCK_SIZE as u64);

    let dev = Arc::new(SparseBlockDevice::new(BLOCK_SIZE, BLOCKS_1_GIB));
    virtio_adapter::set_global_disk_for_test(dev);

    let mount_size =
        prepare_mount_device().expect("1 GiB raw disk must be accepted by prepare_mount_device");
    assert_eq!(mount_size, Some(SIZE_1_GIB));
    assert!(virtio_adapter::has_global_disk());
    assert_eq!(virtio_adapter::default_global_disk_size_bytes(), SIZE_1_GIB);

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 3: No disk registered -> Ok(None), no synthetic size invented
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn mount_no_disk_ok() {
    reset_state();
    reset_epoch_counter();

    virtio_adapter::clear_global_disk_for_test();
    assert!(!virtio_adapter::has_global_disk());

    let mount_size =
        prepare_mount_device().expect("prepare_mount_device with no disk must succeed");
    assert_eq!(
        mount_size, None,
        "must not invent a fallback disk size when no disk is registered"
    );
    assert!(!virtio_adapter::has_global_disk());
    boot_recovery_sequence().expect("boot_recovery_sequence with no disk must return Ok(())");

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 4: Valid GPT ExoFS ROOT partition -> partition size & offset view
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn mount_valid_gpt_partition() {
    reset_state();
    reset_epoch_counter();

    const DISK_BLOCKS: usize = 8_192;
    const PART_START: u64 = 4_096;
    const PART_SECTORS: u64 = 2_048;

    let disk = Arc::new(MockBlockDevice::new(BLOCK_SIZE, DISK_BLOCKS));
    write_gpt(disk.as_ref(), PART_START, PART_START + PART_SECTORS - 1);
    put_bytes(disk.as_ref(), PART_START, 0, b"EXOFS-ROOT-PARTITION-MARKER");

    virtio_adapter::set_global_disk_for_test(disk);

    let mount_size =
        prepare_mount_device().expect("valid GPT ExoFS ROOT partition must mount cleanly");
    assert_eq!(mount_size, Some(PART_SECTORS * (BLOCK_SIZE as u64)));
    assert!(virtio_adapter::has_global_disk());

    let active = virtio_adapter::current_global_disk().expect("partition view must be installed");
    assert_eq!(active.total_blocks(), PART_SECTORS);

    // Verify the installed global disk is the PartitionOffsetDevice view starting at PART_START.
    let mut lba0 = vec![0u8; BS];
    active
        .read_block(0, &mut lba0)
        .expect("reading LBA 0 of installed partition view failed");
    assert_eq!(&lba0[..27], b"EXOFS-ROOT-PARTITION-MARKER");

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 5: GPT partition exceeding disk (by 1 block and largely) rejected
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn mount_partition_exceeds_disk_rejected() {
    const DISK_BLOCKS: usize = 4_096;

    // Case (a): partition exceeds physical disk by a single block (start = N - 1, sectors = 2).
    {
        reset_state();
        reset_epoch_counter();

        let disk = Arc::new(MockBlockDevice::new(BLOCK_SIZE, DISK_BLOCKS));
        let start = (DISK_BLOCKS as u64) - 1;
        let end = start + 1; // 2 sectors -> end_exclusive = DISK_BLOCKS + 1
        write_gpt(disk.as_ref(), start, end);
        let before = snapshot_gpt_blocks(disk.as_ref());

        virtio_adapter::set_global_disk_for_test(disk.clone());

        assert_eq!(prepare_mount_device(), Err(ExofsError::InvalidSize));
        assert!(
            !virtio_adapter::has_global_disk(),
            "global disk must be unregistered after rejecting out-of-bounds partition"
        );
        assert!(virtio_adapter::current_global_disk().is_none());
        assert_eq!(
            virtio_adapter::read_at_offset(DiskOffset::ZERO, BS),
            Err(ExofsError::Resource)
        );
        assert_eq!(
            virtio_adapter::write_at_offset(DiskOffset::ZERO, &[0xFF; BS]),
            Err(ExofsError::Resource)
        );
        assert_eq!(
            snapshot_gpt_blocks(disk.as_ref()),
            before,
            "raw disk MBR/GPT blocks must remain untouched after rejection"
        );

        teardown();
    }

    // Case (b): partition largely exceeds physical disk (4096..6144 on a 4096-block disk).
    {
        reset_state();
        reset_epoch_counter();

        let disk = Arc::new(MockBlockDevice::new(BLOCK_SIZE, DISK_BLOCKS));
        write_gpt(disk.as_ref(), 4_096, 4_096 + 2_048 - 1);
        let before = snapshot_gpt_blocks(disk.as_ref());

        virtio_adapter::set_global_disk_for_test(disk.clone());

        assert_eq!(prepare_mount_device(), Err(ExofsError::InvalidSize));
        assert!(
            !virtio_adapter::has_global_disk(),
            "global disk must be unregistered after rejecting truncated GPT disk"
        );
        assert!(virtio_adapter::current_global_disk().is_none());
        assert_eq!(
            virtio_adapter::read_at_offset(DiskOffset::ZERO, BS),
            Err(ExofsError::Resource)
        );
        assert_eq!(
            virtio_adapter::write_at_offset(DiskOffset::ZERO, &[0xFF; BS]),
            Err(ExofsError::Resource)
        );
        assert_eq!(
            snapshot_gpt_blocks(disk.as_ref()),
            before,
            "raw disk MBR/GPT blocks must remain untouched after rejection"
        );

        teardown();
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 6: Partition start_lba + sectors overflowing u64 -> InvalidSize, no panic
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn mount_partition_u64_overflow_rejected() {
    reset_state();
    reset_epoch_counter();

    let disk = Arc::new(MockBlockDevice::new(BLOCK_SIZE, 256));
    // start_lba = u64::MAX - 1, end_lba = u64::MAX -> sectors = 2, start + sectors overflows u64.
    write_gpt(disk.as_ref(), u64::MAX - 1, u64::MAX);
    let before = snapshot_gpt_blocks(disk.as_ref());

    let arc: Arc<dyn BlockDevice> = disk.clone();
    assert_eq!(scan_root(&arc), Err(ExofsError::InvalidSize));

    virtio_adapter::set_global_disk_for_test(disk.clone());
    assert_eq!(prepare_mount_device(), Err(ExofsError::InvalidSize));
    assert!(
        !virtio_adapter::has_global_disk(),
        "global disk must be unregistered after u64 overflow rejection"
    );
    assert_eq!(
        snapshot_gpt_blocks(disk.as_ref()),
        before,
        "raw disk MBR/GPT blocks must remain untouched after overflow rejection"
    );

    teardown();
}
