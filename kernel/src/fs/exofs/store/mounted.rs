//! The store of the disk that the system uses.

use alloc::sync::Arc;
use alloc::vec::Vec;

use super::engine::Store;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use crate::fs::exofs::storage::virtio_adapter;
use crate::scheduler::sync::spinlock::SpinLock;

enum Mounted {
    NotYet,
    /// The disk could not be read: nothing is written on it.
    Refused,
    Yes(Arc<Store>),
}

static MOUNTED: SpinLock<Mounted> = SpinLock::new(Mounted::NotYet);

/// `None` without a disk: files then live in memory. `InvalidState` if its content could not be read.
pub fn mounted() -> ExofsResult<Option<Arc<Store>>> {
    match &*MOUNTED.lock() {
        Mounted::Yes(store) => return Ok(Some(store.clone())),
        Mounted::Refused => return Err(ExofsError::InvalidState),
        Mounted::NotYet => {}
    }
    let Some(device) = virtio_adapter::current_global_disk() else { return Ok(None) };
    // Not under the lock: this reads the disk.
    let opened = Store::open(device).inspect(crate::exophoenix::heritage::save_on);
    let mut mounted = MOUNTED.lock();
    if let Mounted::Yes(store) = &*mounted {
        return Ok(Some(store.clone()));
    }
    match opened {
        Ok(store) => {
            let store = Arc::new(store);
            *mounted = Mounted::Yes(store.clone());
            Ok(Some(store))
        }
        Err(error) => {
            *mounted = Mounted::Refused;
            Err(error)
        }
    }
}

/// The number of the last save that the disk has. `None` without a disk, or if nobody has read it yet.
pub fn sequence() -> Option<u64> {
    match &*MOUNTED.lock() {
        Mounted::Yes(store) => Some(store.sequence()),
        _ => None,
    }
}

/// True if [`mounted`] has nothing to read from the disk any more.
pub fn is_ready() -> bool {
    matches!(*MOUNTED.lock(), Mounted::Yes(_)) || !virtio_adapter::has_global_disk()
}

/// After a fault of the kernel, by the thread whose work was given up. Without it, the next save does it.
pub fn read_again_if_cut() -> ExofsResult<()> {
    let store = match &*MOUNTED.lock() {
        Mounted::Yes(store) => store.clone(),
        _ => return Ok(()),
    };
    store.read_again_if_cut()
}

/// True if the disk has this content, whatever the memory has.
pub fn has(blob: &BlobId) -> ExofsResult<bool> {
    Ok(mounted()?.is_some_and(|store| store.has(blob)))
}

/// A content as the disk has it, in one piece. See [`Store::read_all`].
pub fn saved_content(blob: &BlobId) -> ExofsResult<Option<Vec<u8>>> {
    mounted()?.map_or(Ok(None), |store| store.read_all(blob))
}

/// True if there is a store on this disk, of this system or of the one before.
pub fn is_on(device: Arc<dyn BlockDevice>) -> ExofsResult<bool> {
    super::load::is_ours(&super::disk::Disk::new(device)?)
}

/// As when the machine starts.
#[cfg(test)]
pub fn forget() {
    *MOUNTED.lock() = Mounted::NotYet;
}
