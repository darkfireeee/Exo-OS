// kernel/src/ipc/core/types.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// FUNDAMENTAL IPC TYPES — MessageId, ChannelId, EndpointId, Cookie
// (Exo-OS · IPC Layer 2a)
// ═══════════════════════════════════════════════════════════════════════════════
//
// RULE IPC-LAYER: ipc/ resides in Layer 2a.
//   DEPENDS ON: memory/ (Layer 0) + scheduler/ (Layer 1) + security/capability/
//   NEVER IMPORTS: fs/, process/ (Upper layers)
//
// RULE UNSAFE: every unsafe block preceded by // SAFETY:
// RULE NO-ALLOC: this file — zero Vec/Box/Arc (basic types only)
//
// sender_pid contract:
// IPC messages exposed to servers may contain a sender_pid field
// in the first bytes of the payload. This field is untrusted from
// userspace: `SYS_EXO_IPC_SEND` replaces it with the real PID only if
// the caller sets the ABI flag IPC_FLAG_INJECT_SRC_PID. Raw formats whose
// first four bytes are not a sender_pid are therefore no longer corrupted
// by a size heuristic.
// ═══════════════════════════════════════════════════════════════════════════════

use core::fmt;
use core::num::NonZeroU64;
use core::sync::atomic::{AtomicU64, Ordering};


// ─────────────────────────────────────────────────────────────────────────────
// Opaque identifiers — Newtype wrappers around u64
// Value 0 is reserved as "invalid / uninitialized".
// ─────────────────────────────────────────────────────────────────────────────

/// Unique identifier of an IPC message.
/// Monotonically generated, never reused (rollover = panic in debug).
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct MessageId(pub NonZeroU64);

impl MessageId {

    /// Returns the underlying value.
    #[inline(always)]
    pub fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Debug for MessageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MsgId({})", self.0.get())
    }
}

/// Unique identifier of an endpoint (named communication point).
/// An endpoint can accept incoming connections.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct EndpointId(pub NonZeroU64);

impl EndpointId {
    #[inline(always)]
    pub fn new(v: u64) -> Option<Self> {
        NonZeroU64::new(v).map(Self)
    }

    #[inline(always)]
    pub fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Debug for EndpointId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EpId({})", self.0.get())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Thread-safe monotonic generators
// ─────────────────────────────────────────────────────────────────────────────

/// Monotonic identifier generator for messages.
static MSG_ID_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Allocates a unique, monotonic MessageId.
/// Upon rollover (u64 max), system is exhausted — panics in debug.
#[inline]
pub fn alloc_message_id() -> MessageId {
    let v = MSG_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    debug_assert!(v != 0, "MessageId counter rollover — system exhausted");
    // SAFETY: v originates from a fetch_add from 1 — never zero until rollover.
    MessageId(unsafe { NonZeroU64::new_unchecked(v) })
}

// ─────────────────────────────────────────────────────────────────────────────
// IPC results and errors
// ─────────────────────────────────────────────────────────────────────────────

/// IPC errors — exhaustive, no _ catch-all.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum IpcError {
    /// Non-blocking operation on a full queue.
    WouldBlock = 1,
    /// Endpoint not found in registry.
    EndpointNotFound = 2,
    /// Permission denied by capability system.
    PermissionDenied = 4,
    /// Message too large (exceeds MAX_MSG_SIZE).
    MessageTooLarge = 5,
    /// Timeout expired.
    Timeout = 6,
    /// IPC resource exhausted (SHM pool, CapToken, etc.).
    ResourceExhausted = 7,
    /// Already connected.
    AlreadyConnected = 9,
    /// Invalid parameter.
    InvalidParam = 10,
    /// Operation interrupted by signal.
    Interrupted = 12,
    /// Unexpected kernel internal error.
    InternalError = 13,
    /// Channel / connection closed — expressive alias for ChannelClosed.
    Closed = 17,
    /// Resource not found.
    NotFound = 22,
    /// Null endpoint (EndpointId 0) passed to an operation.
    NullEndpoint = 23,
    /// Invalid endpoint (corrupted, deallocated, wrong type).
    InvalidEndpoint = 24,
    /// IPC resources exhausted (full table, empty pool, etc.).
    OutOfResources = 27,
    /// Queue/ring full on push (non-blocking).
    QueueFull = 28,
    /// Queue/ring empty on pop (non-blocking).
    QueueEmpty = 29,
    /// Protocol error (magic/version mismatch, invalid sequence).
    ProtocolError = 30,
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WouldBlock => write!(f, "IPC: opération non bloquante sur file pleine"),
            Self::EndpointNotFound => write!(f, "IPC: endpoint introuvable"),
            Self::PermissionDenied => write!(f, "IPC: accès refusé (capability)"),
            Self::MessageTooLarge => write!(f, "IPC: message trop grand"),
            Self::Timeout => write!(f, "IPC: timeout expiré"),
            Self::ResourceExhausted => write!(f, "IPC: ressource épuisée"),
            Self::AlreadyConnected => write!(f, "IPC: déjà connecté"),
            Self::InvalidParam => write!(f, "IPC: paramètre invalide"),
            Self::Interrupted => write!(f, "IPC: interrompu par signal"),
            Self::InternalError => write!(f, "IPC: erreur interne"),
            Self::Closed => write!(f, "IPC: connexion fermée"),
            Self::NotFound => write!(f, "IPC: ressource introuvable"),
            Self::NullEndpoint => write!(f, "IPC: endpoint nul"),
            Self::InvalidEndpoint => write!(f, "IPC: endpoint invalide"),
            Self::OutOfResources => write!(f, "IPC: ressources épuisées"),
            Self::QueueFull => write!(f, "IPC: file pleine (push refusé)"),
            Self::QueueEmpty => write!(f, "IPC: file vide (pop échoué)"),
            Self::ProtocolError => write!(f, "IPC: erreur de protocole (magic/version)"),
        }
    }
}
