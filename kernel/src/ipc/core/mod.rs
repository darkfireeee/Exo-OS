// kernel/src/ipc/core/mod.rs
//
// IPC core module — fundamental types and constants.

pub mod constants;
pub mod types;

pub use constants::*;
pub use types::{alloc_message_id, IpcError, MessageId};
