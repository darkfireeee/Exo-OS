//! mod.rs — ExoFS syscalls (SYS 500–520) wiring facade.

pub(crate) mod attributes;
pub(crate) mod blob_load;
pub(crate) mod blob_names;
pub mod object_fd;
pub(crate) mod path_resolve;
pub(crate) mod points;
pub mod saving;
pub(crate) mod task_lock;
pub mod validation;
