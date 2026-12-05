//! protocols/ — UEFI protocols used by exo-boot.
//!
//! Each submodule encapsulates a UEFI protocol with ergonomic wrappers,
//! diagnostic logging, and error checking.
//!
//! Implemented protocols:
//!   - `graphics`      : GOP — Graphics Output Protocol (framebuffer)
//!   - `file`          : EFI_FILE_PROTOCOL — FAT32/ESP file reading
//!   - `loaded_image`  : EFI_LOADED_IMAGE — information about the bootloader itself
//!   - `rng`           : EFI_RNG_PROTOCOL — initial entropy (KASLR + CSPRNG)

pub mod file;
pub mod graphics;
pub mod loaded_image;
pub mod rng;
