// ipc/rpc/mod.rs — IPC RPC module for Exo-OS

pub mod raw;

// Re-exports: protocol

// Re-exports: timeout — types and functions
// Re-exports: timeout — constants

// Re-exports: server

// Re-exports: raw RPC (call_raw / parse_call / send_reply)
pub use raw::{call_raw_for_pids, call_raw_with_timeout, MAX_CALL_PAYLOAD};

// Re-exports: client
