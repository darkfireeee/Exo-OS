//! verify.rs — Ed25519 cryptographic signature verification for an Exo-OS package.
//!
//! Compliant with RULE SRV-04 / FIX-16: delegates to `crypto_server` over the canonical
//! `CryptoRequest` v3 wire protocol (`ExoCapTokenWire` targeting live `crypto_server` PID +
//! registered reply endpoint + single-token `VERIFY_OP_BEGIN` -> `VERIFY_OP_UPDATE` ->
//! `VERIFY_OP_FINAL` / `VERIFY_OP_ABORT` flow using `verify_strict`).

use crate::PkgError;
use exo_abi as syscall;
use exo_wire::{
    CryptoReply, CryptoRequest, CRYPTO_ERR_AUTH, CRYPTO_OK, CRYPTO_PROTOCOL_VERSION,
    CRYPTO_REQUEST_PAYLOAD_SIZE, CRYPTO_SERVER_ENDPOINT, CRYPTO_VERIFY,
};

const VERIFY_OP_BEGIN: u8 = 0;
const VERIFY_OP_UPDATE: u8 = 1;
const VERIFY_OP_FINAL: u8 = 2;
const VERIFY_OP_ABORT: u8 = 3;
const PKG_VERIFY_REPLY_CHANNEL: u64 = 0x504B_4701;
const PKG_VERIFY_TIMEOUT_MS: u64 = 500;

fn resolve_crypto_server_pid() -> Result<u32, PkgError> {
    // SAFETY: `SYS_EXO_PLEDGE(0, 4, endpoint)` is a read-only kernel query with scalar arguments.
    let rc = unsafe {
        syscall::syscall3(syscall::SYS_EXO_PLEDGE, 0, 4, CRYPTO_SERVER_ENDPOINT)
    };
    if rc > 0 && rc <= u32::MAX as i64 {
        Ok(rc as u32)
    } else {
        Err(PkgError::CryptoServerError(if rc < 0 {
            rc
        } else {
            syscall::ENOENT
        }))
    }
}

fn register_reply_endpoint(reply_endpoint: u64) -> Result<(), PkgError> {
    let name = b"exo_pkg_verify";
    // SAFETY: `name` is a valid static byte slice with matching pointer and length.
    let rc = unsafe {
        syscall::syscall3(
            syscall::SYS_IPC_REGISTER,
            name.as_ptr() as u64,
            name.len() as u64,
            reply_endpoint,
        )
    };
    if rc >= 0 || rc == syscall::EEXIST {
        Ok(())
    } else {
        Err(PkgError::CryptoServerError(rc))
    }
}

fn mint_crypto_cap_token(crypto_pid: u32) -> Result<syscall::ExoCapTokenWire, PkgError> {
    let mut token = syscall::ExoCapTokenWire::empty();
    // SAFETY: `token` is a valid writable `ExoCapTokenWire` buffer.
    let rc = unsafe {
        syscall::exo_cap_create(
            syscall::EXO_CAP_TYPE_IPC_ENDPOINT,
            syscall::EXO_CAP_RIGHT_IPC_SEND,
            crypto_pid,
            &mut token,
        )
    };
    if rc < 0 || token.is_empty() {
        return Err(PkgError::CryptoServerError(if rc < 0 {
            rc
        } else {
            syscall::EACCES
        }));
    }
    Ok(token)
}

fn revoke_crypto_cap_token(token: syscall::ExoCapTokenWire) {
    let oid = token.object_id();
    if oid != 0 && oid <= u32::MAX as u64 {
        // SAFETY: `oid` is the `u32` capability handle minted for this process.
        let _ = unsafe { syscall::exo_cap_revoke(oid as u32) };
    }
}

fn send_crypto_verify_step(
    crypto_pid: u32,
    reply_endpoint: u64,
    cap_token: syscall::ExoCapTokenWire,
    payload: &[u8],
) -> Result<CryptoReply, PkgError> {
    if payload.len() > CRYPTO_REQUEST_PAYLOAD_SIZE {
        return Err(PkgError::CryptoServerError(syscall::EINVAL));
    }

    let mut req = CryptoRequest {
        sender_pid: 0,
        msg_type: CRYPTO_VERIFY,
        reply_endpoint,
        payload_len: payload.len() as u16,
        version: CRYPTO_PROTOCOL_VERSION,
        flags: 0,
        cap_token,
        payload: [0u8; CRYPTO_REQUEST_PAYLOAD_SIZE],
    };
    req.payload[..payload.len()].copy_from_slice(payload);

    // SAFETY: `req` is a valid aligned `#[repr(C)]` 240-byte `CryptoRequest` buffer.
    let rc = unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            CRYPTO_SERVER_ENDPOINT,
            (&req as *const CryptoRequest) as u64,
            core::mem::size_of::<CryptoRequest>() as u64,
            syscall::IPC_FLAG_INJECT_SRC_PID,
            0,
            0,
        )
    };
    if rc < 0 {
        return Err(PkgError::CryptoServerError(rc));
    }

    let mut reply = CryptoReply::new(CRYPTO_ERR_AUTH);
    // SAFETY: `reply` is a valid aligned `#[repr(C)]` 240-byte `CryptoReply` buffer.
    let rcv = unsafe {
        syscall::syscall4(
            syscall::SYS_IPC_RECV,
            reply_endpoint,
            (&mut reply as *mut CryptoReply) as u64,
            core::mem::size_of::<CryptoReply>() as u64,
            syscall::IPC_FLAG_TIMEOUT | PKG_VERIFY_TIMEOUT_MS,
        )
    };
    if rcv < core::mem::size_of::<CryptoReply>() as i64 {
        return Err(PkgError::CryptoServerError(if rcv < 0 {
            rcv
        } else {
            syscall::ETIMEDOUT
        }));
    }
    if reply.version != CRYPTO_PROTOCOL_VERSION
        || reply.sender_pid == 0
        || reply.sender_pid != crypto_pid
    {
        return Err(PkgError::CryptoServerError(syscall::EPROTO));
    }
    Ok(reply)
}

fn abort_verify_ctx(
    crypto_pid: u32,
    reply_endpoint: u64,
    cap_token: syscall::ExoCapTokenWire,
    ctx_handle: u32,
) {
    let mut abort = [0u8; 5];
    abort[0] = VERIFY_OP_ABORT;
    abort[1..5].copy_from_slice(&ctx_handle.to_le_bytes());
    let _ = send_crypto_verify_step(crypto_pid, reply_endpoint, cap_token, &abort);
}

/// Verifies the Ed25519 signature of a package archive via `crypto_server`
/// using the authenticated v3 protocol (`BEGIN` -> `UPDATE` -> `FINAL`).
///
/// Reuses a single capability token across the full streaming session, resolves the
/// live `crypto_server` runtime PID, verifies reply provenance, and revokes the token
/// on every exit path.
///
/// Fail-closed: returns `Ok(false)` on invalid signature (`CRYPTO_ERR_AUTH`)
/// and `Err(...)` if `crypto_server` is unavailable or returns a protocol error.
pub fn verify_package_signature(
    data_hash: &[u8; 32],
    public_key: &[u8; 32],
    signature: &[u8; 64],
) -> Result<bool, PkgError> {
    // SAFETY: `SYS_GETPID` takes no pointer arguments.
    let pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) };
    if pid <= 0 {
        return Err(PkgError::CryptoServerError(syscall::EPERM));
    }

    let crypto_pid = resolve_crypto_server_pid()?;
    let reply_endpoint = ((pid as u64) << 32) | PKG_VERIFY_REPLY_CHANNEL;
    register_reply_endpoint(reply_endpoint)?;

    let cap_token = mint_crypto_cap_token(crypto_pid)?;
    let outcome = verify_with_token(crypto_pid, reply_endpoint, cap_token, data_hash, public_key, signature);
    revoke_crypto_cap_token(cap_token);
    outcome
}

fn verify_with_token(
    crypto_pid: u32,
    reply_endpoint: u64,
    cap_token: syscall::ExoCapTokenWire,
    data_hash: &[u8; 32],
    public_key: &[u8; 32],
    signature: &[u8; 64],
) -> Result<bool, PkgError> {
    // 1. VERIFY_OP_BEGIN: [0u8][public_key: 32][signature: 64][total_len: u16 LE] = 99 bytes.
    let mut begin = [0u8; 99];
    begin[0] = VERIFY_OP_BEGIN;
    begin[1..33].copy_from_slice(public_key);
    begin[33..97].copy_from_slice(signature);
    begin[97..99].copy_from_slice(&(data_hash.len() as u16).to_le_bytes());

    let begin_reply = send_crypto_verify_step(crypto_pid, reply_endpoint, cap_token, &begin)?;
    if begin_reply.status != CRYPTO_OK || begin_reply.key_handle == 0 {
        return Ok(false);
    }
    let ctx_handle = begin_reply.key_handle;

    // 2. VERIFY_OP_UPDATE: [1u8][ctx_handle: u32 LE][chunk_len: u16 LE][data_hash: 32] = 39 bytes.
    let mut update = [0u8; 39];
    update[0] = VERIFY_OP_UPDATE;
    update[1..5].copy_from_slice(&ctx_handle.to_le_bytes());
    update[5..7].copy_from_slice(&(data_hash.len() as u16).to_le_bytes());
    update[7..39].copy_from_slice(data_hash);

    let update_reply = match send_crypto_verify_step(crypto_pid, reply_endpoint, cap_token, &update)
    {
        Ok(r) => r,
        Err(e) => {
            abort_verify_ctx(crypto_pid, reply_endpoint, cap_token, ctx_handle);
            return Err(e);
        }
    };
    if update_reply.status != CRYPTO_OK || update_reply.key_handle != ctx_handle {
        abort_verify_ctx(crypto_pid, reply_endpoint, cap_token, ctx_handle);
        return Ok(false);
    }

    // 3. VERIFY_OP_FINAL: [2u8][ctx_handle: u32 LE] = 5 bytes.
    let mut fin = [0u8; 5];
    fin[0] = VERIFY_OP_FINAL;
    fin[1..5].copy_from_slice(&ctx_handle.to_le_bytes());

    let final_reply = send_crypto_verify_step(crypto_pid, reply_endpoint, cap_token, &fin)?;
    match final_reply.status {
        CRYPTO_OK => Ok(true),
        CRYPTO_ERR_AUTH => Ok(false),
        other => Err(PkgError::CryptoServerError(-(other as i64))),
    }
}
