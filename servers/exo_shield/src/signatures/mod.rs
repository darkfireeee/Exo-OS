//! # Signatures Module — Signature Database and Detection Engines
//!
//! Main module for security signature management:
//! - `database`: static signature storage (max 256)
//! - `matcher`: pattern matching (exact, wildcard, fuzzy)
//! - `yara`: YARA-like rule engine
//! - `update`: signed Ed25519 updates with rollback

pub mod database;
pub mod matcher;
pub mod update;
pub mod yara;

/// Initializes all signature sub-modules.
pub fn signatures_init() {
    database::database_init();
    yara::yara_init();
    update::update_init();
}
