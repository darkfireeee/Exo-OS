//! The disk refuses a write or a flush.

use alloc::sync::Arc;
use alloc::vec;
use core::sync::atomic::{AtomicBool, Ordering};

use super::super::support::{FailMode, OrderedOp};
use crate::fs::exofs::core::ExofsError;
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::syscall::object_store::{self, OBJECT_STORE};
use super::support::{
    BLOCKS_16_MIB_4K, BLOCKS_2_MIB_4K, BS_4K, BS_4K_USIZE, COPY_A_LBA, COPY_BLOCKS_NORMAL,
    COPY_B_LBA_NORMAL, HEAP_END_16_MIB, HEAP_END_2_MIB, assert_store_accounting, make_payload,
    read_raw_block, run_crash_matrix, setup_disk, simulate_reboot, teardown, test_blob_id,
};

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
