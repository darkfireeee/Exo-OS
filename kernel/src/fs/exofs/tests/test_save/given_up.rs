//! A fault of the kernel stops a save anywhere (`exophoenix/recovery.rs`). The machine goes on with the same memory, and the
//! next save must write all that the first one had to.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use super::super::crash::{assert_store_accounting, simulate_reboot, teardown};
use super::super::support::MockBlockDevice;
use super::support::{blob_of, bytes, commit, disk, mkdir, start, tree, write_file, BS, PID};
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::attributes;
use crate::fs::exofs::syscall::saving::{give_up, is_needed, save_changes};
use crate::syscall::fs_bridge::{fs_chmod, fs_unlink};

type Tree = BTreeMap<String, Option<Vec<u8>>>;

/// Runs `then` at the operation number `at` of the disk. Counts them all.
fn at_operation(dev: &MockBlockDevice, at: usize, then: impl Fn() + Send + Sync + 'static) -> Arc<AtomicUsize> {
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    dev.set_interleave_hook(move |_| {
        if seen.fetch_add(1, Ordering::AcqRel) == at {
            then();
        }
    });
    count
}

/// A disk with files, and what has changed since: a new content, new rights, a new file, one that is gone. Returns the one
/// that is gone, and all that there is before and after.
fn with_changes() -> (Arc<MockBlockDevice>, BlobId, Tree, Tree) {
    let dev = start();
    write_file("/kept", &bytes(1, 3 * BS));
    write_file("/large", &bytes(2, 300 * BS));
    write_file("/gone", &bytes(3, 20 * BS));
    commit();
    let (before, gone) = (tree(), blob_of("/gone"));
    write_file("/kept", &bytes(4, 5 * BS));
    fs_chmod(b"/kept", 0o600, PID).expect("chmod");
    write_file("/large", &bytes(5, 280 * BS));
    fs_unlink(b"/gone", PID).expect("unlink");
    mkdir("/folder");
    write_file("/folder/new", &bytes(6, 10 * BS));
    let after = tree();
    (dev, gone, before, after)
}

fn check(gone: &BlobId, after: &Tree) {
    assert_eq!(&tree(), after);
    assert_store_accounting();
    simulate_reboot();
    assert_eq!(&tree(), after);
    assert_eq!(attributes::get(&blob_of("/kept")).expect("rights").mode & 0o777, 0o600);
    assert!(!disk().has(gone), "the removed file is still there");
    assert_store_accounting();
}

#[test]
fn the_next_save_has_all_that_one_that_was_given_up_had() {
    let mut cuts = 0;
    for at in 0.. {
        let (dev, gone, before, after) = with_changes();
        let (tell, end) = mpsc::channel();
        let tell_fault = tell.clone();
        at_operation(&dev, at, move || {
            tell_fault.send(None).expect("told");
            give_up()
        });
        std::thread::spawn(move || tell.send(Some(save_changes())));
        let is_given_up = end.recv().expect("an end").inspect(|result| assert_eq!(*result, Ok(()))).is_none();
        dev.clear_interleave_hook();
        cuts += usize::from(is_given_up);
        if is_given_up {
            assert!(is_needed());
            // The power goes before the next save: one of the two, as after any other cut.
            let image = dev.snapshot_storage();
            commit();
            check(&gone, &after);
            dev.restore_storage(&image);
            simulate_reboot();
            let now = tree();
            assert!(now == before || now == after, "operation {at}");
            assert_store_accounting();
        } else {
            check(&gone, &after);
        }
        teardown();
        if !is_given_up {
            break;
        }
    }
    assert!(cuts > 5, "{cuts}");
}

/// Another thread was changing what the store knows, and what is read again from the disk replaces it, in the middle of a save.
#[test]
fn a_save_that_finds_another_store_starts_again() {
    for at in 0.. {
        let (dev, gone, _, after) = with_changes();
        let count = at_operation(&dev, at, || {
            disk().cut();
            disk().read_again_if_cut().expect("read again");
        });
        // It may say that it has failed: then the next one does it.
        let result = save_changes();
        dev.clear_interleave_hook();
        assert!(result.is_ok() || is_needed());
        commit();
        check(&gone, &after);
        teardown();
        if count.load(Ordering::Acquire) <= at {
            break;
        }
    }
}
