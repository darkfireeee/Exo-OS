//! blob_cache/ — The contents that are in use, by page.
//!
//! - `entry`  : one content: pages that were read or written, those that still have to be saved, those that the disk has;
//! - `cache`  : all of them, by their number, and which pages leave when there is no room;
//! - `pieces` : what a reader holds;
//! - `folder` : the names of a folder;
//! - `undo`   : a change of names is made as a whole, whatever happens;
//! - `saving` : what a save takes.

mod cache;
mod entry;
mod folder;
mod pieces;
mod saving;
#[cfg(test)]
mod tests;
mod undo;

pub use cache::{BLOB_CACHE, BlobCache};
pub(crate) use entry::contiguous_buffer;
pub use entry::Frozen;
pub use folder::NameChange;
pub use pieces::BlobPieces;
pub use undo::was_undone_for;
