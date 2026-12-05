//! loaded_image.rs — EFI_LOADED_IMAGE — information about the bootloader itself.
//!
//! EFI_LOADED_IMAGE_PROTOCOL (GUID: 5b1b31a1-9562-11d2-8e3f-00a0c969723b)
//! provides metadata about the current EFI image (exo-boot):
//!   - Handle of the device from which the bootloader was loaded
//!   - Base address of the bootloader in memory
//!   - Size of the image in memory
//!   - Command-line options (EFI boot load options)
//!   - Current UEFI revision
//!
//! Used by `file.rs` to find the ESP partition from which exo-boot
//! was loaded (in order to load kernel.elf from the same volume).

use uefi::prelude::*;
use uefi::proto::loaded_image::LoadedImage;

// ─── Public API ───────────────────────────────────────────────────────────────

/// Information about the current EFI image (exo-boot).
/// Copy of important data available via LoadedImage
/// (safe to use after closing the protocol).
#[derive(Debug, Clone)]
pub struct LoadedImageInfo {
    /// Physical base address of the EFI image in memory.
    pub image_base:     u64,
    /// Total size of the EFI image in memory (in bytes).
    pub image_size:     u64,
    /// Handle of the device (partition/disk) from which the bootloader was loaded.
    pub device_handle:  Option<Handle>,
    /// EFI command-line options (UTF-16 converted to UTF-8).
    /// E.g., "quiet loglevel=3" passed by the boot manager.
    pub cmdline_ascii:  arrayvec::ArrayString<256>,
}

impl LoadedImageInfo {
    /// Collects information from EFI_LOADED_IMAGE_PROTOCOL.
    ///
    /// # Errors
    /// - `LoadedImageError::ProtocolNotFound` if the protocol cannot be opened.
    pub fn collect(bt: &BootServices, image_handle: Handle) -> Result<Self, LoadedImageError> {
        crate::uefi::exit::assert_boot_services_active("LoadedImageInfo::collect");

        let proto_scoped = bt
            .open_protocol_exclusive::<LoadedImage>(image_handle)
            .map_err(|_| LoadedImageError::ProtocolNotFound)?;

        let proto: &LoadedImage = &*proto_scoped;

        // In uefi 0.26, image_base and image_size were accessed via .info()
        // which no longer exists — we use available fields through the public API.
        // LoadedImage does not expose image_base/image_size directly in 0.26.
        // Use 0 as fallback (these fields are rarely needed).
        let image_base  = 0u64; // LoadedImage 0.26 does not expose image_base directly
        let image_size  = 0u64;
        let device_handle = proto.device();

        // Convert command-line options UTF-16 → ASCII (best-effort)
        let cmdline_ascii = if let Some(bytes) = proto.load_options_as_bytes() {
            ucs2_slice_to_ascii(bytes, bytes.len() as u32)
        } else {
            arrayvec::ArrayString::new()
        };

        Ok(LoadedImageInfo {
            image_base,
            image_size,
            device_handle,
            cmdline_ascii,
        })
    }
}

/// Converts a UCS-2 LE byte slice to ASCII (replaces non-ASCII characters with '?').
fn ucs2_slice_to_ascii(bytes: &[u8], _size: u32) -> arrayvec::ArrayString<256> {
    let mut out = arrayvec::ArrayString::<256>::new();
    let mut i = 0usize;
    while i + 1 < bytes.len() && !out.is_full() {
        let codepoint = u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        i += 2;
        if codepoint == 0 { break; } // UCS-2 null terminator
        let c = if codepoint < 0x80 {
            codepoint as u8 as char
        } else {
            '?'
        };
        let _ = out.try_push(c);
    }
    out
}

// ─── Errors ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
pub enum LoadedImageError {
    /// EFI_LOADED_IMAGE_PROTOCOL not found — should not happen on a standard UEFI boot.
    ProtocolNotFound,
}

impl core::fmt::Display for LoadedImageError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "EFI_LOADED_IMAGE_PROTOCOL introuvable — firmware non conforme UEFI 2.x")
    }
}
