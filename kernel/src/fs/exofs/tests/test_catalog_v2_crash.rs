//! test_catalog_v2_crash.rs — 33 crash-safety, concurrency, conversion, and
//! accounting tests for ExoFS catalog v2 (TASK.md §3, PLAN.md Step 5 & §10.8).

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::support::{
    install_mock_disk, reset_state, FailMode, MockBlockDevice, OrderedOp,
};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::{
    BlobId, DiskOffset, EpochFlags, EpochId, ExofsError, ExofsResult, ObjectId,
};
use crate::fs::exofs::crypto::at_rest;
use crate::fs::exofs::epoch::epoch_barriers::register_nvme_flush_fn;
use crate::fs::exofs::epoch::epoch_record::EpochRecord;
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::storage::superblock::ExoSuperblockDisk;
use crate::fs::exofs::storage::superblock_backup;
use crate::fs::exofs::storage::{layout, virtio_adapter};
use crate::fs::exofs::syscall::epoch_commit::{
    commit_current_epoch, current_epoch, reset_epoch_counter,
};
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::fs::exofs::syscall::object_store::{
    self, is_zero_pending_marker, zero_pending_marker_for_lba, DiskGeometry,
    PersistedBlobMapping, PublishOutcome, WriteTickets, OBJECT_STORE,
};

const BS_4K: u32 = 4096;
const BS_4K_USIZE: usize = 4096;
const BLOCKS_16_MIB_4K: usize = 4_096;
const DISK_SIZE_16_MIB: u64 = 16 * 1024 * 1024;
const HEAP_END_16_MIB: u64 = 4_094;
const SLOT_C_LBA_16_MIB: u64 = 4_094;

const BLOCKS_2_MIB_4K: usize = 512;
const HEAP_END_2_MIB: u64 = 510;

const COPY_A_LBA: u64 = 64;
const COPY_B_LBA_NORMAL: u64 = 192;
const COPY_B_LBA_SMALL: u64 = 128;
const COPY_BLOCKS_NORMAL: u64 = 128;
const COPY_BLOCKS_SMALL: u64 = 64;

const MAGIC_EXOI: u32 = 0x4558_4F49;
const V1_VERSION: u16 = 1;
const V1_HEADER_SIZE: usize = 32;
const ENTRY_SIZE: usize = 64;
const FREE_ENTRY_SIZE: usize = 16;

pub(super) fn setup_disk(block_size: u32, blocks: usize) -> Arc<MockBlockDevice> {
    reset_state();
    reset_epoch_counter();
    let dev = install_mock_disk(block_size, blocks);
    register_nvme_flush_fn(virtio_adapter::flush_global_disk);
    dev
}

pub(super) fn teardown() {
    reset_state();
    reset_epoch_counter();
}

fn reset_ram_state() {
    BLOB_CACHE.flush_all_force();
    OBJECT_TABLE.reset_all();
    OBJECT_STORE.reset_all();
    reset_epoch_counter();
    crate::syscall::fs_bridge::forget_ram_state();
    crate::fs::elf_loader_impl::registry::forget_elf_blobs();
}

pub(super) fn simulate_reboot() {
    reset_ram_state();
    boot_recovery_sequence().expect("boot_recovery_sequence failed on reboot");
}

fn test_blob_id(tag: u64) -> BlobId {
    let mut seed = [0u8; 16];
    seed[..8].copy_from_slice(b"CATV2T__");
    seed[8..16].copy_from_slice(&tag.to_le_bytes());
    BlobId::from_bytes_blake3(&seed)
}

fn make_payload(tag: u64, blocks: usize, version: u8) -> Vec<u8> {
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
pub(super) fn assert_store_accounting(heap_end_lba: u64, after_reboot: bool) {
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

fn apply_write(img: &mut [u8], lba: u64, data: &[u8], block_size: usize) {
    let off = (lba as usize) * block_size;
    img[off..off + block_size].copy_from_slice(data);
}

/// Replays all 3 power-loss models from TASK.md §2.1 on `(initial_disk, ops)`:
/// - Model 1: in-order prefixes 0..=ops.len()
/// - Model 2: 512-byte mid-block sector cuts on every write
/// - Model 3: power set of writes within each flush-delimited interval
///   (fails loudly if any interval exceeds 10 writes — never silently truncates).
pub(super) fn run_crash_matrix<F>(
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

fn read_raw_block(lba: u64) -> Vec<u8> {
    virtio_adapter::with_global_disk(|device| {
        let mut buf = vec![0u8; device.block_size() as usize];
        device.read_block(lba, &mut buf)?;
        Ok(buf)
    })
    .expect("read_raw_block failed")
}

fn write_raw_blocks(start_lba: u64, data: &[u8], block_size: usize) {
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

/// Writes `plaintext` blocks directly to disk for `blob_id`, applying at-rest
/// encryption when active in `cfg(test)` so `load_blob_data_if_available` reads
/// back the exact `plaintext`.
fn write_blob_blocks_plaintext(
    blob_id: &BlobId,
    start_lba: u64,
    plaintext: &[u8],
    block_size: usize,
) {
    assert_eq!(plaintext.len() % block_size, 0);
    let mut on_disk = plaintext.to_vec();
    if let Some(key) = at_rest::blob_at_rest_key(blob_id) {
        let mut off = 0usize;
        while off < on_disk.len() {
            at_rest::xor_block(
                &key,
                blob_id,
                off as u64,
                &mut on_disk[off..off + block_size],
            );
            off += block_size;
        }
    }
    write_raw_blocks(start_lba, &on_disk, block_size);
}

fn write_raw_v1_catalog(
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

fn write_v2_copy(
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

fn populate_files(count: u64) -> BTreeMap<BlobId, Vec<u8>> {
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

fn verify_untouched_files(files: &BTreeMap<BlobId, Vec<u8>>, skip: Option<BlobId>, model: &str) {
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

fn write_superblock_and_epoch(disk_size: u64, epoch_id: u64) {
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

fn verify_copy_is_valid_v2(start_lba: u64, expected_min_gen: u64) -> u64 {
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

// ─────────────────────────────────────────────────────────────────────────────
// Tests 1–5: A1, A2, A3, A4 crash matrices + double crash during recovery
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_a1_create_200_crash_matrix() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let files = populate_files(200);
    assert_store_accounting(HEAP_END_16_MIB, false);

    let initial_disk = dev.snapshot_storage();
    let new_id = test_blob_id(9_001);
    let new_data = make_payload(9_001, 1, 1);

    dev.clear_ordered_log();
    assert!(object_store::persist_blob_data_if_disk(new_id, &new_data, true).expect("create 201"));
    let ops = dev.take_ordered_log();

    run_crash_matrix(&dev, &initial_disk, &ops, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        verify_untouched_files(&files, None, model);
        match object_store::load_blob_data_if_available(&new_id).expect("load new") {
            None => {}
            Some(got) => assert_eq!(got, new_data, "{model}: new file corrupted"),
        }
    });

    teardown();
}

#[test]
fn test_a2_delete_200_crash_matrix() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let files = populate_files(200);
    let victim = test_blob_id(1);
    let victim_data = files[&victim].clone();

    let initial_disk = dev.snapshot_storage();
    dev.clear_ordered_log();
    assert!(object_store::free_blob_mapping(&victim)
        .expect("delete")
        .is_some());
    let ops = dev.take_ordered_log();

    run_crash_matrix(&dev, &initial_disk, &ops, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        verify_untouched_files(&files, Some(victim), model);
        match object_store::load_blob_data_if_available(&victim).expect("load victim") {
            None => {}
            Some(got) => assert_eq!(got, victim_data, "{model}: deleted file corrupted"),
        }
    });

    teardown();
}

#[test]
fn test_a3_grow_200_crash_matrix() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let files = populate_files(200);
    let target = test_blob_id(50);
    let old_data = files[&target].clone();
    let new_data = make_payload(50, 3, 2);

    let initial_disk = dev.snapshot_storage();
    dev.clear_ordered_log();
    assert!(object_store::persist_blob_data_if_disk(target, &new_data, true).expect("grow"));
    let ops = dev.take_ordered_log();

    run_crash_matrix(&dev, &initial_disk, &ops, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        verify_untouched_files(&files, Some(target), model);
        let got = object_store::load_blob_data_if_available(&target)
            .expect("load grown")
            .unwrap_or_else(|| panic!("{model}: grown file disappeared"));
        assert!(
            got == old_data || got == new_data,
            "{model}: grown file has neither old nor new content"
        );
    });

    teardown();
}

#[test]
fn test_a4_delete_40_one_block() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let files = populate_files(40);
    let victim = test_blob_id(1);
    let victim_data = files[&victim].clone();

    let initial_disk = dev.snapshot_storage();
    dev.clear_ordered_log();
    assert!(object_store::free_blob_mapping(&victim)
        .expect("delete 1 of 40")
        .is_some());
    let ops = dev.take_ordered_log();

    run_crash_matrix(&dev, &initial_disk, &ops, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        verify_untouched_files(&files, Some(victim), model);
        match object_store::load_blob_data_if_available(&victim).expect("load victim") {
            None => {}
            Some(got) => assert_eq!(got, victim_data, "{model}: victim corrupted"),
        }
    });

    teardown();
}

#[test]
fn test_a1_double_crash() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let files = populate_files(80);
    let id1 = test_blob_id(9_101);
    let data1 = make_payload(9_101, 1, 1);
    let id2 = test_blob_id(9_102);
    let data2 = make_payload(9_102, 1, 1);

    let initial_disk = dev.snapshot_storage();
    dev.clear_ordered_log();
    assert!(object_store::persist_blob_data_if_disk(id1, &data1, true).expect("create 1"));
    let ops1 = dev.take_ordered_log();

    // First crash at every prefix of op 1 (including mid-catalog-write leaving one
    // copy damaged), then boot and start a second write, crashing at every prefix
    // of that post-recovery write (double crash).
    let mut cur1 = initial_disk.clone();
    for k1 in 0..=ops1.len() {
        dev.restore_storage(&cur1);
        simulate_reboot();
        let had_id1 = object_store::lookup_mapping(&id1)
            .expect("lookup id1 after crash 1")
            .is_some();

        let after_boot1 = dev.snapshot_storage();
        dev.clear_ordered_log();
        assert!(object_store::persist_blob_data_if_disk(id2, &data2, true).expect("create 2"));
        let ops2 = dev.take_ordered_log();

        // Replay second crash (Model 1 + Model 2 on catalog writes) after first crash.
        let mut cur2 = after_boot1;
        for k2 in 0..=ops2.len() {
            dev.restore_storage(&cur2);
            simulate_reboot();
            assert_store_accounting(HEAP_END_16_MIB, true);
            verify_untouched_files(&files, None, "double-crash");
            match object_store::load_blob_data_if_available(&id1).expect("load id1") {
                Some(got) => {
                    assert!(had_id1, "id1 appeared without having survived crash 1");
                    assert_eq!(got, data1);
                }
                None => assert!(!had_id1, "id1 lost during crash 2"),
            }
            match object_store::load_blob_data_if_available(&id2).expect("load id2") {
                Some(got) => assert_eq!(got, data2),
                None => {}
            }
            if k2 < ops2.len() {
                if let OrderedOp::Write(lba, ref data) = ops2[k2] {
                    apply_write(&mut cur2, lba, data, BS_4K_USIZE);
                }
            }
        }

        if k1 < ops1.len() {
            if let OrderedOp::Write(lba, ref data) = ops1[k1] {
                apply_write(&mut cur1, lba, data, BS_4K_USIZE);
            }
        }
    }

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests 6–10: B1, B2, B3, B4, B5
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_b1_grow_concurrent_catalog() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let files = populate_files(10);
    let target = test_blob_id(3);
    let old_data = files[&target].clone();
    let new_data = make_payload(3, 2, 2);

    let initial_disk = dev.snapshot_storage();
    let fired = Arc::new(AtomicBool::new(false));
    let fired_clone = Arc::clone(&fired);
    dev.set_interleave_hook(move |op| {
        if let OrderedOp::Write(lba, _) = op {
            if lba >= 2048 && !fired_clone.swap(true, Ordering::AcqRel) {
                // Concurrent CPU persists catalog while grow is mid-write (only block 1 written).
                assert!(object_store::persist_catalog_to_global_disk()
                    .expect("concurrent persist failed"));
            }
        }
    });

    dev.clear_ordered_log();
    assert!(object_store::persist_blob_data_if_disk(target, &new_data, true).expect("grow"));
    dev.clear_interleave_hook();
    assert!(fired.load(Ordering::Acquire), "interleave hook never fired");
    let ops = dev.take_ordered_log();

    run_crash_matrix(&dev, &initial_disk, &ops, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        verify_untouched_files(&files, Some(target), model);
        let got = object_store::load_blob_data_if_available(&target)
            .expect("load target")
            .unwrap_or_else(|| panic!("{model}: target vanished"));
        assert!(
            got == old_data || got == new_data,
            "{model}: B1 published partial/undefined grow"
        );
    });

    teardown();
}

#[test]
fn test_b2_create_concurrent_catalog() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let files = populate_files(10);
    let new_id = test_blob_id(9_200);
    let new_data = make_payload(9_200, 2, 1);

    let initial_disk = dev.snapshot_storage();
    let fired = Arc::new(AtomicBool::new(false));
    let fired_clone = Arc::clone(&fired);
    dev.set_interleave_hook(move |op| {
        if let OrderedOp::Write(lba, _) = op {
            if lba >= 2048 && !fired_clone.swap(true, Ordering::AcqRel) {
                assert!(object_store::persist_catalog_to_global_disk()
                    .expect("concurrent persist failed"));
            }
        }
    });

    dev.clear_ordered_log();
    assert!(object_store::persist_blob_data_if_disk(new_id, &new_data, true).expect("create"));
    dev.clear_interleave_hook();
    assert!(fired.load(Ordering::Acquire), "interleave hook never fired");
    let ops = dev.take_ordered_log();

    run_crash_matrix(&dev, &initial_disk, &ops, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        verify_untouched_files(&files, None, model);
        match object_store::load_blob_data_if_available(&new_id).expect("load new") {
            None => {}
            Some(got) => assert_eq!(got, new_data, "{model}: B2 listed incomplete new file"),
        }
    });

    teardown();
}

#[test]
fn test_b3_grow_no_concurrence() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let files = populate_files(5);
    let target = test_blob_id(2);
    let old_data = files[&target].clone();
    let new_data = make_payload(2, 2, 2);

    for sync in [false, true] {
        let initial_disk = dev.snapshot_storage();
        dev.clear_ordered_log();
        assert!(object_store::persist_blob_data_if_disk(target, &new_data, sync).expect("grow"));
        let ops = dev.take_ordered_log();

        run_crash_matrix(&dev, &initial_disk, &ops, BS_4K_USIZE, |model| {
            assert_store_accounting(HEAP_END_16_MIB, true);
            verify_untouched_files(&files, Some(target), model);
            let got = object_store::load_blob_data_if_available(&target)
                .expect("load target")
                .expect("target missing");
            assert!(
                got == old_data || got == new_data,
                "{model} (sync={sync}): B3 data not flushed before catalog"
            );
        });

        // Restore pre-grow state before second iteration.
        dev.restore_storage(&initial_disk);
        simulate_reboot();
    }

    teardown();
}

#[test]
fn test_b4_epoch_commit_reuse() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let id1 = test_blob_id(401);
    let old1 = make_payload(401, 1, 1);
    assert!(object_store::persist_blob_data_if_disk(id1, &old1, true).expect("seed id1"));
    commit_current_epoch().expect("initial commit");

    let initial_disk = dev.snapshot_storage();
    let new1 = make_payload(401, 2, 2);
    let id2 = test_blob_id(402);
    let data2 = make_payload(402, 1, 1);

    // Stage both files dirty in BLOB_CACHE so flush_dirty_blobs writes id1 (growing)
    // and id2 (new) before a single catalog write.
    BLOB_CACHE.insert(id1, new1.clone()).expect("cache id1");
    BLOB_CACHE.mark_dirty(&id1).expect("dirty id1");
    BLOB_CACHE.insert(id2, data2.clone()).expect("cache id2");
    BLOB_CACHE.mark_dirty(&id2).expect("dirty id2");

    dev.clear_ordered_log();
    commit_current_epoch().expect("epoch commit b4");
    let ops = dev.take_ordered_log();

    run_crash_matrix(&dev, &initial_disk, &ops, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        let got1 = object_store::load_blob_data_if_available(&id1)
            .expect("load id1")
            .unwrap_or_else(|| panic!("{model}: id1 missing"));
        assert!(
            got1 == old1 || got1 == new1,
            "{model}: B4 id1 old blocks overwritten before catalog durable"
        );
        if let Some(got2) = object_store::load_blob_data_if_available(&id2).expect("load id2") {
            assert_eq!(got2, data2, "{model}: B4 id2 content corrupted");
        }
    });

    teardown();
}

#[test]
fn test_b5_reuse_before_catalog() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let id_a = test_blob_id(501);
    let data_a = make_payload(501, 2, 1);
    assert!(object_store::persist_blob_data_if_disk(id_a, &data_a, true).expect("write A"));
    let old_a_lba = object_store::lookup_mapping(&id_a)
        .expect("lookup A")
        .expect("A present")
        .base_lba;

    let initial_disk = dev.snapshot_storage();
    let id_b = test_blob_id(502);
    let data_b = make_payload(502, 2, 1);

    dev.clear_ordered_log();
    // Delete A in RAM only (catalog not yet written), then immediately write B.
    assert!(OBJECT_STORE.free_lba(&id_a).expect("free_lba A").is_some());
    assert!(object_store::persist_blob_data_if_disk(id_b, &data_b, true).expect("write B"));
    let b_lba = object_store::lookup_mapping(&id_b)
        .expect("lookup B")
        .expect("B present")
        .base_lba;
    assert_ne!(
        b_lba, old_a_lba,
        "B must not reuse A's blocks before catalog without A is durable"
    );
    let ops = dev.take_ordered_log();

    run_crash_matrix(&dev, &initial_disk, &ops, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        match object_store::load_blob_data_if_available(&id_a).expect("load A") {
            Some(got) => assert_eq!(got, data_a, "{model}: B5 A's blocks clobbered"),
            None => {}
        }
        match object_store::load_blob_data_if_available(&id_b).expect("load B") {
            Some(got) => assert_eq!(got, data_b, "{model}: B5 B corrupted"),
            None => {}
        }
    });

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests 11–13: v1 conversion, v1 conversion with pending zeros, virgin disk
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_v1_conversion_crash_matrix() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    write_superblock_and_epoch(DISK_SIZE_16_MIB, 3);

    // Build a legacy v1 disk with 10 files (Copy B stays all zero).
    let mut mappings = Vec::new();
    let mut expected = BTreeMap::new();
    let mut lba = 2048u64;
    for i in 0..10u64 {
        let id = test_blob_id(1100 + i);
        let data = make_payload(1100 + i, 1, 1);
        write_blob_blocks_plaintext(&id, lba, &data, BS_4K_USIZE);
        mappings.push((
            id,
            PersistedBlobMapping { checksum: 0,
                base_lba: lba,
                allocated_blocks: 1,
                size_bytes: BS_4K_USIZE as u64,
                block_size: BS_4K,
            },
        ));
        expected.insert(id, data);
        lba += 1;
    }
    write_raw_v1_catalog(&mappings, &[], lba, BS_4K_USIZE);
    let initial_disk = dev.snapshot_storage();

    // Mount legacy v1 disk.
    simulate_reboot();
    assert_eq!(current_epoch(), 3);
    assert_store_accounting(HEAP_END_16_MIB, true);
    let (_, _, _, copy_a_outdated) = object_store::test_catalog_state();
    assert!(copy_a_outdated, "legacy v1 boot must set copy_a_outdated=true");

    // First write triggers v1 -> v2 conversion (B, flush, A, flush).
    let new_id = test_blob_id(1199);
    let new_data = make_payload(1199, 1, 1);
    dev.clear_ordered_log();
    assert!(object_store::persist_blob_data_if_disk(new_id, &new_data, false).expect("convert"));
    let ops = dev.take_ordered_log();

    // After conversion, both Copy B and Copy A must be valid v2 copies.
    let gen_b = verify_copy_is_valid_v2(COPY_B_LBA_NORMAL, 1);
    let gen_a = verify_copy_is_valid_v2(COPY_A_LBA, 2);
    assert!(gen_a > gen_b);
    let (_, _, _, copy_a_outdated_after) = object_store::test_catalog_state();
    assert!(!copy_a_outdated_after);

    run_crash_matrix(&dev, &initial_disk, &ops, BS_4K_USIZE, |model| {
        assert_eq!(current_epoch(), 3, "{model}: epoch lost during v1 conversion");
        assert_store_accounting(HEAP_END_16_MIB, true);
        verify_untouched_files(&expected, None, model);
        match object_store::load_blob_data_if_available(&new_id).expect("load new") {
            None => {}
            Some(got) => assert_eq!(got, new_data, "{model}: converted new file corrupted"),
        }
    });

    teardown();
}

#[test]
fn test_v1_conversion_pending_zeros() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);

    // Part A: Legacy v1 disk WITH a zero-pending marker in slot C (resumed at boot).
    let keep_id = test_blob_id(1201);
    let keep_data = make_payload(1201, 1, 1);
    write_blob_blocks_plaintext(&keep_id, 2048, &keep_data, BS_4K_USIZE);
    write_raw_blocks(SLOT_C_LBA_16_MIB, &vec![0xBBu8; BS_4K_USIZE], BS_4K_USIZE);

    let marker_id = zero_pending_marker_for_lba(SLOT_C_LBA_16_MIB);
    write_raw_v1_catalog(
        &[
            (
                keep_id,
                PersistedBlobMapping { checksum: 0,
                    base_lba: 2048,
                    allocated_blocks: 1,
                    size_bytes: BS_4K_USIZE as u64,
                    block_size: BS_4K,
                },
            ),
            (
                marker_id,
                PersistedBlobMapping { checksum: 0,
                    base_lba: SLOT_C_LBA_16_MIB,
                    allocated_blocks: 1,
                    size_bytes: 0,
                    block_size: BS_4K,
                },
            ),
        ],
        &[(2049, HEAP_END_16_MIB - 2049)],
        BLOCKS_16_MIB_4K as u64,
        BS_4K_USIZE,
    );
    let disk_with_marker = dev.snapshot_storage();

    dev.clear_ordered_log();
    simulate_reboot();
    let boot_ops = dev.take_ordered_log();
    assert!(read_raw_block(SLOT_C_LBA_16_MIB).iter().all(|&b| b == 0));
    verify_copy_is_valid_v2(COPY_B_LBA_NORMAL, 1);
    verify_copy_is_valid_v2(COPY_A_LBA, 2);

    run_crash_matrix(&dev, &disk_with_marker, &boot_ops, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        let got = object_store::load_blob_data_if_available(&keep_id)
            .expect("load keep")
            .unwrap_or_else(|| panic!("{model}: keep_id lost during boot resume"));
        assert_eq!(got, keep_data);
        assert!(
            read_raw_block(SLOT_C_LBA_16_MIB).iter().all(|&b| b == 0),
            "{model}: slot C must be zeroed after boot_recovery_sequence"
        );
    });

    // Part B: Legacy v1 disk with a reserved-zone file, relocated during conversion.
    // No zero may be written to slot C before Copy A is written & flushed.
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    let legacy_id = test_blob_id(1202);
    let legacy_old = make_payload(1202, 1, 1);
    let legacy_new = make_payload(1202, 1, 2);
    write_blob_blocks_plaintext(&legacy_id, SLOT_C_LBA_16_MIB, &legacy_old, BS_4K_USIZE);
    write_raw_v1_catalog(
        &[(
            legacy_id,
            PersistedBlobMapping { checksum: 0,
                base_lba: SLOT_C_LBA_16_MIB,
                allocated_blocks: 1,
                size_bytes: BS_4K_USIZE as u64,
                block_size: BS_4K,
            },
        )],
        &[(2048, HEAP_END_16_MIB - 2048)],
        BLOCKS_16_MIB_4K as u64,
        BS_4K_USIZE,
    );
    let disk_part_b = dev.snapshot_storage();

    simulate_reboot();
    dev.clear_ordered_log();
    assert!(object_store::persist_blob_data_if_disk(legacy_id, &legacy_new, false).expect("reloc"));
    let reloc_ops = dev.take_ordered_log();

    let copy_a_write_pos = reloc_ops
        .iter()
        .position(|op| matches!(op, OrderedOp::Write(lba, _) if *lba == COPY_A_LBA))
        .expect("Copy A write missing");
    let first_zero_pos = reloc_ops
        .iter()
        .position(|op| matches!(op, OrderedOp::Write(lba, _) if *lba == SLOT_C_LBA_16_MIB))
        .expect("zero-fill write missing");
    assert!(
        first_zero_pos > copy_a_write_pos,
        "reserved zero-fill ({first_zero_pos}) happened before Copy A conversion ({copy_a_write_pos})"
    );

    run_crash_matrix(&dev, &disk_part_b, &reloc_ops, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        let got = object_store::load_blob_data_if_available(&legacy_id)
            .expect("load legacy")
            .unwrap_or_else(|| panic!("{model}: legacy file lost"));
        assert!(got == legacy_old || got == legacy_new);
    });

    teardown();
}

#[test]
fn test_virgin_first_write_crash() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    let initial_disk = dev.snapshot_storage();
    boot_recovery_sequence().expect("virgin boot");

    let id = test_blob_id(1301);
    let data = make_payload(1301, 1, 1);

    dev.clear_ordered_log();
    assert!(object_store::persist_blob_data_if_disk(id, &data, false).expect("first write"));
    let ops = dev.take_ordered_log();

    run_crash_matrix(&dev, &initial_disk, &ops, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        match object_store::load_blob_data_if_available(&id).expect("load first") {
            None => {}
            Some(got) => assert_eq!(got, data, "{model}: first file corrupted"),
        }
    });

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests 14–19: Copy selection & refusal matrix
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_copy_selection_a_newer() {
    let _dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    let id_a = test_blob_id(1401);
    let id_b = test_blob_id(1402);
    let data_a = make_payload(1401, 1, 1);
    let data_b = make_payload(1402, 1, 1);
    write_blob_blocks_plaintext(&id_a, 2048, &data_a, BS_4K_USIZE);
    write_blob_blocks_plaintext(&id_b, 2049, &data_b, BS_4K_USIZE);

    let map_a = PersistedBlobMapping { checksum: 0,
        base_lba: 2048,
        allocated_blocks: 1,
        size_bytes: BS_4K_USIZE as u64,
        block_size: BS_4K,
    };
    let map_b = PersistedBlobMapping { checksum: 0,
        base_lba: 2049,
        allocated_blocks: 1,
        size_bytes: BS_4K_USIZE as u64,
        block_size: BS_4K,
    };

    write_v2_copy(COPY_A_LBA, COPY_BLOCKS_NORMAL, &[(id_a, map_a)], &[], 2049, 5, BS_4K_USIZE);
    write_v2_copy(
        COPY_B_LBA_NORMAL,
        COPY_BLOCKS_NORMAL,
        &[(id_b, map_b)],
        &[(2048, 1)],
        2050,
        4,
        BS_4K_USIZE,
    );

    simulate_reboot();
    assert_eq!(
        object_store::load_blob_data_if_available(&id_a).expect("load a"),
        Some(data_a)
    );
    assert_eq!(
        object_store::lookup_mapping(&id_b).expect("lookup b"),
        None
    );
    let (durable, _, next_gen, copy_a_outdated) = object_store::test_catalog_state();
    assert_eq!(durable, Some((true, 5)));
    assert_eq!(next_gen, 6);
    assert!(!copy_a_outdated);
    assert_store_accounting(HEAP_END_16_MIB, true);

    teardown();
}

#[test]
fn test_copy_selection_b_newer() {
    let _dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    let id_a = test_blob_id(1501);
    let id_b = test_blob_id(1502);
    let data_a = make_payload(1501, 1, 1);
    let data_b = make_payload(1502, 1, 1);
    write_blob_blocks_plaintext(&id_a, 2048, &data_a, BS_4K_USIZE);
    write_blob_blocks_plaintext(&id_b, 2049, &data_b, BS_4K_USIZE);

    let map_a = PersistedBlobMapping { checksum: 0,
        base_lba: 2048,
        allocated_blocks: 1,
        size_bytes: BS_4K_USIZE as u64,
        block_size: BS_4K,
    };
    let map_b = PersistedBlobMapping { checksum: 0,
        base_lba: 2049,
        allocated_blocks: 1,
        size_bytes: BS_4K_USIZE as u64,
        block_size: BS_4K,
    };

    write_v2_copy(COPY_A_LBA, COPY_BLOCKS_NORMAL, &[(id_a, map_a)], &[], 2049, 4, BS_4K_USIZE);
    write_v2_copy(
        COPY_B_LBA_NORMAL,
        COPY_BLOCKS_NORMAL,
        &[(id_b, map_b)],
        &[(2048, 1)],
        2050,
        5,
        BS_4K_USIZE,
    );

    simulate_reboot();
    assert_eq!(
        object_store::load_blob_data_if_available(&id_b).expect("load b"),
        Some(data_b)
    );
    assert_eq!(
        object_store::lookup_mapping(&id_a).expect("lookup a"),
        None
    );
    let (durable, _, next_gen, copy_a_outdated) = object_store::test_catalog_state();
    assert_eq!(durable, Some((false, 5)));
    assert_eq!(next_gen, 6);
    assert!(!copy_a_outdated);
    assert_store_accounting(HEAP_END_16_MIB, true);

    teardown();
}

#[test]
fn test_copy_newest_damaged() {
    let _dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    let id_a = test_blob_id(1601);
    let id_b = test_blob_id(1602);
    let data_a = make_payload(1601, 1, 1);
    let data_b = make_payload(1602, 1, 1);
    write_blob_blocks_plaintext(&id_a, 2048, &data_a, BS_4K_USIZE);
    write_blob_blocks_plaintext(&id_b, 2049, &data_b, BS_4K_USIZE);

    let map_a = PersistedBlobMapping { checksum: 0,
        base_lba: 2048,
        allocated_blocks: 1,
        size_bytes: BS_4K_USIZE as u64,
        block_size: BS_4K,
    };
    let map_b = PersistedBlobMapping { checksum: 0,
        base_lba: 2049,
        allocated_blocks: 1,
        size_bytes: BS_4K_USIZE as u64,
        block_size: BS_4K,
    };

    // Case 1: B is newer (gen 5) but checksum-damaged -> fall back to A (gen 4).
    write_v2_copy(COPY_A_LBA, COPY_BLOCKS_NORMAL, &[(id_a, map_a)], &[], 2049, 4, BS_4K_USIZE);
    write_v2_copy(
        COPY_B_LBA_NORMAL,
        COPY_BLOCKS_NORMAL,
        &[(id_b, map_b)],
        &[(2048, 1)],
        2050,
        5,
        BS_4K_USIZE,
    );
    let mut bad_b = read_raw_block(COPY_B_LBA_NORMAL);
    bad_b[40] ^= 0xFF;
    write_raw_blocks(COPY_B_LBA_NORMAL, &bad_b, BS_4K_USIZE);

    simulate_reboot();
    assert_eq!(
        object_store::load_blob_data_if_available(&id_a).expect("load a"),
        Some(data_a.clone())
    );
    assert_eq!(object_store::test_catalog_state().0, Some((true, 4)));

    // Case 2: A is newer (gen 5) but payload-damaged -> fall back to B (gen 4).
    write_v2_copy(COPY_A_LBA, COPY_BLOCKS_NORMAL, &[(id_a, map_a)], &[], 2049, 5, BS_4K_USIZE);
    write_v2_copy(
        COPY_B_LBA_NORMAL,
        COPY_BLOCKS_NORMAL,
        &[(id_b, map_b)],
        &[(2048, 1)],
        2050,
        4,
        BS_4K_USIZE,
    );
    let mut bad_a = read_raw_block(COPY_A_LBA);
    bad_a[80] ^= 0x01;
    write_raw_blocks(COPY_A_LBA, &bad_a, BS_4K_USIZE);

    simulate_reboot();
    assert_eq!(
        object_store::load_blob_data_if_available(&id_b).expect("load b"),
        Some(data_b)
    );
    assert_eq!(object_store::test_catalog_state().0, Some((false, 4)));

    teardown();
}

#[test]
fn test_copy_both_damaged_refuse() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let id = test_blob_id(1701);
    assert!(object_store::persist_blob_data_if_disk(id, &make_payload(1701, 1, 1), true)
        .expect("persist"));

    for lba in [COPY_A_LBA, COPY_B_LBA_NORMAL] {
        let mut blk = read_raw_block(lba);
        blk[45] ^= 0x55;
        write_raw_blocks(lba, &blk, BS_4K_USIZE);
    }

    let before = dev.snapshot_storage();
    dev.clear_ordered_log();
    reset_ram_state();
    assert_eq!(boot_recovery_sequence(), Err(ExofsError::ChecksumMismatch));
    assert_eq!(dev.snapshot_storage(), before);
    assert!(dev.take_ordered_log().is_empty());

    teardown();
}

#[test]
fn test_copy_unknown_version_refuse() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let id = test_blob_id(1801);
    assert!(object_store::persist_blob_data_if_disk(id, &make_payload(1801, 1, 1), true)
        .expect("persist"));

    let good_disk = dev.snapshot_storage();

    // Sub-case 1: Copy A valid v2, Copy B has EXOI magic + version 3 -> refused.
    let mut hdr_b = read_raw_block(COPY_B_LBA_NORMAL);
    hdr_b[4..6].copy_from_slice(&3u16.to_le_bytes());
    write_raw_blocks(COPY_B_LBA_NORMAL, &hdr_b, BS_4K_USIZE);
    let snap = dev.snapshot_storage();
    dev.clear_ordered_log();
    reset_ram_state();
    assert_eq!(
        boot_recovery_sequence(),
        Err(ExofsError::IncompatibleVersion)
    );
    assert_eq!(dev.snapshot_storage(), snap);
    assert!(dev.take_ordered_log().is_empty());

    // Sub-case 2: Copy A valid v2, Copy B has EXOI magic + version 1 -> refused.
    dev.restore_storage(&good_disk);
    let mut hdr_b1 = read_raw_block(COPY_B_LBA_NORMAL);
    hdr_b1[4..6].copy_from_slice(&1u16.to_le_bytes());
    write_raw_blocks(COPY_B_LBA_NORMAL, &hdr_b1, BS_4K_USIZE);
    reset_ram_state();
    assert_eq!(
        boot_recovery_sequence(),
        Err(ExofsError::IncompatibleVersion)
    );

    // Sub-case 3: Copy B valid v2, Copy A has EXOI magic + version 99 -> refused.
    dev.restore_storage(&good_disk);
    let mut hdr_a = read_raw_block(COPY_A_LBA);
    hdr_a[4..6].copy_from_slice(&99u16.to_le_bytes());
    write_raw_blocks(COPY_A_LBA, &hdr_a, BS_4K_USIZE);
    reset_ram_state();
    assert_eq!(
        boot_recovery_sequence(),
        Err(ExofsError::IncompatibleVersion)
    );

    // Sub-case 4 (§10.3): Copy B has non-EXOI garbage + version bytes 99 -> NOT unknown version;
    // Copy A valid v2 still mounts cleanly!
    dev.restore_storage(&good_disk);
    let mut garbage_b = vec![0xDEu8; BS_4K_USIZE];
    garbage_b[4..6].copy_from_slice(&99u16.to_le_bytes());
    write_raw_blocks(COPY_B_LBA_NORMAL, &garbage_b, BS_4K_USIZE);
    simulate_reboot();
    assert!(object_store::lookup_mapping(&id).expect("lookup").is_some());

    teardown();
}

#[test]
fn test_copy_read_error_refuse() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let id = test_blob_id(1901);
    assert!(object_store::persist_blob_data_if_disk(id, &make_payload(1901, 1, 1), true)
        .expect("persist"));
    let before = dev.snapshot_storage();

    // Fail read on Copy A only.
    dev.inject_failure(COPY_A_LBA, 1, FailMode::FailRead);
    dev.clear_ordered_log();
    reset_ram_state();
    assert_eq!(boot_recovery_sequence(), Err(ExofsError::IoError));
    assert_eq!(dev.snapshot_storage(), before);
    assert!(dev.take_ordered_log().is_empty());
    dev.clear_failures();

    // Fail read on Copy B only.
    dev.inject_failure(COPY_B_LBA_NORMAL, 1, FailMode::FailRead);
    dev.clear_ordered_log();
    reset_ram_state();
    assert_eq!(boot_recovery_sequence(), Err(ExofsError::IoError));
    assert_eq!(dev.snapshot_storage(), before);
    assert!(dev.take_ordered_log().is_empty());
    dev.clear_failures();

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests 20–21: Write / flush failures & retry preserves durable copy
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_write_failure_retry_preserves() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");

    let id1 = test_blob_id(2001);
    let data1 = make_payload(2001, 1, 1);
    assert!(object_store::persist_blob_data_if_disk(id1, &data1, true).expect("seed"));
    // After virgin conversion, durable is Copy A (gen 2), so next write targets Copy B.
    assert_eq!(object_store::test_catalog_state().0, Some((true, 2)));
    let copy_a_before = read_raw_block(COPY_A_LBA);

    // Inject write failure on Copy B.
    dev.inject_failure(COPY_B_LBA_NORMAL, COPY_BLOCKS_NORMAL, FailMode::FailWrite);
    let id2 = test_blob_id(2002);
    let data2 = make_payload(2002, 1, 1);
    assert_eq!(
        object_store::persist_blob_data_if_disk(id2, &data2, true),
        Err(ExofsError::IoError)
    );
    // Copy A must remain untouched and durable.
    assert_eq!(read_raw_block(COPY_A_LBA), copy_a_before);
    assert_eq!(object_store::test_catalog_state().0, Some((true, 2)));

    // Clear failure and retry catalog persist: must target Copy B again (never Copy A),
    // and replay the 3-model crash matrix on the retry.
    dev.clear_failures();
    let before_retry = dev.snapshot_storage();
    dev.clear_ordered_log();
    assert!(object_store::persist_catalog_to_global_disk().expect("retry persist"));
    let retry_ops = dev.take_ordered_log();

    assert!(
        !retry_ops
            .iter()
            .any(|op| matches!(op, OrderedOp::Write(lba, _) if *lba >= COPY_A_LBA && *lba < COPY_B_LBA_NORMAL)),
        "retry must not touch durable Copy A"
    );
    assert_eq!(read_raw_block(COPY_A_LBA), copy_a_before);

    run_crash_matrix(&dev, &before_retry, &retry_ops, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        assert_eq!(
            object_store::load_blob_data_if_available(&id1).expect("load id1"),
            Some(data1.clone()),
            "{model}: durable file 1 damaged during retry"
        );
        match object_store::load_blob_data_if_available(&id2).expect("load id2") {
            None => {}
            Some(got) => assert_eq!(got, data2, "{model}: retried file 2 corrupted"),
        }
    });

    teardown();
}

#[test]
fn test_flush_failure_retry_preserves() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");

    let id1 = test_blob_id(2101);
    let data1 = make_payload(2101, 1, 1);
    assert!(object_store::persist_blob_data_if_disk(id1, &data1, true).expect("seed"));
    assert_eq!(object_store::test_catalog_state().0, Some((true, 2)));
    let copy_a_before = read_raw_block(COPY_A_LBA);

    // Sub-case 1: Initial flush fails -> NO catalog copy written at all.
    let id2 = test_blob_id(2102);
    let data2 = make_payload(2102, 1, 1);
    assert!(object_store::persist_blob_data_if_disk_options(id2, &data2, false, false)
        .expect("write data2"));
    dev.set_fail_flush(true);
    dev.clear_ordered_log();
    assert_eq!(
        object_store::persist_catalog_to_global_disk(),
        Err(ExofsError::NvmeFlushFailed)
    );
    assert!(
        dev.take_ordered_log().is_empty(),
        "initial flush failure must write zero catalog blocks"
    );
    assert_eq!(read_raw_block(COPY_A_LBA), copy_a_before);

    // Clear flush failure and retry + replay 3-model crash matrix.
    dev.set_fail_flush(false);
    let before_retry1 = dev.snapshot_storage();
    dev.clear_ordered_log();
    assert!(object_store::persist_catalog_to_global_disk().expect("retry 1"));
    let ops1 = dev.take_ordered_log();
    run_crash_matrix(&dev, &before_retry1, &ops1, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        assert_eq!(
            object_store::load_blob_data_if_available(&id1).expect("load id1"),
            Some(data1.clone()),
            "{model}: id1 lost on initial-flush retry"
        );
        match object_store::load_blob_data_if_available(&id2).expect("load id2") {
            None => {}
            Some(got) => assert_eq!(got, data2, "{model}: id2 corrupted"),
        }
    });

    // Sub-case 2: Final flush fails (after writing Copy A; durable is now Copy B).
    dev.restore_storage(&before_retry1);
    simulate_reboot();
    // Persist id2 cleanly so durable becomes Copy B (gen 3).
    assert!(object_store::persist_blob_data_if_disk(id2, &data2, true).expect("persist id2"));
    assert_eq!(object_store::test_catalog_state().0, Some((false, 3)));
    let copy_b_before = read_raw_block(COPY_B_LBA_NORMAL);

    let id3 = test_blob_id(2103);
    let data3 = make_payload(2103, 1, 1);
    assert!(object_store::persist_blob_data_if_disk_options(id3, &data3, false, false)
        .expect("write data3"));
    // Crash budget = 2: allows initial Flush (0) + Copy A block write (1), fails final Flush (2).
    dev.set_crash_after(2);
    assert_eq!(
        object_store::persist_catalog_to_global_disk(),
        Err(ExofsError::NvmeFlushFailed)
    );
    dev.clear_crash();
    // Durable must STILL be Copy B, and Copy B on disk must be untouched.
    assert_eq!(object_store::test_catalog_state().0, Some((false, 3)));
    assert_eq!(read_raw_block(COPY_B_LBA_NORMAL), copy_b_before);

    // Retry must write Copy A again (never Copy B) and pass 3-model crash matrix.
    let before_retry2 = dev.snapshot_storage();
    dev.clear_ordered_log();
    assert!(object_store::persist_catalog_to_global_disk().expect("retry 2"));
    let ops2 = dev.take_ordered_log();
    assert!(
        !ops2
            .iter()
            .any(|op| matches!(op, OrderedOp::Write(lba, _) if *lba >= COPY_B_LBA_NORMAL && *lba < COPY_B_LBA_NORMAL + COPY_BLOCKS_NORMAL)),
        "retry after final-flush failure must not overwrite durable Copy B"
    );

    run_crash_matrix(&dev, &before_retry2, &ops2, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        assert_eq!(
            object_store::load_blob_data_if_available(&id1).expect("load id1"),
            Some(data1.clone()),
            "{model}: id1 lost"
        );
        assert_eq!(
            object_store::load_blob_data_if_available(&id2).expect("load id2"),
            Some(data2.clone()),
            "{model}: id2 lost"
        );
        match object_store::load_blob_data_if_available(&id3).expect("load id3") {
            None => {}
            Some(got) => assert_eq!(got, data3, "{model}: id3 corrupted"),
        }
    });

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests 22–25: Nearly full, write failure abort, publish table, delete during write
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_nearly_full_deferred_release() {
    // 2 MiB small volume: heap_end = 510, data_start = 192 -> exactly 318 data blocks.
    let _dev = setup_disk(BS_4K, BLOCKS_2_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");

    // Fill 300 blocks with a base file and 18 blocks with a sacrificial file -> 318/318 full.
    let base_id = test_blob_id(2201);
    let base_data = make_payload(2201, 300, 1);
    assert!(object_store::persist_blob_data_if_disk(base_id, &base_data, true).expect("base"));

    let mut cur_id = test_blob_id(2202);
    let mut cur_data = make_payload(2202, 18, 1);
    assert!(object_store::persist_blob_data_if_disk(cur_id, &cur_data, true).expect("fill rest"));
    assert_store_accounting(HEAP_END_2_MIB, false);

    // 10 cycles: delete in RAM (deferred_free only, no catalog persist!), then write
    // a new 18-block file -> must trigger deferred flush & reclaim instead of NoSpace.
    for cycle in 0..10u64 {
        assert!(OBJECT_STORE.free_lba(&cur_id).expect("free_lba").is_some());
        let next_id = test_blob_id(2210 + cycle);
        let next_data = make_payload(2210 + cycle, 18, (cycle as u8) + 2);
        assert!(
            object_store::persist_blob_data_if_disk(next_id, &next_data, false)
                .expect("write must reclaim deferred blocks instead of NoSpace")
        );
        assert_store_accounting(HEAP_END_2_MIB, false);
        cur_id = next_id;
        cur_data = next_data;
    }

    assert!(object_store::persist_catalog_to_global_disk().expect("final sync"));
    simulate_reboot();
    assert_store_accounting(HEAP_END_2_MIB, true);
    assert_eq!(
        object_store::load_blob_data_if_available(&base_id).expect("load base"),
        Some(base_data)
    );
    assert_eq!(
        object_store::load_blob_data_if_available(&cur_id).expect("load last"),
        Some(cur_data)
    );

    teardown();
}

#[test]
fn test_write_data_failure_abort() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");

    // Case 1: NewBlocks write failure leaves old mapping intact and returns new blocks.
    let id_x = test_blob_id(2301);
    let old_x = make_payload(2301, 1, 1);
    assert!(object_store::persist_blob_data_if_disk(id_x, &old_x, true).expect("seed X"));
    let map_x_before = object_store::lookup_mapping(&id_x).expect("lookup").expect("present");
    let next_expected_lba = map_x_before.base_lba + 1;

    dev.inject_failure(next_expected_lba, 2, FailMode::FailWrite);
    let big_x = make_payload(2301, 2, 2);
    assert_eq!(
        object_store::persist_blob_data_if_disk(id_x, &big_x, true),
        Err(ExofsError::IoError)
    );
    dev.clear_failures();

    assert_eq!(
        object_store::lookup_mapping(&id_x).expect("lookup after fail"),
        Some(map_x_before)
    );
    assert_eq!(
        object_store::load_blob_data_if_available(&id_x).expect("load after fail"),
        Some(old_x)
    );
    let snap = OBJECT_STORE.test_accounting_snapshot();
    assert!(snap.active_writes.is_empty());
    assert_store_accounting(HEAP_END_16_MIB, false);

    // Case 2: a failure in the middle of a rewrite of the same size, or of a shorter
    // one, leaves the previous content readable, bit for bit.
    let id_y = test_blob_id(2302);
    let old_y = make_payload(2302, 2, 1);
    assert!(object_store::persist_blob_data_if_disk(id_y, &old_y, true).expect("seed Y"));
    let map_y = object_store::lookup_mapping(&id_y).expect("lookup Y").expect("present");
    for new_y in [make_payload(2302, 2, 2), vec![0x77u8; BS_4K_USIZE + 100]] {
        // First block accepted, every other one refused.
        let first_write = Arc::new(AtomicBool::new(false));
        let (seen, d) = (Arc::clone(&first_write), Arc::clone(&dev));
        dev.set_interleave_hook(move |op| {
            if matches!(op, OrderedOp::Write(lba, _) if lba >= 2048)
                && !seen.swap(true, Ordering::AcqRel)
            {
                d.inject_failure(2048, 2000, FailMode::FailWrite);
            }
        });
        assert_eq!(
            object_store::persist_blob_data_if_disk(id_y, &new_y, true),
            Err(ExofsError::IoError)
        );
        dev.clear_interleave_hook();
        dev.clear_failures();
        assert!(first_write.load(Ordering::Acquire));
        assert_eq!(object_store::lookup_mapping(&id_y).expect("lookup Y after"), Some(map_y));
        assert_eq!(
            object_store::load_blob_data_if_available(&id_y).expect("load Y after"),
            Some(old_y.clone())
        );
        assert!(OBJECT_STORE.test_accounting_snapshot().active_writes.is_empty());
        assert_store_accounting(HEAP_END_16_MIB, false);
    }

    teardown();
}

/// Reserves `blocks` new blocks for one registered blob.
fn reserve(tickets: &WriteTickets, blocks: u64) -> PersistedBlobMapping {
    OBJECT_STORE
        .reserve_blocks(tickets.id(0), blocks * BS_4K as u64, &GEOMETRY_16_MIB)
        .expect("reserve")
        .expect("not cancelled")
}

const GEOMETRY_16_MIB: DiskGeometry = DiskGeometry {
    block_size: BS_4K,
    heap_end: HEAP_END_16_MIB,
    catalog_bytes: COPY_BLOCKS_NORMAL * BS_4K as u64,
};

fn publish(tickets: &WriteTickets, version: u64, mapping: PersistedBlobMapping) -> PublishOutcome {
    OBJECT_STORE
        .publish_writes(&[(tickets.id(0), version, mapping)], &[], &GEOMETRY_16_MIB)
        .expect("publish")[0]
}

#[test]
fn test_publish_table_rows() {
    let _dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let register = |id| WriteTickets::register(&[id]).expect("register");

    // Row 2: file absent -> insert.
    let id1 = test_blob_id(2401);
    let w1 = register(id1);
    let k1 = reserve(&w1, 1);
    assert!(OBJECT_STORE.lookup(&id1).is_none(), "invisible before publication");
    assert_eq!(publish(&w1, 10, k1), PublishOutcome::Published);
    drop(w1);
    let m1 = OBJECT_STORE.lookup(&id1).expect("id1 inserted");
    assert_eq!(m1, k1);
    assert_store_accounting(HEAP_END_16_MIB, false);

    // Row 3: two simultaneous writes to the same file, the newer one finishes last.
    let (w2a, w2b) = (register(id1), register(id1));
    let (k2a, k2b) = (reserve(&w2a, 2), reserve(&w2b, 3));
    assert_eq!(publish(&w2a, 20, k2a), PublishOutcome::Published);
    assert_eq!(publish(&w2b, 21, k2b), PublishOutcome::Published);
    drop((w2a, w2b));
    let m_final = OBJECT_STORE.lookup(&id1).expect("id1 present");
    assert_eq!(m_final.allocated_blocks, 3);
    assert_ne!(m_final.base_lba, m1.base_lba);
    assert_store_accounting(HEAP_END_16_MIB, false);

    // Row 4: a rewrite never uses the blocks the table points to, whatever its size.
    let w4 = register(id1);
    let k4 = reserve(&w4, 1);
    assert!(k4.base_lba + 1 <= m_final.base_lba || k4.base_lba >= m_final.base_lba + 3);
    assert_eq!(OBJECT_STORE.lookup(&id1), Some(m_final), "unchanged before publication");
    assert_eq!(publish(&w4, 30, k4), PublishOutcome::Published);
    drop(w4);
    assert_eq!(OBJECT_STORE.lookup(&id1), Some(k4));
    assert_store_accounting(HEAP_END_16_MIB, false);

    // Row 5: the older of two simultaneous writes finishes last -> the newer content stays.
    let (w5_old, w5_new) = (register(id1), register(id1));
    let (k5_old, k5_new) = (reserve(&w5_old, 1), reserve(&w5_new, 4));
    assert_eq!(publish(&w5_new, 41, k5_new), PublishOutcome::Published);
    assert_eq!(publish(&w5_old, 40, k5_old), PublishOutcome::Superseded);
    drop((w5_old, w5_new));
    assert_eq!(OBJECT_STORE.lookup(&id1), Some(k5_new));
    assert_store_accounting(HEAP_END_16_MIB, false);

    // Row 1: cancelled by a deletion, for a new file and for an existing one.
    let id_c = test_blob_id(2402);
    for (id, existed) in [(id_c, false), (id1, true)] {
        let wc = register(id);
        let kc = reserve(&wc, 1);
        assert_eq!(OBJECT_STORE.free_lba(&id).expect("delete").is_some(), existed);
        assert_eq!(publish(&wc, 50, kc), PublishOutcome::Cancelled);
        assert!(OBJECT_STORE.lookup(&id).is_none());
    }

    // Row 6: nothing is left behind by a write that is abandoned.
    let w6 = register(id_c);
    let _ = reserve(&w6, 5);
    drop(w6);
    assert!(OBJECT_STORE.test_accounting_snapshot().active_writes.is_empty());
    assert_store_accounting(HEAP_END_16_MIB, false);

    teardown();
}

#[test]
fn test_publish_group_is_all_or_nothing() {
    let _dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let (a, b, gone) = (test_blob_id(2411), test_blob_id(2412), test_blob_id(2413));
    assert!(object_store::persist_blob_data_if_disk(gone, &[1u8; 10], true).expect("seed"));

    // A catalog too small for the result: the group is refused and changes nothing.
    let tickets = WriteTickets::register(&[a, b]).expect("register");
    let mut writes = Vec::new();
    for i in 0..2 {
        let mapping = OBJECT_STORE
            .reserve_blocks(tickets.id(i), 100, &GEOMETRY_16_MIB)
            .expect("reserve")
            .expect("not cancelled");
        writes.push((tickets.id(i), 1u64, mapping));
    }
    // Room for the header and two entries; three would be needed without the deletion.
    let tiny = DiskGeometry { catalog_bytes: 72 + 2 * 64, ..GEOMETRY_16_MIB };
    assert_eq!(OBJECT_STORE.publish_writes(&writes, &[], &tiny).err(), Some(ExofsError::NoSpace));
    assert!(OBJECT_STORE.lookup(&a).is_none() && OBJECT_STORE.lookup(&b).is_none());
    assert!(OBJECT_STORE.lookup(&gone).is_some());
    assert_store_accounting(HEAP_END_16_MIB, false);

    let outcomes = OBJECT_STORE.publish_writes(&writes, &[gone], &GEOMETRY_16_MIB).expect("publish");
    assert_eq!(outcomes, [PublishOutcome::Published; 2]);
    drop(tickets);
    assert!(OBJECT_STORE.lookup(&a).is_some() && OBJECT_STORE.lookup(&b).is_some());
    assert!(OBJECT_STORE.lookup(&gone).is_none());
    assert_store_accounting(HEAP_END_16_MIB, false);
    teardown();
}

#[test]
fn test_delete_during_write() {
    // Sub-case A: Delete an existing file while it is being grown.
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let id_exist = test_blob_id(2501);
    assert!(
        object_store::persist_blob_data_if_disk(id_exist, &make_payload(2501, 1, 1), true)
            .expect("seed exist")
    );

    let fired = Arc::new(AtomicBool::new(false));
    let f = Arc::clone(&fired);
    dev.set_interleave_hook(move |op| {
        if matches!(op, OrderedOp::Write(lba, _) if lba >= 2048)
            && !f.swap(true, Ordering::AcqRel)
        {
            assert!(object_store::free_blob_mapping(&id_exist)
                .expect("concurrent delete existing")
                .is_some());
        }
    });
    let res = object_store::persist_blob_data_if_disk(id_exist, &make_payload(2501, 2, 2), true)
        .expect("cancelled write returns Ok(false)");
    dev.clear_interleave_hook();
    assert!(!res);
    assert!(fired.load(Ordering::Acquire));
    assert!(object_store::lookup_mapping(&id_exist).expect("lookup").is_none());
    assert_store_accounting(HEAP_END_16_MIB, false);

    // Sub-case B: Delete a file being created (not yet in map).
    let id_new = test_blob_id(2502);
    let fired = Arc::new(AtomicBool::new(false));
    let f = Arc::clone(&fired);
    dev.set_interleave_hook(move |op| {
        if matches!(op, OrderedOp::Write(lba, _) if lba >= 2048)
            && !f.swap(true, Ordering::AcqRel)
        {
            assert!(OBJECT_STORE.free_lba(&id_new).expect("delete creating").is_none());
        }
    });
    let res = object_store::persist_blob_data_if_disk(id_new, &make_payload(2502, 2, 1), true)
        .expect("cancelled create returns Ok(false)");
    dev.clear_interleave_hook();
    assert!(!res);
    assert!(fired.load(Ordering::Acquire));
    assert!(object_store::lookup_mapping(&id_new).expect("lookup").is_none());
    assert_store_accounting(HEAP_END_16_MIB, false);

    // Sub-case C (§10.8): Delete during nearly-full retry.
    let dev = setup_disk(BS_4K, BLOCKS_2_MIB_4K);
    boot_recovery_sequence().expect("virgin boot 2m");
    let fill1 = test_blob_id(2503);
    let fill2 = test_blob_id(2504);
    assert!(
        object_store::persist_blob_data_if_disk(fill1, &make_payload(2503, 300, 1), true)
            .expect("fill1")
    );
    assert!(
        object_store::persist_blob_data_if_disk(fill2, &make_payload(2504, 18, 1), true)
            .expect("fill2")
    );
    // Free fill2 into deferred_free so the next 18-block write hits NoSpace and
    // triggers a synchronous catalog flush before retrying allocation.
    assert!(OBJECT_STORE.free_lba(&fill2).expect("free fill2").is_some());

    let id_retry = test_blob_id(2505);
    let fired = Arc::new(AtomicBool::new(false));
    let f = Arc::clone(&fired);
    dev.set_interleave_hook(move |op| {
        if matches!(op, OrderedOp::Flush) && !f.swap(true, Ordering::AcqRel) {
            assert!(OBJECT_STORE.free_lba(&id_retry).expect("cancel during nospace retry").is_none());
        }
    });
    let res = object_store::persist_blob_data_if_disk(id_retry, &make_payload(2505, 18, 1), true)
        .expect("delete during nospace retry returns Ok(false)");
    dev.clear_interleave_hook();
    assert!(!res);
    assert!(fired.load(Ordering::Acquire));
    assert!(object_store::lookup_mapping(&id_retry).expect("lookup").is_none());
    assert_store_accounting(HEAP_END_2_MIB, false);

    // Sub-case D: the file is replaced by another call, then deleted, while a first
    // rewrite is still running. Nothing of the three contents may come back.
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot 16m");
    let id_mv = test_blob_id(2506);
    assert!(
        object_store::persist_blob_data_if_disk(id_mv, &make_payload(2506, 2, 1), true)
            .expect("seed mv")
    );
    let step = Arc::new(AtomicUsize::new(0));
    let s = Arc::clone(&step);
    dev.set_interleave_hook(move |op| {
        if matches!(op, OrderedOp::Write(lba, _) if lba >= 2048) {
            match s.fetch_add(1, Ordering::AcqRel) {
                // First block of the rewrite: replace the file (4 more data blocks).
                0 => assert!(object_store::persist_blob_data_if_disk(
                    id_mv,
                    &make_payload(2506, 4, 2),
                    true
                )
                .expect("replace mv")),
                // Second block of the rewrite: delete the replacement.
                5 => assert!(object_store::free_blob_mapping(&id_mv)
                    .expect("delete during rewrite")
                    .is_some()),
                _ => {}
            }
        }
    });
    let res = object_store::persist_blob_data_if_disk(id_mv, &make_payload(2506, 2, 3), true)
        .expect("delete during rewrite returns Ok(false)");
    dev.clear_interleave_hook();
    assert!(!res);
    assert_eq!(step.load(Ordering::Acquire), 6);
    assert!(object_store::lookup_mapping(&id_mv).expect("lookup").is_none());
    assert_store_accounting(HEAP_END_16_MIB, false);
    simulate_reboot();
    assert!(object_store::lookup_mapping(&id_mv).expect("lookup").is_none());
    assert_store_accounting(HEAP_END_16_MIB, true);

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests 26–28: B7, deferred-free between snapshot and flush, 20 sync=false
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_b7_write_vs_move_or_delete() {
    // The blocks being filled by an interrupted write must never be given to another file.
    // Variant A: rewrite interrupted -> concurrent replacement + new files + sync persists.
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let target = test_blob_id(2601);
    assert!(
        object_store::persist_blob_data_if_disk(target, &make_payload(2601, 2, 1), true)
            .expect("seed target")
    );
    let bystanders = Arc::new(spin::Mutex::new(Vec::<(BlobId, Vec<u8>)>::new()));
    let bystanders_hook = Arc::clone(&bystanders);
    let fired = Arc::new(AtomicBool::new(false));
    let f = Arc::clone(&fired);

    dev.set_interleave_hook(move |op| {
        let OrderedOp::Write(busy, _) = op else { return };
        // `busy` is the first of the two blocks of the interrupted write.
        if busy >= 2048 && !f.swap(true, Ordering::AcqRel) {
            // Move target to a 4-block extent, then create 5 files with sync=true persists.
            assert!(object_store::persist_blob_data_if_disk(
                target,
                &make_payload(2601, 4, 2),
                true
            )
            .expect("move target"));
            let mut list = bystanders_hook.lock();
            for i in 0..5u64 {
                let bid = test_blob_id(2610 + i);
                let data = make_payload(2610 + i, 2, 1);
                assert!(object_store::persist_blob_data_if_disk(bid, &data, true).expect("bystander"));
                let m = object_store::lookup_mapping(&bid).expect("lookup").expect("present");
                assert!(
                    m.base_lba >= busy + 2
                        || m.base_lba + m.allocated_blocks <= busy,
                    "B7 VIOLATION: bystander got blocks that are still being written"
                );
                list.push((bid, data));
            }
        }
    });

    // The replacement started later: it is the newer content and must win, although the
    // interrupted write finishes last.
    let replacement = make_payload(2601, 4, 2);
    assert!(!object_store::persist_blob_data_if_disk(target, &make_payload(2601, 2, 3), true)
        .expect("interrupted write"));
    dev.clear_interleave_hook();
    assert!(fired.load(Ordering::Acquire));

    // Verify every bystander file is completely untouched on disk and after reboot.
    simulate_reboot();
    assert_store_accounting(HEAP_END_16_MIB, true);
    for (bid, want) in bystanders.lock().iter() {
        assert_eq!(
            object_store::load_blob_data_if_available(bid).expect("load bystander"),
            Some(want.clone()),
            "B7 move variant corrupted bystander file"
        );
    }
    assert_eq!(
        object_store::load_blob_data_if_available(&target).expect("load target"),
        Some(replacement)
    );

    // Variant B: rewrite interrupted -> concurrent delete + new files + sync persists.
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot B");
    let target2 = test_blob_id(2650);
    assert!(
        object_store::persist_blob_data_if_disk(target2, &make_payload(2650, 2, 1), true)
            .expect("seed target2")
    );
    let bystanders2 = Arc::new(spin::Mutex::new(Vec::<(BlobId, Vec<u8>)>::new()));
    let bystanders2_hook = Arc::clone(&bystanders2);
    let fired2 = Arc::new(AtomicBool::new(false));
    let f2 = Arc::clone(&fired2);

    dev.set_interleave_hook(move |op| {
        let OrderedOp::Write(busy, _) = op else { return };
        // `busy` is the first of the two blocks of the interrupted write.
        if busy >= 2048 && !f2.swap(true, Ordering::AcqRel) {
            assert!(object_store::free_blob_mapping(&target2)
                .expect("delete target2")
                .is_some());
            let mut list = bystanders2_hook.lock();
            for i in 0..5u64 {
                let bid = test_blob_id(2660 + i);
                let data = make_payload(2660 + i, 2, 1);
                assert!(object_store::persist_blob_data_if_disk(bid, &data, true).expect("bystander2"));
                let m = object_store::lookup_mapping(&bid).expect("lookup").expect("present");
                assert!(
                    m.base_lba >= busy + 2
                        || m.base_lba + m.allocated_blocks <= busy,
                    "B7 VIOLATION (delete): bystander got blocks that are still being written"
                );
                list.push((bid, data));
            }
        }
    });

    let res = object_store::persist_blob_data_if_disk(target2, &make_payload(2650, 2, 3), true)
        .expect("cancelled write returns Ok(false)");
    dev.clear_interleave_hook();
    assert!(!res);
    assert!(fired2.load(Ordering::Acquire));

    assert!(object_store::persist_catalog_to_global_disk().expect("reclaim target2"));
    simulate_reboot();
    assert_store_accounting(HEAP_END_16_MIB, true);
    assert!(object_store::lookup_mapping(&target2).expect("lookup").is_none());
    for (bid, want) in bystanders2.lock().iter() {
        assert_eq!(
            object_store::load_blob_data_if_available(bid).expect("load bystander2"),
            Some(want.clone()),
            "B7 delete variant corrupted bystander file"
        );
    }

    teardown();
}

#[test]
fn test_deferred_free_between_snapshot_and_flush() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");

    let id_x = test_blob_id(2701);
    let data_x = make_payload(2701, 2, 1);
    assert!(object_store::persist_blob_data_if_disk(id_x, &data_x, true).expect("seed X"));
    let x_lba = object_store::lookup_mapping(&id_x).expect("lookup X").expect("present").base_lba;

    // Hook fires on the initial Flush of persist_catalog (which happens AFTER the
    // snapshot of generation g has been taken, BEFORE generation g is written).
    let fired = Arc::new(AtomicBool::new(false));
    let f = Arc::clone(&fired);
    dev.set_interleave_hook(move |op| {
        if matches!(op, OrderedOp::Flush) && !f.swap(true, Ordering::AcqRel) {
            assert!(OBJECT_STORE.free_lba(&id_x).expect("concurrent free_lba").is_some());
        }
    });

    assert!(object_store::persist_catalog_to_global_disk().expect("persist g"));
    dev.clear_interleave_hook();
    assert!(fired.load(Ordering::Acquire));

    // X was freed AFTER snapshot g, so its blocks MUST still be in deferred_free
    // with release_gen = None (NOT released to free_extents!), because durable catalog g
    // still references X!
    let snap = OBJECT_STORE.test_accounting_snapshot();
    assert!(
        snap.deferred_free
            .iter()
            .any(|&(base, blocks, gen)| base == x_lba && blocks == 2 && gen.is_none()),
        "X's blocks must remain deferred with release_gen=None after catalog g"
    );
    assert!(
        snap.free_extents.is_empty(),
        "X's blocks must not have been released into free_extents"
    );
    assert_store_accounting(HEAP_END_16_MIB, false);

    // Writing a new 2-block file must NOT steal x_lba yet.
    let id_y = test_blob_id(2702);
    let data_y = make_payload(2702, 2, 1);
    assert!(object_store::persist_blob_data_if_disk_options(id_y, &data_y, false, false)
        .expect("write Y"));
    let y_lba = object_store::lookup_mapping(&id_y).expect("lookup Y").expect("present").base_lba;
    assert_ne!(y_lba, x_lba, "Y stole X's blocks while catalog g still points to X");

    // Once catalog g+1 (without X) is persisted synchronously, X's blocks are released.
    assert!(object_store::persist_catalog_to_global_disk().expect("persist g+1"));
    let snap2 = OBJECT_STORE.test_accounting_snapshot();
    assert!(snap2.deferred_free.is_empty());
    assert!(snap2.free_extents.iter().any(|&(base, blocks)| base == x_lba && blocks == 2));
    assert_store_accounting(HEAP_END_16_MIB, false);

    teardown();
}

#[test]
fn test_twenty_sync_false_crash() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");

    // Seed one baseline file so conversion is done before the 20 sync=false writes.
    let base_id = test_blob_id(2800);
    let base_data = make_payload(2800, 1, 1);
    assert!(object_store::persist_blob_data_if_disk(base_id, &base_data, true).expect("seed"));

    let initial_disk = dev.snapshot_storage();
    let mut created: Vec<(BlobId, Vec<u8>)> = Vec::new();
    dev.clear_ordered_log();
    for i in 0..20u64 {
        let id = test_blob_id(2801 + i);
        let data = make_payload(2801 + i, 1, 1);
        assert!(object_store::persist_blob_data_if_disk(id, &data, false).expect("sync=false write"));
        created.push((id, data));
    }
    let ops = dev.take_ordered_log();

    run_crash_matrix(&dev, &initial_disk, &ops, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        assert_eq!(
            object_store::load_blob_data_if_available(&base_id).expect("load base"),
            Some(base_data.clone()),
            "{model}: base file lost"
        );
        for (id, want) in &created {
            if let Some(got) = object_store::load_blob_data_if_available(id).expect("load") {
                assert_eq!(&got, want, "{model}: sync=false file corrupted");
            }
        }
    });

    // Part B: Crash during an active reservation (allocated but not yet published).
    let _dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot B");
    assert!(object_store::persist_blob_data_if_disk(base_id, &base_data, true).expect("seed B"));

    let pending_id = test_blob_id(2899);
    let pending = WriteTickets::register(&[pending_id]).expect("register");
    let _ = reserve(&pending, 3);
    assert_store_accounting(HEAP_END_16_MIB, false);

    // Another caller persists the catalog while these blocks are reserved and unpublished.
    assert!(object_store::persist_catalog_to_global_disk().expect("persist with reservation"));

    // Power cut: reboot without ever publishing or abandoning them.
    simulate_reboot();
    assert_store_accounting(HEAP_END_16_MIB, true);
    assert!(object_store::lookup_mapping(&pending_id).expect("lookup").is_none());
    let snap = OBJECT_STORE.test_accounting_snapshot();
    assert!(
        snap.free_extents.iter().any(|&(_, blocks)| blocks == 3),
        "reserved blocks must be recovered as free after crash"
    );

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests 29–33: Small volume, reference bytes, v1 small-volume too big,
//              v1 damaged with copy B zero, entry overlaps catalog zone
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_small_volume_crash_safety() {
    // 2 MiB volume: 512 blocks of 4 KiB -> heap_end_lba = 510 <= 769.
    // Copy A = 64..128, Copy B = 128..192, data >= 192.
    let dev = setup_disk(BS_4K, BLOCKS_2_MIB_4K);
    boot_recovery_sequence().expect("small volume virgin boot");

    let mut files = BTreeMap::new();
    for i in 0..10u64 {
        let id = test_blob_id(2900 + i);
        let data = make_payload(2900 + i, 1, 1);
        assert!(object_store::persist_blob_data_if_disk(id, &data, true).expect("seed small"));
        let m = object_store::lookup_mapping(&id).expect("lookup").expect("present");
        assert!(m.base_lba >= 192, "data placed inside catalog zone: {}", m.base_lba);
        files.insert(id, data);
    }

    // Verify both copies live inside 64..128 and 128..192.
    verify_copy_is_valid_v2(COPY_A_LBA, 1);
    verify_copy_is_valid_v2(COPY_B_LBA_SMALL, 1);

    let target = test_blob_id(2903);
    let old_data = files[&target].clone();
    let new_data = make_payload(2903, 2, 2);

    let initial_disk = dev.snapshot_storage();
    dev.clear_ordered_log();
    assert!(object_store::persist_blob_data_if_disk(target, &new_data, true).expect("grow small"));
    let ops = dev.take_ordered_log();

    // Ensure no catalog write touched LBA >= 192 (only the 2 data blocks of `target` may be >= 192).
    let target_lba = object_store::lookup_mapping(&target).expect("lookup").expect("present").base_lba;
    for op in &ops {
        if let OrderedOp::Write(lba, _) = *op {
            let is_copy_a = lba >= COPY_A_LBA && lba < COPY_B_LBA_SMALL;
            let is_copy_b = lba >= COPY_B_LBA_SMALL && lba < 192;
            let is_target_data = lba >= target_lba && lba < target_lba + 2;
            assert!(
                is_copy_a || is_copy_b || is_target_data,
                "unexpected write to LBA {lba} on small volume"
            );
        }
    }

    run_crash_matrix(&dev, &initial_disk, &ops, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_2_MIB, true);
        verify_untouched_files(&files, Some(target), model);
        let got = object_store::load_blob_data_if_available(&target)
            .expect("load target")
            .expect("target missing");
        assert!(got == old_data || got == new_data);
    });

    // Tiny disk under MIN_DISK_SIZE with heap_end_lba <= 192 -> catalog write returns NoSpace
    // without writing anything (§10.3).
    let tiny = setup_disk(BS_4K, 194); // heap_end_lba = 192 <= 192
    boot_recovery_sequence().expect("tiny blank boot");
    let before = tiny.snapshot_storage();
    tiny.clear_ordered_log();
    assert_eq!(
        object_store::persist_catalog_to_global_disk(),
        Err(ExofsError::NoSpace)
    );
    assert_eq!(tiny.snapshot_storage(), before);
    assert!(tiny.take_ordered_log().is_empty());

    teardown();
}

#[test]
fn test_v2_reference_bytes() {
    // Exact mirror of `tools/exofs_mkroot/src/main.rs::test_mkroot_catalog_v2_reference_bytes`.
    let mappings = [
        (
            BlobId([0x11; 32]),
            PersistedBlobMapping { checksum: 0,
                base_lba: 2048,
                allocated_blocks: 1,
                size_bytes: 123,
                block_size: BS_4K,
            },
        ),
        (
            BlobId([0x22; 32]),
            PersistedBlobMapping { checksum: 0,
                base_lba: 2049,
                allocated_blocks: 2,
                size_bytes: 5000,
                block_size: BS_4K,
            },
        ),
        (
            BlobId([0x33; 32]),
            PersistedBlobMapping { checksum: 0,
                base_lba: 2051,
                allocated_blocks: 3,
                size_bytes: 12288,
                block_size: BS_4K,
            },
        ),
    ];
    let next_lba = 2054u64;
    let generation = 7u64;
    let payload_len = 72usize + 3 * 64;
    assert_eq!(payload_len, 264);

    let buf = object_store::test_serialize_catalog_v2(
        &mappings,
        &[],
        next_lba,
        BS_4K_USIZE,
        generation,
        COPY_BLOCKS_NORMAL,
    )
    .expect("test_serialize_catalog_v2 failed");

    let mut expected_header_prefix = [0u8; 40];
    expected_header_prefix[0..4].copy_from_slice(&0x4558_4F49u32.to_le_bytes());
    expected_header_prefix[4..6].copy_from_slice(&2u16.to_le_bytes());
    expected_header_prefix[6..8].copy_from_slice(&0u16.to_le_bytes());
    expected_header_prefix[8..16].copy_from_slice(&generation.to_le_bytes());
    expected_header_prefix[16..20].copy_from_slice(&3u32.to_le_bytes());
    expected_header_prefix[20..24].copy_from_slice(&0u32.to_le_bytes());
    expected_header_prefix[24..32].copy_from_slice(&next_lba.to_le_bytes());
    expected_header_prefix[32..40].copy_from_slice(&(payload_len as u64).to_le_bytes());
    assert_eq!(&buf[0..40], &expected_header_prefix);

    // Same hardcoded golden BLAKE3 digest as `exofs-mkroot`.
    const EXPECTED_CHECKSUM: [u8; 32] = [
        0xdd, 0xdb, 0x9f, 0xf6, 0x43, 0x92, 0x2c, 0x34, 0x7a, 0xe1, 0x06, 0x11, 0xea, 0x3b, 0xb8,
        0xec, 0x85, 0xc2, 0x87, 0x19, 0xae, 0x15, 0xc9, 0x6c, 0x02, 0xc0, 0xca, 0x73, 0x48, 0x2a,
        0xa8, 0x6e,
    ];
    assert_eq!(&buf[40..72], &EXPECTED_CHECKSUM);

    for (idx, (id, m)) in mappings.iter().enumerate() {
        let off = 72 + idx * 64;
        assert_eq!(&buf[off..off + 32], id.as_bytes());
        assert_eq!(&buf[off + 32..off + 40], &m.base_lba.to_le_bytes());
        assert_eq!(&buf[off + 40..off + 48], &m.allocated_blocks.to_le_bytes());
        assert_eq!(&buf[off + 48..off + 56], &m.size_bytes.to_le_bytes());
        assert_eq!(&buf[off + 56..off + 60], &BS_4K.to_le_bytes());
        assert_eq!(&buf[off + 60..off + 64], &0u32.to_le_bytes());
    }
    assert!(buf[payload_len..].iter().all(|&b| b == 0));

    // Roundtrip: write Copy B (gen 1) and Copy A (gen 2) as exofs-mkroot does, boot, verify.
    let _dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    write_v2_copy(COPY_B_LBA_NORMAL, COPY_BLOCKS_NORMAL, &mappings, &[], next_lba, 1, BS_4K_USIZE);
    write_v2_copy(COPY_A_LBA, COPY_BLOCKS_NORMAL, &mappings, &[], next_lba, 2, BS_4K_USIZE);
    simulate_reboot();
    for (id, m) in &mappings {
        assert_eq!(object_store::lookup_mapping(id).expect("lookup"), Some(*m));
    }
    assert_store_accounting(HEAP_END_16_MIB, true);

    teardown();
}

#[test]
fn test_v1_small_volume_too_big() {
    // 2 MiB small volume (heap_end_lba = 510 <= 769 -> copies are 64 blocks = 262,144 B).
    // Build a v1 catalog with 4,100 entries (32 + 4100*64 = 262,432 B > 64 blocks, fits in 128).
    let dev = setup_disk(BS_4K, BLOCKS_2_MIB_4K);
    let mut mappings = Vec::with_capacity(4_100);
    for i in 0..4_100u64 {
        mappings.push((
            test_blob_id(31_000 + i),
            PersistedBlobMapping { checksum: 0,
                base_lba: 192,
                allocated_blocks: 0,
                size_bytes: 0,
                block_size: BS_4K,
            },
        ));
    }
    write_raw_v1_catalog(&mappings, &[], 192, BS_4K_USIZE);

    // Mount must succeed (reads full 128-block v1 catalog and records v1_raw_len).
    simulate_reboot();
    assert!(object_store::lookup_mapping(&mappings[0].0).expect("lookup").is_some());
    assert!(object_store::lookup_mapping(&mappings[4_099].0).expect("lookup").is_some());

    // Delete 100 entries in RAM so the current snapshot IS smaller than 64 blocks —
    // conversion must STILL refuse with NoSpace because on-disk v1 exceeds 64 blocks!
    for i in 0..100usize {
        assert!(OBJECT_STORE.free_lba(&mappings[i].0).expect("free_lba").is_some());
    }

    let before = dev.snapshot_storage();
    dev.clear_ordered_log();
    assert_eq!(
        object_store::persist_catalog_to_global_disk(),
        Err(ExofsError::NoSpace)
    );
    assert_eq!(dev.snapshot_storage(), before, "disk must stay intact on NoSpace");
    assert!(dev.take_ordered_log().is_empty(), "no write/flush allowed on NoSpace");

    teardown();
}

#[test]
fn test_v1_damaged_copy_b_zero_refused() {
    // Copy A has a damaged v1 catalog (magic, version, or impossible counts) and
    // Copy B is all zero -> mount must be refused with zero disk writes.
    let id = test_blob_id(3201);
    let map = PersistedBlobMapping { checksum: 0,
        base_lba: 2048,
        allocated_blocks: 1,
        size_bytes: BS_4K as u64,
        block_size: BS_4K,
    };

    // Case 1: Bad magic in Copy A.
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    write_raw_v1_catalog(&[(id, map)], &[], 2049, BS_4K_USIZE);
    let mut hdr = read_raw_block(COPY_A_LBA);
    hdr[0] ^= 0xFF;
    write_raw_blocks(COPY_A_LBA, &hdr, BS_4K_USIZE);
    let before = dev.snapshot_storage();
    dev.clear_ordered_log();
    reset_ram_state();
    assert_eq!(boot_recovery_sequence(), Err(ExofsError::InvalidMagic));
    assert_eq!(dev.snapshot_storage(), before);
    assert!(dev.take_ordered_log().is_empty());

    // Case 2: Unknown version with valid magic in Copy A.
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    write_raw_v1_catalog(&[(id, map)], &[], 2049, BS_4K_USIZE);
    let mut hdr = read_raw_block(COPY_A_LBA);
    hdr[4..6].copy_from_slice(&77u16.to_le_bytes());
    write_raw_blocks(COPY_A_LBA, &hdr, BS_4K_USIZE);
    let before = dev.snapshot_storage();
    dev.clear_ordered_log();
    reset_ram_state();
    assert_eq!(
        boot_recovery_sequence(),
        Err(ExofsError::IncompatibleVersion)
    );
    assert_eq!(dev.snapshot_storage(), before);
    assert!(dev.take_ordered_log().is_empty());

    // Case 3: Impossible mapping count in Copy A.
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    write_raw_v1_catalog(&[(id, map)], &[], 2049, BS_4K_USIZE);
    let mut hdr = read_raw_block(COPY_A_LBA);
    hdr[16..20].copy_from_slice(&50_000u32.to_le_bytes());
    write_raw_blocks(COPY_A_LBA, &hdr, BS_4K_USIZE);
    let before = dev.snapshot_storage();
    dev.clear_ordered_log();
    reset_ram_state();
    assert_eq!(
        boot_recovery_sequence(),
        Err(ExofsError::CorruptedStructure)
    );
    assert_eq!(dev.snapshot_storage(), before);
    assert!(dev.take_ordered_log().is_empty());

    teardown();
}

#[test]
fn test_entry_overlaps_catalog_zone_refused() {
    let bad_id = test_blob_id(3301);

    // All 4 combinations on normal volume (Copy A: 64..192, Copy B: 192..320):
    // (1) file on Copy A, (2) file on Copy B, (3) free extent on Copy A, (4) free extent on Copy B.
    let cases_normal: [(&str, Vec<(BlobId, PersistedBlobMapping)>, Vec<(u64, u64)>); 4] = [
        (
            "mapping_on_copy_a",
            vec![(
                bad_id,
                PersistedBlobMapping { checksum: 0,
                    base_lba: COPY_A_LBA + 10,
                    allocated_blocks: 2,
                    size_bytes: BS_4K as u64,
                    block_size: BS_4K,
                },
            )],
            vec![],
        ),
        (
            "mapping_on_copy_b",
            vec![(
                bad_id,
                PersistedBlobMapping { checksum: 0,
                    base_lba: COPY_B_LBA_NORMAL + 5,
                    allocated_blocks: 2,
                    size_bytes: BS_4K as u64,
                    block_size: BS_4K,
                },
            )],
            vec![],
        ),
        ("free_extent_on_copy_a", vec![], vec![(COPY_A_LBA + 1, 4)]),
        (
            "free_extent_on_copy_b",
            vec![],
            vec![(COPY_B_LBA_NORMAL, 4)],
        ),
    ];

    for (label, mappings, frees) in cases_normal {
        let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
        write_v2_copy(COPY_B_LBA_NORMAL, COPY_BLOCKS_NORMAL, &mappings, &frees, 2048, 1, BS_4K_USIZE);
        write_v2_copy(COPY_A_LBA, COPY_BLOCKS_NORMAL, &mappings, &frees, 2048, 2, BS_4K_USIZE);

        let before = dev.snapshot_storage();
        dev.clear_ordered_log();
        reset_ram_state();
        assert_eq!(
            boot_recovery_sequence(),
            Err(ExofsError::CorruptedStructure),
            "case {label} must be refused"
        );
        assert_eq!(dev.snapshot_storage(), before, "case {label}: disk modified");
        assert!(dev.take_ordered_log().is_empty(), "case {label}: unexpected I/O");
    }

    // Also verify small volume (Copy A: 64..128, Copy B: 128..192).
    let dev = setup_disk(BS_4K, BLOCKS_2_MIB_4K);
    write_v2_copy(
        COPY_B_LBA_SMALL,
        COPY_BLOCKS_SMALL,
        &[],
        &[(COPY_B_LBA_SMALL + 2, 1)],
        192,
        1,
        BS_4K_USIZE,
    );
    write_v2_copy(
        COPY_A_LBA,
        COPY_BLOCKS_SMALL,
        &[],
        &[(COPY_B_LBA_SMALL + 2, 1)],
        192,
        2,
        BS_4K_USIZE,
    );
    let before = dev.snapshot_storage();
    dev.clear_ordered_log();
    reset_ram_state();
    assert_eq!(
        boot_recovery_sequence(),
        Err(ExofsError::CorruptedStructure),
        "small volume free extent on Copy B must be refused"
    );
    assert_eq!(dev.snapshot_storage(), before);
    assert!(dev.take_ordered_log().is_empty());

    teardown();
}
