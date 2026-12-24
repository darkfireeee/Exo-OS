// libs/exo-types/src/ipc_msg.rs
//
// File    : libs/exo_types/src/ipc_msg.rs
// Role    : IpcMessage and IpcEndpoint — GI-01 Step 5.
//
// INVARIANTS:
//   - IPC-02   : All types Sized and fixed-size. No &str / Vec / Box.
//   - IPC-03   : IpcMessage.sender_pid populated by the kernel (unforgeable from Ring 3).
//   - IPC-04   : payload max 192B inline. Larger data → SHM handle.
//   - IPC-04   : payload max 192B inline. Larger data -> SHM handle.
//   - CORR-40/45: IpcEndpoint MUST be Copy (compile-time assert).
//
// IpcMessage LAYOUT (200 bytes = canonical userspace envelope):
//   [0]  sender_pid:  u32 — populated by kernel
//   [4]  msg_type:    u32 — protocol discriminant
//   [8]  payload:    [u8;192]
//
// SOURCE OF TRUTH:
//   ExoOS_Architecture_v7.md §1.3, ExoOS_Corrections_06 CORR-17,
//   ExoOS_Corrections_07 CORR-31, GI-01_Types_TCB_SSR.md §5

/// Fixed size of the common `sender_pid + msg_type` header.
pub const IPC_HEADER_SIZE: usize = 8;
/// Serialized size of an ExoOS capability token inside an IPC envelope.
pub const IPC_CAP_TOKEN_SIZE: usize = 20;
/// Number of inline bytes available in the canonical IPC envelope.
pub const IPC_INLINE_PAYLOAD_SIZE: usize = 192;
/// Total size of the canonical IPC envelope.
pub const IPC_ENVELOPE_SIZE: usize = IPC_HEADER_SIZE + IPC_INLINE_PAYLOAD_SIZE;
/// Payload-relative offset of the capability token at the end of the payload.
pub const IPC_CAP_TOKEN_PAYLOAD_OFFSET: usize = IPC_INLINE_PAYLOAD_SIZE - IPC_CAP_TOKEN_SIZE;
/// Envelope-relative offset of the capability token.
pub const IPC_CAP_TOKEN_OFFSET: usize = IPC_HEADER_SIZE + IPC_CAP_TOKEN_PAYLOAD_OFFSET;

/// IPC message — exactly **200 bytes**.
///
/// **LOCKED ABI** — any layout change requires recompiling
/// ALL servers at the same time (single workspace).
///
/// # Payload usage
/// - Data ≤ 192B: inline in `payload`.
/// - Larger data: allocate SHM via `memory_server` and pass a handle in payload.
///
/// # Direct replies
/// Reply via `ipc_send(msg.sender_pid, response)` — `sender_pid` = real PID guaranteed by kernel.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct IpcMessage {
    /// Populated by the kernel — real sender PID (unforgeable from Ring 3). [0] 4B
    pub sender_pid: u32,
    /// Ring 1 protocol discriminant (defined in server's protocol.rs). [4] 4B
    pub msg_type: u32,
    /// Inline data — maximum **192 bytes** (IPC-04). [8] 192B
    pub payload: [u8; IPC_INLINE_PAYLOAD_SIZE],
}

impl Default for IpcMessage {
    #[inline]
    fn default() -> Self {
        Self {
            sender_pid: 0,
            msg_type: 0,
            payload: [0u8; IPC_INLINE_PAYLOAD_SIZE],
        }
    }
}

// Mandatory compile-time ABI assertions (GI-01 §5)
const _: () = assert!(
    core::mem::size_of::<IpcMessage>() == IPC_ENVELOPE_SIZE,
    "IpcMessage doit faire 200B"
);
const _: () = assert!(
    core::mem::offset_of!(IpcMessage, payload) == IPC_HEADER_SIZE,
    "payload doit être à l'offset 8"
);
const _: () = assert!(
    IPC_CAP_TOKEN_OFFSET + IPC_CAP_TOKEN_SIZE == IPC_ENVELOPE_SIZE,
    "ExoCapTokenWire doit terminer l'enveloppe IPC"
);

impl IpcMessage {
    /// Constructs a zeroed IPC envelope.
    #[inline]
    pub const fn zeroed() -> Self {
        IpcMessage {
            sender_pid: 0,
            msg_type: 0,
            payload: [0u8; IPC_INLINE_PAYLOAD_SIZE],
        }
    }

    /// Constructs a request message.
    #[inline]
    pub fn new_request(msg_type: u32) -> Self {
        IpcMessage {
            sender_pid: 0,
            msg_type,
            payload: [0u8; IPC_INLINE_PAYLOAD_SIZE],
        }
    }

    /// Reads a u32 from the payload at the given offset (any endianness, little-endian recommended).
    ///
    /// # Panics
    /// Panics in debug if `offset + 4 > IPC_INLINE_PAYLOAD_SIZE`.
    #[inline]
    pub fn read_u32_le(&self, offset: usize) -> u32 {
        debug_assert!(
            offset + 4 <= IPC_INLINE_PAYLOAD_SIZE,
            "IpcMessage::read_u32_le out of bounds"
        );
        u32::from_le_bytes(self.payload[offset..offset + 4].try_into().unwrap())
    }

    /// Writes a u32 into the payload.
    #[inline]
    pub fn write_u32_le(&mut self, offset: usize, val: u32) {
        debug_assert!(
            offset + 4 <= IPC_INLINE_PAYLOAD_SIZE,
            "IpcMessage::write_u32_le out of bounds"
        );
        self.payload[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
    }

    /// Reads a u64 from the payload.
    #[inline]
    pub fn read_u64_le(&self, offset: usize) -> u64 {
        debug_assert!(
            offset + 8 <= IPC_INLINE_PAYLOAD_SIZE,
            "IpcMessage::read_u64_le out of bounds"
        );
        u64::from_le_bytes(self.payload[offset..offset + 8].try_into().unwrap())
    }

    /// Writes a u64 into the payload.
    #[inline]
    pub fn write_u64_le(&mut self, offset: usize, val: u64) {
        debug_assert!(
            offset + 8 <= IPC_INLINE_PAYLOAD_SIZE,
            "IpcMessage::write_u64_le out of bounds"
        );
        self.payload[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
    }
}

// ─── IpcEndpoint — IPC channel identifier ─────────────────────────────────────

/// IPC endpoint — identifier of a receive channel.
///
/// **CORR-40/45**: Must remain `Copy` for use in ISR arrays
/// without heap allocation. The compile-time assert below guarantees this property.
///
/// ❌ FORBIDDEN: Adding `Arc<T>`, `Box<T>`, or any non-`Copy` field.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct IpcEndpoint {
    /// PID of the channel owner process.
    pub pid: u32,
    /// Channel index in the process's IPC table.
    pub chan_idx: u32,
    /// Anti-stale generation (complementary CORR-17 on the endpoint side).
    pub generation: u32,
    /// [`IpcEndpoint::WELL_KNOWN`] or 0.
    pub flags: u32,
}

impl IpcEndpoint {
    /// `chan_idx` is the whole address of an endpoint registered by `pid`, not one of the
    /// private channels of this process.
    pub const WELL_KNOWN: u32 = 1;

    /// Address of the endpoint for `SYS_IPC_SEND` and `SYS_IPC_RECV`.
    pub const fn address(&self) -> u64 {
        if self.flags & Self::WELL_KNOWN != 0 {
            self.chan_idx as u64
        } else {
            (self.pid as u64) << 32 | self.chan_idx as u64
        }
    }
}

// Copy guarantee — compile-time assertion (CORR-40)
const _: () = assert!(core::mem::size_of::<IpcEndpoint>() == 16);
const fn _assert_copy<T: Copy>() {}
const _: () = _assert_copy::<IpcEndpoint>();
const _: () = _assert_copy::<IpcMessage>();

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_message_layout() {
        assert_eq!(core::mem::size_of::<IpcMessage>(), IPC_ENVELOPE_SIZE);
        assert_eq!(core::mem::offset_of!(IpcMessage, payload), IPC_HEADER_SIZE);
    }

    #[test]
    fn ipc_endpoint_copy() {
        let ep = IpcEndpoint {
            pid: 1,
            chan_idx: 0,
            generation: 5,
            flags: 0,
        };
        let ep2 = ep; // Copy
        assert_eq!(ep.pid, ep2.pid);
    }

    #[test]
    fn a_well_known_endpoint_has_its_own_address() {
        let own = IpcEndpoint { pid: 9, chan_idx: 21, generation: 0, flags: 0 };
        assert_eq!(own.address(), 9 << 32 | 21);
        assert_eq!(IpcEndpoint { flags: IpcEndpoint::WELL_KNOWN, ..own }.address(), 21);
    }

    #[test]
    fn payload_rw() {
        let mut msg = IpcMessage::new_request(0x42);
        msg.write_u64_le(0, 0x1234_5678_9ABC_DEF0);
        assert_eq!(msg.read_u64_le(0), 0x1234_5678_9ABC_DEF0);
    }
}
