// ipc/channel/mod.rs — Root module for IPC channels for Exo-OS
//
// This module groups all available channel types:
//   - SyncChannel      : rendezvous (sender blocked until reception)
//   - AsyncChannel     : non-blocking with waker notification
//   - MpmcChannel      : multi-producer / multi-consumer lock-free
//   - BroadcastChannel : one-to-many broadcast (pub/sub)
//   - TypedChannel<T>  : generic typed channel (T: Copy)
//   - StreamChannel    : zero-copy streaming for large volumes

pub mod raw;

// ---------------------------------------------------------------------------
// Re-exports
// ---------------------------------------------------------------------------

// Raw channel (raw mailbox) — syscall <-> IPC bridge

// Synchronous channel (rendezvous)

// Asynchronous channel

// MPMC channel

// Broadcast channel

// Generic typed channel

// Streaming channel
