//! Canonical Crypto Server IPC wire structures (`crypto_server` ↔ `exo_shield` / clients).

use crate::ipc::IPC_KERNEL_MAX_MSG_SIZE;
use exo_abi::ExoCapTokenWire;

/// Legacy nominal PID constant. At runtime `crypto_server` receives a dynamic PID from
/// `init_server` (and a new PID on ExoPhoenix cold respawn); clients MUST resolve its live
/// PID via `endpoint_owner_pid(CRYPTO_SERVER_ENDPOINT)` instead of hardcoding this value.
pub const CRYPTO_SERVER_PID: u32 = 5;
pub const CRYPTO_PROTOCOL_VERSION: u8 = 3;
pub const CRYPTO_REQUEST_HEADER_SIZE: usize = 40;
pub const CRYPTO_REQUEST_PAYLOAD_SIZE: usize = 200;
pub const CRYPTO_REPLY_DATA_SIZE: usize = 224;

pub const CRYPTO_DERIVE_KEY: u32 = 0;
pub const CRYPTO_RANDOM: u32 = 1;
pub const CRYPTO_ENCRYPT: u32 = 2;
pub const CRYPTO_DECRYPT: u32 = 3;
pub const CRYPTO_HASH: u32 = 4;
pub const CRYPTO_SIGN: u32 = 5;
pub const CRYPTO_VERIFY: u32 = 6;
pub const CRYPTO_TLS_INIT: u32 = 7;
pub const CRYPTO_TLS_HANDSHAKE: u32 = 8;
pub const CRYPTO_TLS_CLOSE: u32 = 9;
pub const CRYPTO_KEY_REVOKE: u32 = 10;
pub const CRYPTO_KEY_ROTATE: u32 = 11;
pub const CRYPTO_KEY_REVOKE_OWNER: u32 = 12;
pub const CRYPTO_KEY_STATS: u32 = 13;
pub const CRYPTO_TLS_ENCRYPT: u32 = 14;
pub const CRYPTO_TLS_DECRYPT: u32 = 15;
/// Returns the TLS server identity public key held by `crypto_server` (32 bytes).
pub const CRYPTO_TLS_SERVER_PUBKEY: u32 = 16;
/// Signs a TLS 1.3 server `CertificateVerify` input with that key (64-byte Ed25519 signature).
pub const CRYPTO_TLS_SERVER_SIGN: u32 = 17;
pub const PHOENIX_WAKE_ENTROPY: u32 = 255;

pub const CRYPTO_OK: u32 = 0;
pub const CRYPTO_ERR_ARGS: u32 = 1;
pub const CRYPTO_ERR_KEY_INVALID: u32 = 2;
pub const CRYPTO_ERR_AUTH: u32 = 3;
pub const CRYPTO_ERR_CAP: u32 = 4;
pub const CRYPTO_ERR_BUSY: u32 = 5;
pub const CRYPTO_ERR_CRYPTO_FAULT: u32 = 6;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CryptoRequest {
    pub sender_pid: u32,
    pub msg_type: u32,
    pub reply_endpoint: u64,
    pub payload_len: u16,
    pub version: u8,
    pub flags: u8,
    pub cap_token: ExoCapTokenWire,
    pub payload: [u8; CRYPTO_REQUEST_PAYLOAD_SIZE],
}

const _: () = assert!(core::mem::size_of::<CryptoRequest>() <= IPC_KERNEL_MAX_MSG_SIZE);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CryptoReply {
    pub sender_pid: u32,
    pub status: u32,
    pub key_handle: u32,
    pub data_len: u16,
    pub version: u8,
    pub flags: u8,
    pub data: [u8; CRYPTO_REPLY_DATA_SIZE],
}

impl CryptoReply {
    #[inline]
    pub const fn new(status: u32) -> Self {
        Self {
            sender_pid: 0,
            status,
            key_handle: 0,
            data_len: 0,
            version: CRYPTO_PROTOCOL_VERSION,
            flags: 0,
            data: [0u8; CRYPTO_REPLY_DATA_SIZE],
        }
    }

    #[inline]
    pub fn write_data(&mut self, data: &[u8]) {
        let copy_len = data.len().min(self.data.len());
        self.data[..copy_len].copy_from_slice(&data[..copy_len]);
        self.data_len = copy_len as u16;
    }
}

const _: () = assert!(core::mem::size_of::<CryptoReply>() <= IPC_KERNEL_MAX_MSG_SIZE);
