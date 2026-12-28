// Layer 3: File system
// Ring 0, no_std
//
// fs/ is the highest layer of the kernel — depends on memory/, scheduler/,
// process/, security/. Initialized in Phase 7 of kernel_init().

pub mod elf_loader_impl;
/// ExoFS — native Exo-OS file system (a log and checkpoints, ISA-independent core)
pub mod exofs;
/// ExoFS hardware & platform adapters (VirtIO-Blk, ATA PIO, Multiboot2 ramdisk, x86 clock/RNG/trace)
pub mod exofs_hal;
