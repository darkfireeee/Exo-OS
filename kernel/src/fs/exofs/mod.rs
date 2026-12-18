//! ExoFS — Native Epoch-Journaled File System (Ring 0, `no_std`, ISA-independent core).
//!
//! Hardware adapters (VirtIO-Blk, ATA PIO, Multiboot2 ramdisk, x86 clock/RNG/trace)
//! live outside `exofs/` in `crate::fs::exofs_hal` behind `platform::ExofsPlatform`.

pub mod cache;
pub mod core;
pub mod crypto;
pub mod epoch;
pub mod gc;
mod lifecycle;
pub mod objects;
pub mod path;
pub mod platform;
pub mod posix_bridge;
pub mod recovery;
pub mod storage;
pub mod syscall;

/// Unit tests, integration, fuzz (spec 2.0)
#[cfg(test)]
pub mod test_support;
#[cfg(test)]
pub mod tests;

pub use lifecycle::{
    exofs_init, exofs_register_fs, exofs_shutdown, prepare_mount_device, unlock_encrypted_volume,
};
