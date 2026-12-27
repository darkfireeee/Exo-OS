//! The disk, the copies of the catalog and the counts that the tests share.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use super::super::support::{install_mock_disk, reset_state, MockBlockDevice, OrderedOp};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, DiskOffset, EpochFlags, EpochId, ExofsResult, ObjectId};
use crate::fs::exofs::epoch::epoch_barriers::register_nvme_flush_fn;
use crate::fs::exofs::epoch::epoch_record::EpochRecord;
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::storage::superblock::ExoSuperblockDisk;
use crate::fs::exofs::storage::superblock_backup;
use crate::fs::exofs::storage::{layout, virtio_adapter};
use crate::fs::exofs::syscall::epoch_commit::reset_epoch_counter;
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::fs::exofs::syscall::object_store::{
    self, is_zero_pending_marker, DiskGeometry, PersistedBlobMapping, PublishOutcome, WriteTickets,
    OBJECT_STORE,
};

pub(super) const BS_4K: u32 = 4096;
pub(super) const BS_4K_USIZE: usize = 4096;
pub(super) const BLOCKS_16_MIB_4K: usize = 4_096;
pub(super) const DISK_SIZE_16_MIB: u64 = 16 * 1024 * 1024;
pub(super) const HEAP_END_16_MIB: u64 = 4_094;
pub(super) const SLOT_C_LBA_16_MIB: u64 = 4_094;

pub(super) const BLOCKS_2_MIB_4K: usize = 512;
pub(super) const HEAP_END_2_MIB: u64 = 510;

pub(super) const COPY_A_LBA: u64 = 64;
pub(super) const COPY_B_LBA_NORMAL: u64 = 192;
pub(super) const COPY_B_LBA_SMALL: u64 = 128;
pub(super) const COPY_BLOCKS_NORMAL: u64 = 128;
pub(super) const COPY_BLOCKS_SMALL: u64 = 64;

const MAGIC_EXOI: u32 = 0x4558_4F49;
const V1_VERSION: u16 = 1;
const V1_HEADER_SIZE: usize = 32;
const ENTRY_SIZE: usize = 64;
const FREE_ENTRY_SIZE: usize = 16;

pub(in super::super) fn setup_disk(block_size: u32, blocks: usize) -> Arc<MockBlockDevice> {
    reset_state();
    reset_epoch_counter();
    let dev = install_mock_disk(block_size, blocks);
    register_nvme_flush_fn(virtio_adapter::flush_global_disk);
    dev
}

pub(in super::super) fn teardown() {
    reset_state();
    reset_epoch_counter();
}

pub(super) fn reset_ram_state() {
    BLOB_CACHE.flush_all_force();
    OBJECT_TABLE.reset_all();
    OBJECT_STORE.reset_all();
    reset_epoch_counter();
    crate::syscall::fs_bridge::forget_ram_state();
    crate::fs::elf_loader_impl::cache::forget_all();
    crate::security::activity::on_disk::forget_all();
}

pub(in super::super) fn simulate_reboot() {
    reset_ram_state();
    boot_recovery_sequence().expect("boot_recovery_sequence failed on reboot");
}

pub(super) fn test_blob_id(tag: u64) -> BlobId {
    let mut seed = [0u8; 16];
    seed[..8].copy_from_slice(b"CATV2T__");
    seed[8..16].copy_from_slice(&tag.to_le_bytes());
    BlobId::from_bytes_blake3(&seed)
}

pub(super) fn make_payload(tag: u64, blocks: usize, version: u8) -> Vec<u8> {
    let len = blocks * BS_4K_USIZE;
    let mut out = vec![0u8; len];
    let fill = ((tag as u8).wrapping_mul(37)).wrapping_add(version.wrapping_mul(13)).wrapping_add(1);
    out.fill(fill);
    // Stamp unique header and tail in every 512B sector so partial writes are caught.
    let mut off = 0usize;
    while off < len {
        out[off..off + 8].copy_from_slice(&tag.to_le_bytes());
        out[off + 8] = version;
        out[off + 9..off + 13].copy_from_slice(&(off as u32).to_le_bytes());
        out[off + 504..off + 512].copy_from_slice(&(!tag).to_le_bytes());
        off += 512;
    }
    out
}

fn data_lba_start_expected(heap_end_lba: u64) -> u64 {
    if heap_end_lba > 2048 {
        2048
    } else if heap_end_lba > 0x0301 {
        0x0301
    } else if heap_end_lba > 192 {
        192
    } else {
        1
    }
}

/// Verifies TASK.md §3 accounting invariant:
/// - No block is referenced twice or simultaneously occupied and free/deferred/reserved.
/// - occupied + free + deferred + reserved == next_lba - data_lba_start (excluding reserved end zone).
/// - When `after_reboot` is true, deferred_free and active_writes are empty.
pub(in super::super) fn assert_store_accounting(heap_end_lba: u64, after_reboot: bool) {
    let snap = OBJECT_STORE.test_accounting_snapshot();
    if after_reboot {
        assert!(
            snap.deferred_free.is_empty(),
            "deferred_free must be empty after reboot, got {:?}",
            snap.deferred_free
        );
        assert!(
            snap.active_writes.is_empty(),
            "active_writes must be empty after reboot, got {:?}",
            snap.active_writes
        );
    }

    let start = data_lba_start_expected(heap_end_lba);
    let mut intervals: Vec<(u64, u64, &'static str)> = Vec::new();

    for (blob_id, m) in &snap.mappings {
        if is_zero_pending_marker(blob_id) {
            continue;
        }
        if m.allocated_blocks == 0 || m.base_lba >= heap_end_lba {
            continue;
        }
        let clamped = m.allocated_blocks.min(heap_end_lba - m.base_lba);
        assert!(
            m.base_lba >= start,
            "mapping base_lba {} below data start {}",
            m.base_lba,
            start
        );
        intervals.push((m.base_lba, clamped, "occupied"));
    }

    for &(base, blocks) in &snap.free_extents {
        if blocks == 0 {
            continue;
        }
        assert!(
            base >= start && base + blocks <= heap_end_lba,
            "free extent [{}, {}) outside [{}, {})",
            base,
            base + blocks,
            start,
            heap_end_lba
        );
        intervals.push((base, blocks, "free"));
    }

    for &(base, blocks, _) in &snap.deferred_free {
        if blocks == 0 {
            continue;
        }
        assert!(
            base >= start && base + blocks <= heap_end_lba,
            "deferred extent [{}, {}) outside [{}, {})",
            base,
            base + blocks,
            start,
            heap_end_lba
        );
        intervals.push((base, blocks, "deferred"));
    }

    for &(_, _, base, blocks, _) in &snap.active_writes {
        if blocks == 0 {
            continue;
        }
        assert!(
            base >= start && base + blocks <= heap_end_lba,
            "reserved active write [{}, {}) outside [{}, {})",
            base,
            base + blocks,
            start,
            heap_end_lba
        );
        intervals.push((base, blocks, "reserved"));
    }

    intervals.sort_by_key(|&(base, _, _)| base);
    let mut total_blocks = 0u64;
    let mut prev_end = start;
    for &(base, blocks, kind) in &intervals {
        assert!(
            base >= prev_end,
            "overlapping block ranges: prev_end={} > {} [{}, {})",
            prev_end,
            kind,
            base,
            base + blocks
        );
        prev_end = base + blocks;
        total_blocks += blocks;
    }

    let expected_span = if snap.next_lba > start {
        snap.next_lba.min(heap_end_lba) - start
    } else {
        0
    };
    assert_eq!(
        total_blocks, expected_span,
        "block accounting mismatch: occupied+free+deferred+reserved={} != next_lba({})-start({})={}",
        total_blocks, snap.next_lba, start, expected_span
    );
}

pub(super) fn apply_write(img: &mut [u8], lba: u64, data: &[u8], block_size: usize) {
    let off = (lba as usize) * block_size;
    img[off..off + block_size].copy_from_slice(data);
}

/// Replays all 3 power-loss models from TASK.md §2.1 on `(initial_disk, ops)`:
/// - Model 1: in-order prefixes 0..=ops.len()
/// - Model 2: 512-byte mid-block sector cuts on every write
/// - Model 3: power set of writes within each flush-delimited interval
///   (fails loudly if any interval exceeds 10 writes — never silently truncates).
pub(in super::super) fn run_crash_matrix<F>(
    dev: &MockBlockDevice,
    initial_disk: &[u8],
    ops: &[OrderedOp],
    block_size: usize,
    mut verify: F,
) where
    F: FnMut(&str),
{
    // Model 1: in-order block boundaries.
    let mut cur = initial_disk.to_vec();
    for k in 0..=ops.len() {
        dev.restore_storage(&cur);
        simulate_reboot();
        verify("model1");
        if k < ops.len() {
            if let OrderedOp::Write(lba, ref data) = ops[k] {
                apply_write(&mut cur, lba, data, block_size);
            }
        }
    }

    // Model 2: mid-block 512-byte sector splits.
    let sectors_per_block = block_size / 512;
    let mut cur = initial_disk.to_vec();
    for op in ops {
        if let OrderedOp::Write(lba, ref data) = *op {
            let base = (lba as usize) * block_size;
            for s in 1..sectors_per_block {
                let mut torn = cur.clone();
                let cut = s * 512;
                torn[base..base + cut].copy_from_slice(&data[..cut]);
                dev.restore_storage(&torn);
                simulate_reboot();
                verify("model2");
            }
            apply_write(&mut cur, lba, data, block_size);
        }
    }

    // Model 3: reordered cache within each flush interval (<= 10 writes per interval).
    let mut durable = initial_disk.to_vec();
    let mut interval_writes: Vec<(u64, &[u8])> = Vec::new();
    for op in ops {
        match op {
            OrderedOp::Write(lba, data) => {
                interval_writes.push((*lba, data.as_slice()));
            }
            OrderedOp::Flush => {
                assert!(
                    interval_writes.len() <= 10,
                    "Model 3 interval exceeded 10 writes ({}); refusing silent truncation",
                    interval_writes.len()
                );
                let subsets = 1usize << interval_writes.len();
                for mask in 0..subsets {
                    let mut cand = durable.clone();
                    for (bit, &(lba, data)) in interval_writes.iter().enumerate() {
                        if (mask & (1usize << bit)) != 0 {
                            apply_write(&mut cand, lba, data, block_size);
                        }
                    }
                    dev.restore_storage(&cand);
                    simulate_reboot();
                    verify("model3");
                }
                for &(lba, data) in &interval_writes {
                    apply_write(&mut durable, lba, data, block_size);
                }
                interval_writes.clear();
            }
        }
    }
    if !interval_writes.is_empty() {
        assert!(
            interval_writes.len() <= 10,
            "Model 3 trailing interval exceeded 10 writes ({}); refusing silent truncation",
            interval_writes.len()
        );
        let subsets = 1usize << interval_writes.len();
        for mask in 0..subsets {
            let mut cand = durable.clone();
            for (bit, &(lba, data)) in interval_writes.iter().enumerate() {
                if (mask & (1usize << bit)) != 0 {
                    apply_write(&mut cand, lba, data, block_size);
                }
            }
            dev.restore_storage(&cand);
            simulate_reboot();
            verify("model3");
        }
    }
}

pub(super) fn read_raw_block(lba: u64) -> Vec<u8> {
    virtio_adapter::with_global_disk(|device| {
        let mut buf = vec![0u8; device.block_size() as usize];
        device.read_block(lba, &mut buf)?;
        Ok(buf)
    })
    .expect("read_raw_block failed")
}

pub(super) fn write_raw_blocks(start_lba: u64, data: &[u8], block_size: usize) {
    assert_eq!(data.len() % block_size, 0);
    virtio_adapter::with_global_disk(|device| {
        let mut lba = start_lba;
        let mut pos = 0usize;
        while pos < data.len() {
            device.write_block(lba, &data[pos..pos + block_size])?;
            lba += 1;
            pos += block_size;
        }
        device.flush()
    })
    .expect("write_raw_blocks failed");
}

pub(super) fn write_raw_v1_catalog(
    mappings: &[(BlobId, PersistedBlobMapping)],
    free_extents: &[(u64, u64)],
    next_lba: u64,
    block_size: usize,
) {
    let used = V1_HEADER_SIZE + mappings.len() * ENTRY_SIZE + free_extents.len() * FREE_ENTRY_SIZE;
    let total = block_size * (COPY_BLOCKS_NORMAL as usize);
    assert!(used <= total, "raw v1 catalog exceeds 128 blocks");
    let mut buf = Vec::with_capacity(total);
    buf.extend_from_slice(&MAGIC_EXOI.to_le_bytes());
    buf.extend_from_slice(&V1_VERSION.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&next_lba.to_le_bytes());
    buf.extend_from_slice(&(mappings.len() as u32).to_le_bytes());
    buf.extend_from_slice(&(free_extents.len() as u32).to_le_bytes());
    buf.extend_from_slice(&0u64.to_le_bytes());
    for (id, m) in mappings {
        buf.extend_from_slice(id.as_bytes());
        buf.extend_from_slice(&m.base_lba.to_le_bytes());
        buf.extend_from_slice(&m.allocated_blocks.to_le_bytes());
        buf.extend_from_slice(&m.size_bytes.to_le_bytes());
        buf.extend_from_slice(&m.block_size.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
    }
    for &(base, blocks) in free_extents {
        buf.extend_from_slice(&base.to_le_bytes());
        buf.extend_from_slice(&blocks.to_le_bytes());
    }
    buf.resize(total, 0);
    write_raw_blocks(COPY_A_LBA, &buf, block_size);
}

pub(super) fn write_v2_copy(
    start_lba: u64,
    max_blocks: u64,
    mappings: &[(BlobId, PersistedBlobMapping)],
    free_extents: &[(u64, u64)],
    next_lba: u64,
    generation: u64,
    block_size: usize,
) {
    let mut buf = object_store::test_serialize_catalog_v2(
        mappings,
        free_extents,
        next_lba,
        block_size,
        generation,
        max_blocks,
    )
    .expect("test_serialize_catalog_v2 failed");
    buf.resize(block_size * (max_blocks as usize), 0);
    write_raw_blocks(start_lba, &buf, block_size);
}

pub(super) fn populate_files(count: u64) -> BTreeMap<BlobId, Vec<u8>> {
    let mut expected = BTreeMap::new();
    for i in 0..count {
        let id = test_blob_id(i + 1);
        let data = make_payload(i + 1, 1, 1);
        assert!(object_store::persist_blob_data_if_disk_options(id, &data, false, false)
            .expect("populate data write"));
        expected.insert(id, data);
    }
    assert!(object_store::persist_catalog_to_global_disk().expect("populate catalog persist"));
    expected
}

pub(super) fn verify_untouched_files(files: &BTreeMap<BlobId, Vec<u8>>, skip: Option<BlobId>, model: &str) {
    for (&id, want) in files {
        if Some(id) == skip {
            continue;
        }
        let got = object_store::load_blob_data_if_available(&id)
            .expect("load untouched file")
            .unwrap_or_else(|| panic!("{model}: untouched file disappeared"));
        assert_eq!(&got, want, "{model}: untouched file content corrupted");
    }
}

pub(super) fn write_superblock_and_epoch(disk_size: u64, epoch_id: u64) {
    let mut sb = ExoSuperblockDisk::new_volume(disk_size, b"exofs-v2", [0x42; 16], 1);
    sb.epoch_current = epoch_id;
    sb.finalize();
    let write_fn = |data: &[u8], offset: DiskOffset| -> ExofsResult<usize> {
        virtio_adapter::write_at_offset(offset, data)
    };
    superblock_backup::write_superblock_mirrors(&sb, disk_size, false, &write_fn)
        .expect("write_superblock_mirrors");
    let rec = EpochRecord::new(
        EpochId(epoch_id),
        EpochFlags::COMMITTED,
        epoch_id * 100,
        ObjectId([epoch_id as u8; 32]),
        DiskOffset(1024 * 1024),
        DiskOffset::ZERO,
    );
    virtio_adapter::write_at_offset(layout::epoch_slot_a(), &rec.to_bytes())
        .expect("write epoch slot A");
}

pub(super) fn verify_copy_is_valid_v2(start_lba: u64, expected_min_gen: u64) -> u64 {
    let hdr = read_raw_block(start_lba);
    let magic = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let ver = u16::from_le_bytes([hdr[4], hdr[5]]);
    let gen = u64::from_le_bytes([
        hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
    ]);
    assert_eq!(magic, MAGIC_EXOI, "copy at LBA {start_lba} missing EXOI magic");
    assert_eq!(ver, 2, "copy at LBA {start_lba} is not v2");
    assert!(gen >= expected_min_gen, "copy at LBA {start_lba} gen={gen} < {expected_min_gen}");
    gen
}

/// Reserves `blocks` new blocks for one registered blob.
pub(super) fn reserve(tickets: &WriteTickets, blocks: u64) -> PersistedBlobMapping {
    OBJECT_STORE
        .reserve_blocks(tickets.id(0), blocks * BS_4K as u64, &GEOMETRY_16_MIB)
        .expect("reserve")
        .expect("not cancelled")
}

pub(super) const GEOMETRY_16_MIB: DiskGeometry = DiskGeometry {
    block_size: BS_4K,
    heap_end: HEAP_END_16_MIB,
    catalog_bytes: COPY_BLOCKS_NORMAL * BS_4K as u64,
};

pub(super) fn publish(tickets: &WriteTickets, version: u64, mapping: PersistedBlobMapping) -> PublishOutcome {
    OBJECT_STORE
        .publish_writes(&[(tickets.id(0), version, mapping)], &[], &GEOMETRY_16_MIB)
        .expect("publish")[0]
}
