//! The power goes at each block of a creation, a removal, a growth.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use super::super::support::OrderedOp;
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::syscall::epoch_commit::commit_current_epoch;
use crate::fs::exofs::syscall::object_store::{self, WriteTickets, OBJECT_STORE};
use super::support::{
    BLOCKS_16_MIB_4K, BLOCKS_2_MIB_4K, BS_4K, BS_4K_USIZE, COPY_A_LBA, COPY_B_LBA_SMALL,
    HEAP_END_16_MIB, HEAP_END_2_MIB, apply_write, assert_store_accounting, make_payload,
    populate_files, reserve, run_crash_matrix, setup_disk, simulate_reboot, teardown, test_blob_id,
    verify_copy_is_valid_v2, verify_untouched_files,
};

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
