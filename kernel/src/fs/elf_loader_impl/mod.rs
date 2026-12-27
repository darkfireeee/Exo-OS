//! # kernel/src/fs/elf_loader_impl/mod.rs
//!
//! Modular implementation of `ElfLoader` backed by ExoFS:
//! - `loader`   : `ExoFsElfLoader` (`ElfLoader`) & `EXO_ELF_LOADER`
//! - `trace`    : Tracing and port 0xE9 diagnostic primitives
//! - `registry` : What the parts of the loader tell each other
//! - `parser`   : ELF headers and Program Headers decoding and validation
//! - `image`    : Segment and VMA installation in the address space
//! - `stack`    : Initial SysV user stack construction and argument passing
//! - `cache`    : The content of the programs, those that run and those read lately

pub mod cache;
pub mod image;
pub mod loader;
pub mod parser;
pub mod registry;
pub mod stack;
pub mod trace;
#[cfg(test)]
mod tests;

pub use loader::EXO_ELF_LOADER;
