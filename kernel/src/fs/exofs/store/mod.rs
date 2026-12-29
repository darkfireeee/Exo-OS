//! store/ — The contents on the disk: any number of them, of any size, each block with its checksum.
//!
//! What a save writes is what has changed, never the rest. New blocks first, that nothing refers to yet; then one group of
//! records at the end of the log, that makes all of them real in one step. After a power cut the disk has the whole save, or
//! nothing of it. When the log is nearly full, all that it says is written in a new checkpoint, and it starts again.
//!
//! Blocks that the disk may still refer to are never written: they are free once the save that has left them is there to stay.

mod checkpoint;
mod content;
mod convert;
mod disk;
mod engine;
mod format;
mod load;
mod mounted;
mod page;
mod past;
mod salvage;
mod space;
#[cfg(test)]
mod tests;
mod versions;

pub use content::{blocks_to_write, Room, Unsaved};
pub use disk::{pause, progress};
pub use engine::{Change, Save, Store};
pub use mounted::{has, is_on, is_ready, mounted, read_again_if_cut, saved_content, sequence};
#[cfg(test)]
pub use mounted::forget;
#[cfg(test)]
pub(crate) use tests::check_blocks;
pub use format::BLOCK;
#[cfg(any(test, feature = "phoenix-fault-injection"))]
pub use load::a_torn_root_is_left_out;
pub use page::Page;
pub use past::Point;
pub use versions::point_of;
