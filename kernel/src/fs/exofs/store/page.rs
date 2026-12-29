//! One block of a content in memory, shared by whoever needs it: the programs that read it, the save that writes it.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::ops::Deref;

use super::format::{Bytes, BLOCK};
use crate::fs::exofs::core::{ExofsError, ExofsResult};

#[repr(C, align(4096))]
struct Aligned(Bytes);

/// 4 KiB at the start of a page of the memory. Nobody changes it while somebody else has it.
#[derive(Clone)]
pub struct Page(Arc<Box<Aligned>>);

impl Page {
    /// `piece` at `from`, and what `former` has around it, or zeros. Fails without stopping the kernel when memory runs out.
    pub fn with(former: Option<&Page>, from: usize, piece: &[u8]) -> ExofsResult<Self> {
        let end = from.checked_add(piece.len()).filter(|&end| end <= BLOCK).ok_or(ExofsError::InvalidArgument)?;
        let mut page = Box::<Aligned>::try_new_uninit().map_err(|_| ExofsError::NoMemory)?;
        let place = page.as_mut_ptr().cast::<u8>();
        // SAFETY: `place` is a page that nobody else has. The three parts, all inside of it, write each of its bytes once:
        // `0..from`, `from..end` and `end..BLOCK`.
        let page = unsafe {
            place.add(from).copy_from_nonoverlapping(piece.as_ptr(), piece.len());
            match former {
                Some(former) => {
                    place.copy_from_nonoverlapping(former.as_ptr(), from);
                    place.add(end).copy_from_nonoverlapping(former.as_ptr().add(end), BLOCK - end);
                }
                None => {
                    place.write_bytes(0, from);
                    place.add(end).write_bytes(0, BLOCK - end);
                }
            }
            page.assume_init()
        };
        Arc::try_new(page).map(Self).map_err(|_| ExofsError::NoMemory)
    }

    /// The page that is there.
    ///
    /// # Safety
    /// A whole page, that the memory of the kernel would give for a [`Page`], and that nobody else has.
    pub unsafe fn of(place: *mut u8) -> ExofsResult<Self> {
        // SAFETY: caller's contract: same size, same alignment, and any bytes are bytes.
        let page = unsafe { Box::from_raw(place.cast::<Aligned>()) };
        Arc::try_new(page).map(Self).map_err(|_| ExofsError::NoMemory)
    }

    /// Its bytes, to change them. `None` if somebody else has it.
    pub fn alone(&mut self) -> Option<&mut Bytes> {
        Arc::get_mut(&mut self.0).map(|page| &mut page.0)
    }

    /// True if this is the same page, not one with the same bytes.
    pub fn is(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Deref for Page {
    type Target = Bytes;

    fn deref(&self) -> &Bytes {
        &self.0.0
    }
}
