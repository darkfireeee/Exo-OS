//! The places of the roots are damaged: a copy of the last one is at the start of each checkpoint, somewhere on the disk.

use alloc::vec::Vec;

use super::disk::Disk;
use super::engine::nth;
use super::format::{open_checkpoint, Bytes, Root, Secret, BLOCK};
use crate::fs::exofs::core::{ExofsError, ExofsResult};

/// Reads the whole disk for the newest root whose checkpoint is good. `secret`: that of the disk, if something still says it.
/// Without it, the roots that are found have to agree: a file could have been made to look like one.
pub(super) fn find_root(disk: &Disk, secret: Option<Secret>) -> ExofsResult<Option<Root>> {
    const AT_ONCE: usize = 64;
    crate::arch::x86_64::terminal::debug_write(b"exofs: the root of the disk is damaged, looking for its copy\n");
    let mut found: Vec<Root> = Vec::new();
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(AT_ONCE * BLOCK).map_err(|_| ExofsError::NoMemory)?;
    let mut start = 0;
    while start < disk.blocks() {
        let count = (AT_ONCE as u64).min(disk.blocks() - start) as usize;
        bytes.resize(count * BLOCK, 0);
        let is_read = disk.read(start, &mut bytes).is_ok();
        for (i, block) in bytes.as_chunks::<BLOCK>().0.iter().enumerate() {
            // One block that cannot be read does not hide the others.
            let own = if is_read { None } else { disk.read_one(start + i as u64).ok() };
            let block = if is_read { Some(block) } else { own.as_deref() };
            let is_here = |root: &Root| root.checkpoint.iter().any(|runs| runs.first().is_some_and(|run| run.start == start + i as u64));
            let root = block.and_then(Root::read).filter(|root| is_here(root) && secret.is_none_or(|secret| secret == root.secret));
            if let Some(root) = root.filter(|root| !found.contains(root)) {
                found.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                found.push(root);
            }
        }
        start += count as u64;
    }
    if found.windows(2).any(|two| two[0].secret != two[1].secret) {
        return Err(ExofsError::CorruptedStructure);
    }
    found.sort_by_key(|root| (root.generation, root.sequence));
    // The checkpoints before the last one may be there too, and what they say may have been written over.
    let last = found.iter().rposition(|root| is_whole(disk, root)).or(found.len().checked_sub(1));
    Ok(last.map(|last| found.swap_remove(last)))
}

/// True if each block of its checkpoint is good in one of the copies.
fn is_whole(disk: &Disk, root: &Root) -> bool {
    let is_good = |place: Option<u64>, index: u64| {
        let block = place.and_then(|place| disk.read_one(place).ok());
        block.is_some_and(|block: alloc::boxed::Box<Bytes>| open_checkpoint(&block, root.generation, index, &mut |_| Ok(())).is_ok())
    };
    (1..root.checkpoint_blocks).all(|index| root.checkpoint.iter().any(|runs| is_good(nth(runs, index), index)))
}
