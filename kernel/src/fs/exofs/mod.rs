//! ExoFS — Native file system: whole saves, or nothing of them (Ring 0, `no_std`, ISA-independent core).
//!
//! Hardware adapters (VirtIO-Blk, ATA PIO, Multiboot2 ramdisk, x86 clock/RNG/trace)
//! live outside `exofs/` in `crate::fs::exofs_hal` behind `platform::ExofsPlatform`.

pub mod cache;
pub mod core;
mod lifecycle;
pub mod path;
pub mod platform;
pub mod posix_bridge;
pub mod recovery;
pub mod storage;
pub mod store;
pub mod syscall;

/// Unit tests, integration, fuzz (spec 2.0)
#[cfg(test)]
pub mod test_support;
#[cfg(test)]
pub mod tests;

pub use lifecycle::exofs_init;
