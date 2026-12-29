//! Pages that several processes have: `mmap(MAP_SHARED | MAP_ANONYMOUS)`.
//!
//! Each area that shows some of them keeps the whole object, and the last one gives the pages back. The entries of
//! the tables that lead to them are pinned: they never free anything by themselves.

use alloc::collections::btree_map::{BTreeMap, Entry};
use alloc::sync::Arc;
use spin::Mutex;

use crate::memory::core::Frame;
use crate::memory::physical::allocator::buddy;

#[derive(Default)]
pub struct SharedPages(Mutex<BTreeMap<u64, Frame>>);

impl SharedPages {
    /// The page number `index`. If nobody has used it yet, `give` provides it, full of zeros: it says no when
    /// only the pages of the kernel are left. `None`: no memory.
    pub fn page(&self, index: u64, give: impl FnOnce() -> Option<Frame>) -> Option<Frame> {
        if let Some(frame) = self.0.lock().get(&index) {
            return Some(*frame);
        }
        // Not under the lock: to find a page, the kernel may count what each program holds, this one too.
        let new = give()?;
        match self.0.lock().entry(index) {
            Entry::Vacant(place) => Some(*place.insert(new)),
            Entry::Occupied(there) => {
                let _is_back = buddy::free_pages(new, 0).is_ok();
                Some(*there.get())
            }
        }
    }

    /// An area leaves these pages. The last one gives them back, and calls `pause` now and then.
    pub fn leave(this: Arc<Self>, pause: &dyn Fn()) {
        const PIECE: usize = 512;
        let Some(last) = Arc::into_inner(this) else { return };
        let pages = core::mem::take(&mut *last.0.lock());
        for (i, frame) in pages.into_values().enumerate() {
            // As in `drop`.
            let _ = buddy::free_pages(frame, 0);
            if i % PIECE == PIECE - 1 {
                pause();
            }
        }
    }

    /// Pages that are those of nobody else yet, with their numbers.
    pub fn from_pages(pages: impl Iterator<Item = (u64, Frame)>) -> Self {
        Self(Mutex::new(pages.collect()))
    }

    /// Gives the number and the frame of each page that somebody has used.
    pub fn each(&self, see: &mut dyn FnMut(u64, Frame)) {
        self.0.lock().iter().for_each(|(&index, &frame)| see(index, frame));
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
