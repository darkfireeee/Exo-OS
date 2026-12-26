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

/// Maximum size of an inline message in the ring (physical copy).
/// 240 bytes = 256 - 16 (header) -> 1 slot fits in 4 cache lines.
/// Messages > 240 bytes must take the zero-copy SHM path.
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
    "l'enveloppe IPC ABI doit tenir dans un slot SPSC"
);
const _: () = assert!(
    ABI_IPC_ENVELOPE_SIZE == 200,
    "l'enveloppe IPC ABI v0.2 doit faire 200 octets"
);
const _: () = assert!(
    IPC_CAP_TOKEN_OFFSET + IPC_CAP_TOKEN_SIZE == ABI_IPC_ENVELOPE_SIZE,
    "le jeton de capabilite doit terminer l'enveloppe IPC ABI"
);

/// Message header size (MessageHeader in the ring).
/// 16 bytes: msg_id(8) + flags(4) + len(2) + pad(2).
pub const MSG_HEADER_SIZE: usize = 16;

/// Total size of a ring slot = header + payload.
/// 240 + 16 = 256 bytes = 4 cache lines of 64 bytes.
pub const RING_SLOT_SIZE: usize = MSG_HEADER_SIZE + MAX_MSG_SIZE;

// ─────────────────────────────────────────────────────────────────────────────
// Ring sizing
// ─────────────────────────────────────────────────────────────────────────────

/// Number of slots in a standard ring (SPSC/MPMC).
/// Power of 2 — mod mask = RING_SIZE - 1.
/// 16 slots are sufficient for the fast path; large volumes pass
/// through the zero-copy SHM ring (no inline copy in slots).
pub const RING_SIZE: usize = 16;

/// Modulo mask for a ring of RING_SIZE slots.
/// N/A if RING_SIZE is not a power of 2 (statically verified).
pub const RING_MASK: usize = RING_SIZE - 1;

const _RING_SIZE_IS_POW2: () = assert!(
    RING_SIZE.is_power_of_two(),
    "RING_SIZE doit être une puissance de 2"
);

// ─────────────────────────────────────────────────────────────────────────────
// Shared Memory
// ─────────────────────────────────────────────────────────────────────────────

/// Number of pre-allocated pages in the SHM pool.
/// 256 pages × 4096 bytes = 1 MiB reserved at boot.
pub const SHM_POOL_PAGES: usize = 256;

// ─────────────────────────────────────────────────────────────────────────────
// Endpoints and channels
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of endpoints in the global registry.
pub use crate::arch::constants::MAX_ENDPOINTS;

/// Maximum length of an endpoint name (ASCII, null-terminated in registry).
pub const MAX_ENDPOINT_NAME_LEN: usize = 64;
