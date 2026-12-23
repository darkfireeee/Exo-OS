//! defaults.rs — Default bootloader configuration.
//!
//! `BootConfig` = configuration struct parsed from `exo-boot.cfg`.
//! If the file is missing, the default values are safe and functional.
//!
//! RULE: No allocation — all strings use `arrayvec`.

use arrayvec::ArrayString;

/// Maximum length of a file path.
const MAX_PATH_LEN: usize = 256;

/// Exo-OS bootloader configuration.
///
/// Loaded from `/EFI/exo-os/exo-boot.cfg` (UEFI)
/// or from the BIOS configuration sector.
#[derive(Debug, Clone)]
pub struct BootConfig {
    /// Path to the ELF kernel (relative to the ESP root or BIOS disk).
    pub kernel_path:           ArrayString<MAX_PATH_LEN>,
    /// KASLR enabled (recommended in production, can be disabled for debugging).
    pub kaslr_enabled:         bool,
    /// An unsigned kernel is refused. `false` only has an effect without UEFI Secure Boot.
    pub secure_boot_required:  bool,
    /// Delay before loading (in seconds, 0 = immediate).
    pub boot_delay_secs:       u32,
    /// Splash screen display duration (in milliseconds).
    pub splash_delay_ms:       u32,
    /// Preferred resolution: width (0 = auto).
    pub preferred_width:       u32,
    /// Preferred resolution: height (0 = auto).
    pub preferred_height:      u32,
    /// Verbose mode (detailed log on ConOut + framebuffer).
    pub verbose:               bool,
    /// Serial debug output (COM1 @ 115200 baud).
    pub serial_debug:          bool,
}

impl BootConfig {
    /// Creates a configuration with safe default values.
    pub fn default_config() -> Self {
        let mut kernel_path = ArrayString::new();
        // Default kernel path on the UEFI ESP
        let _ = kernel_path.try_push_str("/EFI/exo-os/kernel.elf");

        Self {
            kernel_path,
            kaslr_enabled:         true,   // Enabled by default (security)
            secure_boot_required:  true,   // Unsigned kernels refused unless exo-boot.cfg says so
            boot_delay_secs:       0,      // Immediate boot
            splash_delay_ms:       1500,   // 1.5s splash screen
            preferred_width:       0,      // Auto (GOP selects the best mode)
            preferred_height:      0,
            verbose:               false,
            serial_debug:          false,
        }
    }

    /// Creates a configuration for the BIOS path.
    pub fn default_config_bios() -> Self {
        let mut cfg = Self::default_config();
        // In BIOS mode, the kernel is at a fixed offset on disk
        cfg.kernel_path.clear();
        let _ = cfg.kernel_path.try_push_str("kernel.elf");
        cfg
    }

    /// Returns the kernel path as `&str`.
    pub fn kernel_path_str(&self) -> &str {
        self.kernel_path.as_str()
    }

    /// Validates configuration consistency.
    /// Returns `Err` if inconsistent values are detected.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.kernel_path.is_empty() {
            return Err(ConfigError::MissingKernelPath);
        }
        if self.boot_delay_secs > 60 {
            return Err(ConfigError::InvalidValue {
                key: "boot_delay",
                reason: "Valeur > 60 secondes",
            });
        }
        Ok(())
    }
}

// ─── Errors ───────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum ConfigError {
    MissingKernelPath,
    InvalidValue { key: &'static str, reason: &'static str },
    ParseError   { line: u32, reason: &'static str },
    PathTooLong  { len: usize },
}

impl core::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::MissingKernelPath =>
                write!(f, "kernel_path manquant dans la configuration"),
            Self::InvalidValue { key, reason } =>
                write!(f, "Valeur invalide pour '{}' : {}", key, reason),
            Self::ParseError { line, reason } =>
                write!(f, "Erreur parse ligne {} : {}", line, reason),
            Self::PathTooLong { len } =>
                write!(f, "Chemin trop long : {} > {}", len, MAX_PATH_LEN),
        }
    }
}
