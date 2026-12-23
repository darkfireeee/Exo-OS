//! wire.rs — IPC request/response format, validation, and secure memory wiping utilities.

use core::sync::atomic::Ordering;
use exo_syscall_abi as syscall;

use crate::keystore::KEY_SIZE;

pub use syscall::{
    CryptoReply, CryptoRequest, CRYPTO_DECRYPT, CRYPTO_DERIVE_KEY, CRYPTO_ENCRYPT, CRYPTO_ERR_ARGS,
    CRYPTO_ERR_AUTH, CRYPTO_ERR_BUSY, CRYPTO_ERR_CAP, CRYPTO_ERR_CRYPTO_FAULT,
    CRYPTO_ERR_KEY_INVALID, CRYPTO_HASH, CRYPTO_KEY_REVOKE, CRYPTO_KEY_REVOKE_OWNER,
    CRYPTO_KEY_ROTATE, CRYPTO_KEY_STATS, CRYPTO_OK, CRYPTO_PROTOCOL_VERSION, CRYPTO_RANDOM,
    CRYPTO_REPLY_DATA_SIZE, CRYPTO_REQUEST_HEADER_SIZE, CRYPTO_REQUEST_PAYLOAD_SIZE,
    CRYPTO_SERVER_ENDPOINT, CRYPTO_SERVER_PID, CRYPTO_SIGN, CRYPTO_TLS_CLOSE, CRYPTO_TLS_DECRYPT,
    CRYPTO_TLS_ENCRYPT, CRYPTO_TLS_HANDSHAKE, CRYPTO_TLS_INIT, CRYPTO_TLS_SERVER_PUBKEY,
    CRYPTO_TLS_SERVER_SIGN, CRYPTO_VERIFY, ETIMEDOUT, IPC_FLAG_TIMEOUT, PHOENIX_WAKE_ENTROPY,
};

pub const IPC_RECV_TIMEOUT_MS: u64 = 50;
pub const IPC_REPLY_TIMEOUT_MS: u64 = 12;

const _: () = assert!(
    core::mem::size_of::<CryptoRequest>() - CRYPTO_REQUEST_PAYLOAD_SIZE
        == CRYPTO_REQUEST_HEADER_SIZE
);
const _: () = assert!(core::mem::size_of::<CryptoRequest>() == 240);
const _: () = assert!(core::mem::size_of::<CryptoReply>() == 240);

/// Securely zeros `buf` using volatile writes followed by a `SeqCst` memory fence.
#[inline(always)]
pub fn wipe_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, aligned, uniquely borrowed reference to a byte inside `buf`.
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// Scrubs all header, capability token, and payload fields of `req` so stale caller
/// material can never survive across IPC receive iterations.
pub fn wipe_crypto_request(req: &mut CryptoRequest) {
    wipe_bytes(&mut req.cap_token.bytes);
    wipe_bytes(&mut req.payload);
    req.sender_pid = 0;
    req.msg_type = 0;
    req.reply_endpoint = 0;
    req.payload_len = 0;
    req.version = 0;
    req.flags = 0;
}

/// Scrubs sensitive output bytes in `reply.data` after the IPC reply has been transmitted.
pub fn wipe_crypto_reply_data(reply: &mut CryptoReply) {
    wipe_bytes(&mut reply.data);
    reply.data_len = 0;
}

/// Validates that a received IPC byte count `recv_bytes` covers both the fixed
/// 40-byte `CryptoRequest` header and the declared `req.payload_len` bytes.
#[inline]
pub fn validate_received_request_len(req: &CryptoRequest, recv_bytes: usize) -> bool {
    if recv_bytes < CRYPTO_REQUEST_HEADER_SIZE || recv_bytes > core::mem::size_of::<CryptoRequest>()
    {
        return false;
    }
    let declared = req.payload_len as usize;
    declared <= CRYPTO_REQUEST_PAYLOAD_SIZE
        && CRYPTO_REQUEST_HEADER_SIZE.saturating_add(declared) <= recv_bytes
}

#[inline(always)]
pub fn read_u16_le(buf: &[u8], offset: usize) -> Option<u16> {
    if offset.checked_add(2)? > buf.len() {
        return None;
    }
    Some(u16::from_le_bytes([buf[offset], buf[offset + 1]]))
}

#[inline(always)]
pub fn read_u32_le(buf: &[u8], offset: usize) -> Option<u32> {
    if offset.checked_add(4)? > buf.len() {
        return None;
    }
    Some(u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ]))
}

#[inline(always)]
pub fn read_u64_le(buf: &[u8], offset: usize) -> Option<u64> {
    if offset.checked_add(8)? > buf.len() {
        return None;
    }
    Some(u64::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
        buf[offset + 4],
        buf[offset + 5],
        buf[offset + 6],
        buf[offset + 7],
    ]))
}

#[inline(always)]
pub fn write_u32_le(buf: &mut [u8], offset: usize, value: u32) -> bool {
    let Some(end) = offset.checked_add(4) else {
        return false;
    };
    if end > buf.len() {
        return false;
    }
    buf[offset..end].copy_from_slice(&value.to_le_bytes());
    true
}

/// Deterministic keyed BLAKE3 KDF (`SRV-04` domain-separated extract-and-expand).
pub fn derive_key_hkdf(material: &[u8], output: &mut [u8; KEY_SIZE]) {
    let salt = [0u8; 32];
    let mut prk = *blake3::keyed_hash(&salt, material).as_bytes();
    let okm = blake3::derive_key("Exo-OS SRV-04 KDF v1", &prk);
    wipe_bytes(&mut prk);
    output.copy_from_slice(&okm);
}
