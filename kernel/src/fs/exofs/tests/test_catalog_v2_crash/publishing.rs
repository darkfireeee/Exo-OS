//! Writes, moves and removals of the same contents at the same moment.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::super::support::OrderedOp;
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::syscall::object_store::{
    self, DiskGeometry, PublishOutcome, WriteTickets, OBJECT_STORE,
};
use super::support::{
    BLOCKS_16_MIB_4K, BLOCKS_2_MIB_4K, BS_4K, GEOMETRY_16_MIB, HEAP_END_16_MIB, HEAP_END_2_MIB,
    assert_store_accounting, make_payload, publish, reserve, setup_disk, simulate_reboot, teardown,
    test_blob_id,
};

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
