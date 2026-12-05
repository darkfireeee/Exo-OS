//! disk/ — Bootloader disk and partition table access.
//!
//! - `gpt`: real GPT/MBR parsing via the shared `exo-partition` crate
//!   (same code as the kernel) + `EFI_BLOCK_IO_PROTOCOL` adapter.

pub mod gpt;
