//! mod.rs — Config module: loading bootloader configuration.
//!
//! Provides `load_config_uefi()` and `load_config_bios()`.
//! In both cases, returns a complete `BootConfig` (defaults if no file).
//!
//! UEFI path: `/EFI/exo-os/exo-boot.cfg` on the active ESP.
//! BIOS path: Hardcoded config (no file reading in real mode).

pub mod defaults;
pub mod parser;

pub use defaults::{BootConfig, ConfigError};

// ─── UEFI loading ────────────────────────────────────────────────────────────

/// Path to the configuration file on the UEFI ESP.
#[cfg(feature = "uefi-boot")]
const UEFI_CONFIG_PATH: &str = "\\EFI\\exo-os\\exo-boot.cfg";

/// Loads configuration from the UEFI ESP.
/// If the file is missing or unreadable, returns the defaults.
///
/// # Safety requirements
/// Called before ExitBootServices — BootServices are active.
#[cfg(feature = "uefi-boot")]
pub fn load_config_uefi(
    bt:           &uefi::table::boot::BootServices,
    image_handle: uefi::Handle,
) -> BootConfig {
    let mut config = BootConfig::default_config();

    // Attempt to load the configuration file via EFI File Protocol
    match crate::uefi::protocols::file::load_file(bt, image_handle, UEFI_CONFIG_PATH) {
        Ok(file_buf) => {
            match parser::parse_config(file_buf.as_bytes(), &mut config) {
                Ok(())  => {}
                Err(_e) => {
                    // Invalid config — use defaults
                    config = BootConfig::default_config();
                }
            }
        }
        Err(_) => {
            // No config file — silent defaults
        }
    }

    // Validate the final configuration
    if config.validate().is_err() {
        config = BootConfig::default_config();
    }

    config
}

// ─── BIOS loading ────────────────────────────────────────────────────────────

/// Returns the default configuration for the BIOS path.
/// In BIOS mode, the configuration is hardcoded at compile time
/// (no file access from long mode without a FAT driver).
#[cfg(feature = "bios-boot")]
pub fn load_config_bios() -> BootConfig {
    BootConfig::default_config_bios()
}

// ─── Common API ──────────────────────────────────────────────────────────────

/// Transparently loads configuration according to the boot path.
///
/// This macro unifies the code in `main.rs`.
#[macro_export]
macro_rules! load_boot_config {
    ($handle:expr) => {{
        #[cfg(feature = "uefi-boot")]
        { $crate::config::load_config_uefi($handle) }
        #[cfg(feature = "bios-boot")]
        { $crate::config::load_config_bios() }
    }};
}
