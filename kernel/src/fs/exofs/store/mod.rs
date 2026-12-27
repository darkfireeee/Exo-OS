//! store/ — The contents on the disk: any number of them, of any size, each block with its checksum.
//!
//! What a save writes is what has changed, never the rest. New blocks first, that nothing refers to yet; then one group of
//! records at the end of the log, that makes all of them real in one step. After a power cut the disk has the whole save, or
//! nothing of it. When the log is nearly full, all that it says is written in a new checkpoint, and it starts again.
//!
//! Blocks that the disk may still refer to are never written: they are free once the save that has left them is there to stay.

mod disk;
mod engine;
mod format;
mod load;
mod page;
mod space;
#[cfg(test)]
mod tests;

pub use engine::{Change, Save, Store};
pub use format::BLOCK;
pub use page::Page;
