//! object_store — Persistence of blobs (files, directories, system lists).
//!
//! This layer maintains a `BlobId -> LBA range` mapping to allow
//! reopening/re-reading from disk even after a RAM cache purge.
//!
//! Blocks that a catalog on disk may reference are never written again: a blob is
//! always saved into new blocks (`save_blobs`), then published. A group of blobs is
//! published in one step, so a power cut leaves the whole group or none of it.

mod extents;
mod format;
mod load;
mod persist;
mod read;
mod room;
mod store;
#[cfg(test)]
mod tests;
mod write;
mod zones;

pub use extents::{PersistedBlobMapping, PublishOutcome};
pub(super) use extents::FreeExtent;
pub(crate) use format::has_catalog;
#[cfg(test)]
pub(crate) use format::test_serialize_catalog_v2;
pub(super) use format::{OBJECT_INDEX_ENTRY_SIZE, OBJECT_INDEX_HEADER_SIZE_V2, ParsedCatalog};
pub use load::{contents_salvaged, load_catalog_from_global_disk};
pub(crate) use load::is_ready;
pub use persist::persist_catalog_to_global_disk;
pub(crate) use persist::{maybe_yield_io, resume_pending_zeros, transfer_progress};
#[cfg(test)]
pub(crate) use persist::test_catalog_state;
pub use read::{load_blob_data_if_available, lookup_mapping, mapping_disk_offset, persisted_size};
pub(crate) use read::{
    load_blob_pages_if_available, load_damaged, stored_contents, stored_state, verify_blob,
};
pub(super) use read::read_content;
pub(crate) use room::{could_save, room_for};
pub use store::{OBJECT_STORE, ObjectStore};
#[cfg(test)]
pub(crate) use store::StoreAccountingSnapshot;
pub use write::persist_blob_data_if_disk;
#[cfg(test)]
pub use write::free_blob_mapping;
pub(crate) use write::{
    BlobWrite, WriteTickets, persist_positioned_blob, save_blobs,
};
#[cfg(test)]
pub(crate) use write::persist_blob_data_if_disk_options;
pub(crate) use zones::{is_sb_mirror_end_occupied, is_slot_c_occupied};
#[cfg(test)]
pub(crate) use zones::{DiskGeometry, is_zero_pending_marker, zero_pending_marker_for_lba};
pub(super) use zones::{CatalogCopyLayout, blocks_for, data_lba_start};
