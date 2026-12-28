//! A machine that starts again with what its disk has, and the power that goes at any moment of a save.

use alloc::sync::Arc;
use alloc::vec::Vec;

use super::support::{install_mock_disk, reset_state, MockBlockDevice, OrderedOp};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::store;
use crate::fs::exofs::syscall::blob_names;
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;

pub(super) fn setup_disk(block_size: u32, blocks: usize) -> Arc<MockBlockDevice> {
    reset_state();
    install_mock_disk(block_size, blocks)
}

pub(super) fn teardown() {
    reset_state();
}

/// Everything that is only in memory is lost.
pub(super) fn reset_ram_state() {
    BLOB_CACHE.forget_everything();
    OBJECT_TABLE.reset_all();
    store::forget();
    blob_names::reset_requested_removals();
    crate::syscall::fs_bridge::forget_ram_state();
    crate::fs::elf_loader_impl::cache::forget_all();
    crate::security::activity::on_disk::forget_all();
}

pub(super) fn simulate_reboot() {
    reset_ram_state();
    boot_recovery_sequence().expect("start");
}

/// Every block of the disk has one use, and only one.
pub(super) fn assert_store_accounting() {
    if let Some(store) = store::mounted().expect("store") {
        store::check_blocks(&store);
    }
}

fn apply_write(img: &mut [u8], lba: u64, data: &[u8], block_size: usize) {
    let off = (lba as usize) * block_size;
    img[off..off + block_size].copy_from_slice(data);
}

/// Starts the machine with each disk that a power cut during `ops` can leave, and calls `verify` with the name of the model:
/// - `model1`: the writes in their order, up to any of them;
/// - `model2`: one of them is cut between two sectors of 512 bytes;
/// - `model3`: the disk has kept any of those that no flush separates. All the choices up to 8 writes, and 200 of them above.
pub(super) fn run_crash_matrix(dev: &MockBlockDevice, initial_disk: &[u8], ops: &[OrderedOp], block_size: usize, mut verify: impl FnMut(&str)) {
    let mut start_with = |disk: &[u8], model: &str| {
        dev.restore_storage(disk);
        simulate_reboot();
        verify(model);
    };
    let mut disk = initial_disk.to_vec();
    start_with(&disk, "model1");
    for op in ops {
        let OrderedOp::Write(lba, data) = op else { continue };
        let at = *lba as usize * block_size;
        for cut in (512..block_size).step_by(512) {
            let mut torn = disk.clone();
            torn[at..at + cut].copy_from_slice(&data[..cut]);
            start_with(&torn, "model2");
        }
        apply_write(&mut disk, *lba, data, block_size);
        start_with(&disk, "model1");
    }
    let mut durable = initial_disk.to_vec();
    let mut random = 0x9E37_79B9_7F4A_7C15u64;
    for interval in ops.split(|op| *op == OrderedOp::Flush) {
        let writes: Vec<(u64, &[u8])> = interval.iter().filter_map(|op| if let OrderedOp::Write(lba, data) = op { Some((*lba, &data[..])) } else { None }).collect();
        let is_small = writes.len() <= 8;
        for turn in 0..if is_small { 1 << writes.len() } else { 200 } {
            let mut some = durable.clone();
            for (i, &(lba, data)) in writes.iter().enumerate() {
                random = random.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                if if is_small { turn >> i & 1 == 1 } else { random >> 63 == 1 } {
                    apply_write(&mut some, lba, data, block_size);
                }
            }
            start_with(&some, "model3");
        }
        writes.iter().for_each(|&(lba, data)| apply_write(&mut durable, lba, data, block_size));
    }
}
