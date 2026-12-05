//! # Settings — Modular settings center conforming to ExoOS v0 specification (§1).

mod appearance;
mod input_locale;
mod shell;
mod system_sec;

pub use shell::{SettingsApp, SettingsCategory, SystemConfig};
