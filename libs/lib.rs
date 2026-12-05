// libs/lib.rs
// Entry point for libraries shared between kernel and userland
#![no_std]

// Re-exports of the core libraries
pub use exo_crypto::ChaCha20;
pub use exo_ipc::{Channel, Message};
pub use exo_types::{Capability, ExoError, PhysAddr, Result, VirtAddr};

// Versioning
pub const EXO_LIBS_VERSION: &str = "0.3.0-alpha";