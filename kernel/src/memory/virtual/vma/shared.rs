//! Pages that several processes have: `mmap(MAP_SHARED | MAP_ANONYMOUS)`.
//!
//! Each area that shows some of them keeps the whole object, and the last one gives the pages back. The entries of
//! the tables that lead to them are pinned: they never free anything by themselves.

use alloc::collections::BTreeMap;
use spin::Mutex;

use crate::memory::core::{AllocFlags, Frame};
use crate::memory::physical::allocator::buddy;

#[derive(Default)]
pub struct SharedPages(Mutex<BTreeMap<u64, Frame>>);

impl SharedPages {
    /// The page number `index`, full of zeros if nobody has used it yet. `None`: no memory.
    pub fn page(&self, index: u64) -> Option<Frame> {
        let mut pages = self.0.lock();
        if let Some(frame) = pages.get(&index) {
            return Some(*frame);
        }
        let frame = buddy::alloc_pages(0, AllocFlags::ZEROED).ok()?;
        pages.insert(index, frame);
        Some(frame)
    }

    /// How many pages somebody has used.
    pub fn used(&self) -> u64 {
        self.0.lock().len() as u64
    }
}

impl Drop for SharedPages {
    fn drop(&mut self) {
        for frame in self.0.lock().values() {
            // The area that kept them was the last one, and no processor has its addresses any more.
            let _ = buddy::free_pages(*frame, 0);
        }
    }
}
