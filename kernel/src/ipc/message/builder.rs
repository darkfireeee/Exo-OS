// ipc/message/builder.rs — Fluent IPC message builder for Exo-OS
//
// This module implements a builder pattern to assemble IPC messages
// safely and ergonomically. An `IpcMessageBuilder` accumulates metadata
// (flags, source/destination endpoint, type, priority) and inline payload
// in a stack-allocated buffer, then produces an `IpcMessage` ready to be
// transmitted.
//
// RULE MSG-01: no heap allocation. Payload is inline (max MAX_MSG_INLINE).
// RULE MSG-02: the builder is stack-allocated and never boxed.
// RULE MSG-03: build() produces a complete IpcMessage or returns an error.

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Maximum inline payload size in an IpcMessage (bytes).
///
/// Must remain bounded by the SPSC slot (`ipc::core::MAX_MSG_SIZE`) to prevent
/// any silent truncation when a built message subsequently passes through the
/// fast path ring.
pub const MAX_MSG_INLINE: usize = crate::ipc::core::constants::MAX_MSG_SIZE;

const _: () = assert!(
    MAX_MSG_INLINE <= crate::ipc::core::constants::MAX_MSG_SIZE,
    "IpcMessage inline depasse la capacite du ring SPSC"
);
