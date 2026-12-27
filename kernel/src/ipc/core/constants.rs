// kernel/src/ipc/core/constants.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// GLOBAL IPC CONSTANTS
// (Exo-OS · IPC Layer 2a)
// ═══════════════════════════════════════════════════════════════════════════════
//
// All sizing constants for IPC are centralized here.
// Any modification must be accompanied by an update of the impact
// comment and validation of the SHM pool memory budget.
// ═══════════════════════════════════════════════════════════════════════════════

// ─────────────────────────────────────────────────────────────────────────────
// Message constraints
// ─────────────────────────────────────────────────────────────────────────────

/// Largest message. More than that goes through shared memory.
pub use crate::arch::constants::MAX_MSG_SIZE;

/// Payload size in the Ring1 ABI envelope (`syscall_abi::IpcMessage`).
/// Ring1 servers use 8 bytes of header (`sender_pid`, `msg_type`)
/// and 192 bytes of payload, i.e., 200 bytes per userspace envelope.
/// The kernel also accepts raw messages up to `MAX_MSG_SIZE`; if the
/// receiver provides a buffer smaller than the message at head of queue,
/// `recv_raw` returns `MessageTooLarge` without consuming or truncating the message.
pub const ABI_IPC_HEADER_SIZE: usize = 8;
pub const ABI_IPC_CAP_TOKEN_SIZE: usize = 20;
pub const ABI_IPC_PAYLOAD_SIZE: usize = 192;
pub const ABI_IPC_ENVELOPE_SIZE: usize = ABI_IPC_HEADER_SIZE + ABI_IPC_PAYLOAD_SIZE;
pub const IPC_CAP_TOKEN_PAYLOAD_OFFSET: usize = ABI_IPC_PAYLOAD_SIZE - ABI_IPC_CAP_TOKEN_SIZE;
pub const IPC_CAP_TOKEN_OFFSET: usize = ABI_IPC_HEADER_SIZE + IPC_CAP_TOKEN_PAYLOAD_OFFSET;
pub const IPC_CAP_TOKEN_SIZE: usize = ABI_IPC_CAP_TOKEN_SIZE;

const _: () = assert!(
    ABI_IPC_ENVELOPE_SIZE <= MAX_MSG_SIZE,
    "l'enveloppe IPC ABI doit tenir dans un message"
);
const _: () = assert!(
    ABI_IPC_ENVELOPE_SIZE == 200,
    "l'enveloppe IPC ABI v0.2 doit faire 200 octets"
);
const _: () = assert!(
    IPC_CAP_TOKEN_OFFSET + IPC_CAP_TOKEN_SIZE == ABI_IPC_ENVELOPE_SIZE,
    "le jeton de capabilite doit terminer l'enveloppe IPC ABI"
);

// ─────────────────────────────────────────────────────────────────────────────
// Endpoints and channels
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of endpoints in the global registry.
pub use crate::arch::constants::MAX_ENDPOINTS;

/// Maximum length of an endpoint name (ASCII, null-terminated in registry).
pub const MAX_ENDPOINT_NAME_LEN: usize = 64;
