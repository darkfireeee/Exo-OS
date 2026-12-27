//! blob_cache — ExoFS raw blob cache (no_std).
//!
//! `BlobCache`: LRU/ARC cache of blob data indexed by `BlobId`.
//! `BLOB_CACHE`: static global instance.
//! Rules: OOM-02, ARITH-02, RECUR-01.

mod cache;
mod entry;
mod eviction;
mod folder;
mod saving;
mod snapshot;
#[cfg(test)]
mod tests;

pub use cache::{BLOB_CACHE, BlobCache};
pub use folder::NameChange;
pub(crate) use entry::{contiguous_buffer, next_content_version};
pub use snapshot::{BlobPageWriter, BlobPieces, BlobSnapshot};
