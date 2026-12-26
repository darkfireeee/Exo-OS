//! # fs/exofs/syscall/object_fd/mod.rs — ExoFS file descriptor table (facade)

pub mod entry;
pub mod flags;
mod table;
#[cfg(test)]
pub use table::ObjectFdTable;
pub mod table_inner;
#[cfg(test)]
mod tests;

pub use entry::ObjectFdEntry;
pub use flags as open_flags;
pub use table::{OBJECT_LIFECYCLE_LOCK, OBJECT_TABLE};
