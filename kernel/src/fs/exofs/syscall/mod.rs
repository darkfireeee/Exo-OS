//! mod.rs — ExoFS syscalls (SYS 500–520) wiring facade.

pub(crate) mod attributes;
pub(crate) mod blob_load;
pub(crate) mod blob_names;
mod catalog_salvage;
pub mod epoch_commit;
pub mod object_fd;
pub mod object_store;
pub(crate) mod path_resolve;
pub(crate) mod task_lock;
pub mod validation;
