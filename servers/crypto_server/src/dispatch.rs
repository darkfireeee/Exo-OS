//! dispatch.rs — IPC request authorization, confinement checks, and cryptographic dispatch.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use ed25519_dalek::{Signer, SigningKey};
use exo_syscall_abi as syscall;

use crate::keystore::{self, KeyType, KEY_SIZE};
use crate::owners;
use crate::tls;
use crate::tls_handler::{
    tls_close_reply, tls_decrypt_reply, tls_encrypt_reply, tls_handshake_reply, tls_init_reply,
};
use crate::tls_server_key::{self, ServerKeyError};
use crate::verify::{
    abort_verify_context, alloc_verify_context, append_verify_context, clear_all_verify_contexts,
    finalize_verify_context, VERIFY_MAX_MESSAGE, VERIFY_OP_ABORT, VERIFY_OP_BEGIN, VERIFY_OP_FINAL,
    VERIFY_OP_UPDATE,
};
use crate::wire::{
    read_u16_le, read_u32_le, read_u64_le, wipe_bytes, write_u32_le, CryptoReply, CryptoRequest,
    CRYPTO_DECRYPT, CRYPTO_DERIVE_KEY, CRYPTO_ENCRYPT, CRYPTO_ERR_ARGS, CRYPTO_ERR_AUTH,
    CRYPTO_ERR_BUSY, CRYPTO_ERR_CAP, CRYPTO_ERR_CRYPTO_FAULT, CRYPTO_ERR_KEY_INVALID, CRYPTO_HASH,
    CRYPTO_KEY_REVOKE, CRYPTO_KEY_REVOKE_OWNER, CRYPTO_KEY_ROTATE, CRYPTO_KEY_STATS, CRYPTO_OK,
    CRYPTO_PROTOCOL_VERSION, CRYPTO_RANDOM, CRYPTO_REPLY_DATA_SIZE, CRYPTO_SERVER_PID, CRYPTO_SIGN,
    CRYPTO_TLS_CLOSE, CRYPTO_TLS_DECRYPT, CRYPTO_TLS_ENCRYPT, CRYPTO_TLS_HANDSHAKE,
    CRYPTO_TLS_INIT, CRYPTO_TLS_SERVER_PUBKEY, CRYPTO_TLS_SERVER_SIGN, CRYPTO_VERIFY,
    IPC_REPLY_TIMEOUT_MS, PHOENIX_WAKE_ENTROPY,
};
use crate::xchacha20::{self, NONCE_SIZE, TAG_SIZE};

pub static REQUESTS_TOTAL: AtomicU64 = AtomicU64::new(0);
pub static REQUESTS_OK: AtomicU64 = AtomicU64::new(0);
pub static REQUESTS_ERR: AtomicU64 = AtomicU64::new(0);
pub static IPC_RECV_TIMEOUTS: AtomicU32 = AtomicU32::new(0);
/// Runtime PID assigned by `init_server` (used by `exo_cap_check` and stamped into `reply.sender_pid`).
pub static RUNTIME_PID: AtomicU32 = AtomicU32::new(CRYPTO_SERVER_PID);

/// Dependency hooks enabling deterministic host unit testing of full opcode dispatch,
/// capability checks, Zero-Trust confinement, and CSPRNG fault paths.
pub struct DispatchHooks {
    pub cap_check: fn(&syscall::ExoCapTokenWire, u32, u32, u32) -> i64,
    pub peer_restrictions: fn(u32) -> u32,
    /// A number that this process has and that no other one ever gets. `None` once it has ended.
    pub peer_identity: fn(u32) -> Option<u64>,
    /// Tells `exo_shield`, through the kernel, that this process uses the keys of another one.
    pub report_theft: fn(u32),
    pub get_random: fn(&mut [u8]) -> bool,
    /// Hardware-seeded entropy only (TLS server identity key creation).
    pub get_hw_random: fn(&mut [u8]) -> bool,
}

fn live_cap_check(
    token: &syscall::ExoCapTokenWire,
    required_rights: u32,
    target_pid: u32,
    expected_type: u32,
) -> i64 {
    // SAFETY: `token` is a valid shared reference to a 20-byte `ExoCapTokenWire`.
    unsafe { syscall::exo_cap_check(token, required_rights, target_pid, expected_type) }
}

pub const LIVE_HOOKS: DispatchHooks = DispatchHooks {
    cap_check: live_cap_check,
    peer_restrictions: syscall::peer_restrictions,
    peer_identity: syscall::peer_identity,
    report_theft: |pid| syscall::report_to_shield(pid, syscall::SHIELD_REPORT_KEY_OF_ANOTHER),
    get_random: crate::secure_random,
    get_hw_random: crate::secure_random_hw,
};

#[inline]
pub fn runtime_pid() -> u32 {
    let pid = RUNTIME_PID.load(Ordering::Acquire);
    if pid == 0 {
        CRYPTO_SERVER_PID
    } else {
        pid
    }
}

pub fn hash_blake3(data: &[u8]) -> [u8; 32] {
    *blake3::hash(data).as_bytes()
}

/// Sends a bounded-timeout IPC reply so a stalled client can never deadlock `crypto_server`
/// or violate ExoPhoenix Wave R0 `PHOENIX_WAKE_ENTROPY` SLAs.
pub fn send_reply(destination: u64, reply: &CryptoReply) {
    if destination == 0 {
        return;
    }
    let flags = syscall::ipc_send_timeout_flags(IPC_REPLY_TIMEOUT_MS);
    // SAFETY: `reply` is a valid aligned `#[repr(C)]` 240-byte `CryptoReply` buffer.
    let _ = unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            destination,
            reply as *const CryptoReply as u64,
            core::mem::size_of::<CryptoReply>() as u64,
            flags,
            0,
            0,
        )
    };
}

fn authorize_request_with_hooks(
    req: &CryptoRequest,
    required_rights: u32,
    hooks: &DispatchHooks,
) -> Result<u64, u32> {
    if req.cap_token.is_empty() {
        // Still invoke cap_check on privileged requests so Ring 0 records the spoof attempt in ExoLedger.
        if (required_rights & syscall::EXO_CAP_RIGHT_IPC_MANAGE) != 0 {
            let _ = (hooks.cap_check)(
                &req.cap_token,
                required_rights,
                runtime_pid(),
                syscall::EXO_CAP_TYPE_IPC_ENDPOINT,
            );
        }
        return Err(CRYPTO_ERR_CAP);
    }

    let rc = (hooks.cap_check)(
        &req.cap_token,
        required_rights,
        runtime_pid(),
        syscall::EXO_CAP_TYPE_IPC_ENDPOINT,
    );
    if rc < 0 {
        return Err(CRYPTO_ERR_CAP);
    }

    let token_oid = req.cap_token.object_id();
    if token_oid == 0 {
        return Err(CRYPTO_ERR_CAP);
    }

    // The process stamped by the kernel is a stable owner, that outlives the 1 s of its tokens. Ring 0 callers
    // (`sender_pid == 0`, e.g., ExoPhoenix `F6` / `PHOENIX_WAKE_ENTROPY`) are known by their kernel-minted token.
    if req.sender_pid == 0 {
        return Ok(owners::of_kernel(token_oid));
    }
    owners::of_process(req.sender_pid, hooks).ok_or(CRYPTO_ERR_CAP)
}

/// Extracts `(entropy, timestamp)` strictly from the request payload (`>= 8` bytes).
/// Never falls back to reading `cap_token` bytes as entropy.
pub fn phoenix_wake_params_from_payload(payload: &[u8]) -> Option<(u64, u64)> {
    let entropy = read_u64_le(payload, 0)?;
    let timestamp = read_u64_le(payload, 8).unwrap_or(0);
    Some((entropy, timestamp))
}

fn server_key_status(err: ServerKeyError) -> u32 {
    match err {
        ServerKeyError::Entropy => CRYPTO_ERR_CRYPTO_FAULT,
        ServerKeyError::NotOwner | ServerKeyError::NoKey => CRYPTO_ERR_KEY_INVALID,
        ServerKeyError::NotCertificateVerify => CRYPTO_ERR_ARGS,
    }
}

pub fn handle_request(req: &CryptoRequest) -> CryptoReply {
    handle_request_with(req, &LIVE_HOOKS)
}

/// The keys that a client asks for: those of a program that has ended may hold all the places.
fn with_room<T>(hooks: &DispatchHooks, is_refused: fn(&T) -> bool, mut ask: impl FnMut() -> T) -> T {
    let answer = ask();
    if is_refused(&answer) && owners::forget_lost(hooks) != 0 { ask() } else { answer }
}

/// The key `handle` of this client. Whoever asks for the key of another one is reported.
fn key_of(handle: u32, principal: u64, hooks: &DispatchHooks) -> Option<([u8; KEY_SIZE], KeyType)> {
    report_if_stolen(handle, principal, hooks);
    keystore::get_key(handle, principal)
}

fn report_if_stolen(handle: u32, principal: u64, hooks: &DispatchHooks) {
    let pid = owners::pid_of(principal);
    if pid != 0 && keystore::owner_of(handle).is_some_and(|owner| owner != principal) {
        (hooks.report_theft)(pid);
    }
}

pub fn handle_request_with(req: &CryptoRequest, hooks: &DispatchHooks) -> CryptoReply {
    let mut reply = CryptoReply::new(CRYPTO_ERR_ARGS);
    reply.sender_pid = runtime_pid();
    REQUESTS_TOTAL.fetch_add(1, Ordering::Relaxed);

    if req.version != CRYPTO_PROTOCOL_VERSION || req.payload_len as usize > req.payload.len() {
        REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
        return reply;
    }

    // Zero-Trust confinement gate: reject sandboxed or Ring-1-IPC-restricted peers fail-closed.
    if req.sender_pid != 0 {
        let restrictions = (hooks.peer_restrictions)(req.sender_pid);
        if (restrictions
            & (syscall::EXO_RESTRICT_SANDBOX_FULL | syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC))
            != 0
        {
            reply.status = CRYPTO_ERR_CAP;
            REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
            return reply;
        }
    }

    let payload = &req.payload[..req.payload_len as usize];
    let caller_principal = if req.msg_type == PHOENIX_WAKE_ENTROPY {
        // FIX-CS-PHOENIX-01 / T20-001: validate Ring 0 minted `IPC_SEND | IPC_MANAGE`
        // capability via `exo_cap_check` AND enforce `sender_pid == 0`.
        let required = syscall::EXO_CAP_RIGHT_IPC_SEND | syscall::EXO_CAP_RIGHT_IPC_MANAGE;
        match authorize_request_with_hooks(req, required, hooks) {
            Ok(principal) => {
                if req.sender_pid != 0 {
                    reply.status = CRYPTO_ERR_CAP;
                    REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                    return reply;
                }
                principal
            }
            Err(status) => {
                reply.status = status;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            }
        }
    } else {
        match authorize_request_with_hooks(req, syscall::EXO_CAP_RIGHT_IPC_SEND, hooks) {
            Ok(principal) => principal,
            Err(status) => {
                reply.status = status;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            }
        }
    };

    match req.msg_type {
        CRYPTO_DERIVE_KEY => {
            if payload.is_empty() {
                reply.status = CRYPTO_ERR_ARGS;
            } else if let Some(key_type) = KeyType::from_u8(payload[0]) {
                let mut derived_key = [0u8; KEY_SIZE];
                crate::wire::derive_key_hkdf(&payload[1..], &mut derived_key);

                let handle = with_room(hooks, |&handle| handle == 0, || keystore::insert_key(&derived_key, key_type, caller_principal));
                wipe_bytes(&mut derived_key);

                if handle != 0 {
                    reply.status = CRYPTO_OK;
                    reply.key_handle = handle;
                } else {
                    reply.status = CRYPTO_ERR_BUSY;
                }
            } else {
                reply.status = CRYPTO_ERR_ARGS;
            }
        }
        CRYPTO_RANDOM => {
            if payload.is_empty() {
                reply.status = CRYPTO_ERR_ARGS;
            } else {
                let n = payload[0] as usize;
                if n == 0 || n > reply.data.len() {
                    reply.status = CRYPTO_ERR_ARGS;
                } else if (hooks.get_random)(&mut reply.data[..n]) {
                    reply.status = CRYPTO_OK;
                    reply.data_len = n as u16;
                } else {
                    wipe_bytes(&mut reply.data[..n]);
                    reply.status = CRYPTO_ERR_CRYPTO_FAULT;
                }
            }
        }
        CRYPTO_ENCRYPT => {
            let Some(key_handle) = read_u32_le(payload, 0) else {
                reply.status = CRYPTO_ERR_ARGS;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            };
            let Some(data_len) = read_u16_le(payload, 4) else {
                reply.status = CRYPTO_ERR_ARGS;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            };
            let data_len = data_len as usize;

            if !keystore::is_valid_handle(key_handle) {
                reply.status = CRYPTO_ERR_KEY_INVALID;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            }

            if 6 + data_len > payload.len()
                || data_len + NONCE_SIZE + TAG_SIZE > CRYPTO_REPLY_DATA_SIZE
            {
                reply.status = CRYPTO_ERR_ARGS;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            }

            let Some((mut key, _)) = key_of(key_handle, caller_principal, hooks) else {
                reply.status = CRYPTO_ERR_KEY_INVALID;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            };

            let mut nonce = [0u8; NONCE_SIZE];
            let plaintext = &payload[6..6 + data_len];
            let mut sealed = [0u8; CRYPTO_REPLY_DATA_SIZE];
            let ct_tag_len = data_len + TAG_SIZE;
            let sealed_len = xchacha20::xchacha20_seal(
                &key,
                plaintext,
                &[],
                &mut nonce,
                &mut sealed[NONCE_SIZE..NONCE_SIZE + ct_tag_len],
            );
            wipe_bytes(&mut key);

            if sealed_len == ct_tag_len {
                sealed[..NONCE_SIZE].copy_from_slice(&nonce);
                let total = NONCE_SIZE + sealed_len;
                reply.status = CRYPTO_OK;
                reply.key_handle = key_handle;
                reply.write_data(&sealed[..total]);
            } else {
                reply.status = CRYPTO_ERR_CRYPTO_FAULT;
            }
            wipe_bytes(&mut sealed);
        }
        CRYPTO_DECRYPT => {
            let Some(key_handle) = read_u32_le(payload, 0) else {
                reply.status = CRYPTO_ERR_ARGS;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            };
            let Some(sealed_len) = read_u16_le(payload, 4) else {
                reply.status = CRYPTO_ERR_ARGS;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            };
            let sealed_len = sealed_len as usize;

            if !keystore::is_valid_handle(key_handle) {
                reply.status = CRYPTO_ERR_KEY_INVALID;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            }

            if 6 + sealed_len > payload.len() || sealed_len < NONCE_SIZE + TAG_SIZE {
                reply.status = CRYPTO_ERR_ARGS;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            }

            let Some((mut key, _)) = key_of(key_handle, caller_principal, hooks) else {
                reply.status = CRYPTO_ERR_KEY_INVALID;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            };

            let nonce: &[u8; NONCE_SIZE] = match payload[6..6 + NONCE_SIZE].try_into() {
                Ok(n) => n,
                Err(_) => {
                    wipe_bytes(&mut key);
                    reply.status = CRYPTO_ERR_ARGS;
                    REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                    return reply;
                }
            };

            let ciphertext = &payload[6 + NONCE_SIZE..6 + sealed_len];
            let mut plaintext = [0u8; CRYPTO_REPLY_DATA_SIZE];
            let opened = xchacha20::xchacha20_open(&key, nonce, ciphertext, &[], &mut plaintext);
            wipe_bytes(&mut key);

            if let Some(pt_len) = opened {
                reply.status = CRYPTO_OK;
                reply.key_handle = key_handle;
                reply.write_data(&plaintext[..pt_len]);
            } else {
                reply.status = CRYPTO_ERR_AUTH;
            }
            wipe_bytes(&mut plaintext);
        }
        CRYPTO_HASH => {
            let hash = hash_blake3(payload);
            reply.status = CRYPTO_OK;
            reply.write_data(&hash);
        }
        CRYPTO_SIGN => {
            let Some(key_handle) = read_u32_le(payload, 0) else {
                reply.status = CRYPTO_ERR_ARGS;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            };
            let Some(msg_len) = read_u16_le(payload, 4) else {
                reply.status = CRYPTO_ERR_ARGS;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            };
            let msg_len = msg_len as usize;

            if !keystore::is_valid_handle(key_handle) {
                reply.status = CRYPTO_ERR_KEY_INVALID;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            }

            if 6 + msg_len > payload.len() {
                reply.status = CRYPTO_ERR_ARGS;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            }

            let Some((mut key_seed, _)) = key_of(key_handle, caller_principal, hooks) else {
                reply.status = CRYPTO_ERR_KEY_INVALID;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            };

            let signing_key = SigningKey::from_bytes(&key_seed);
            let signature = signing_key.sign(&payload[6..6 + msg_len]).to_bytes();
            wipe_bytes(&mut key_seed);

            reply.status = CRYPTO_OK;
            reply.key_handle = key_handle;
            reply.write_data(&signature);
        }
        CRYPTO_VERIFY => {
            if payload.is_empty() {
                reply.status = CRYPTO_ERR_ARGS;
            } else {
                match payload[0] {
                    VERIFY_OP_BEGIN => {
                        if payload.len() < 99 {
                            reply.status = CRYPTO_ERR_ARGS;
                        } else {
                            let mut public_key = [0u8; 32];
                            public_key.copy_from_slice(&payload[1..33]);
                            let mut signature = [0u8; 64];
                            signature.copy_from_slice(&payload[33..97]);
                            let Some(total_len) = read_u16_le(payload, 97) else {
                                reply.status = CRYPTO_ERR_ARGS;
                                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                                return reply;
                            };
                            let total_len = total_len as usize;
                            if total_len == 0 || total_len > VERIFY_MAX_MESSAGE {
                                reply.status = CRYPTO_ERR_ARGS;
                            } else {
                                let ctx = alloc_verify_context(
                                    caller_principal,
                                    public_key,
                                    signature,
                                    total_len,
                                );
                                if ctx == 0 {
                                    reply.status = CRYPTO_ERR_BUSY;
                                } else {
                                    reply.status = CRYPTO_OK;
                                    reply.key_handle = ctx;
                                }
                            }
                        }
                    }
                    VERIFY_OP_UPDATE => {
                        let Some(ctx_handle) = read_u32_le(payload, 1) else {
                            reply.status = CRYPTO_ERR_ARGS;
                            REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                            return reply;
                        };
                        let Some(chunk_len) = read_u16_le(payload, 5) else {
                            reply.status = CRYPTO_ERR_ARGS;
                            REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                            return reply;
                        };
                        let chunk_len = chunk_len as usize;
                        if 7 + chunk_len > payload.len() {
                            reply.status = CRYPTO_ERR_ARGS;
                        } else if append_verify_context(
                            ctx_handle,
                            caller_principal,
                            &payload[7..7 + chunk_len],
                        ) {
                            reply.status = CRYPTO_OK;
                            reply.key_handle = ctx_handle;
                        } else {
                            reply.status = CRYPTO_ERR_ARGS;
                        }
                    }
                    VERIFY_OP_FINAL => {
                        let Some(ctx_handle) = read_u32_le(payload, 1) else {
                            reply.status = CRYPTO_ERR_ARGS;
                            REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                            return reply;
                        };

                        match finalize_verify_context(ctx_handle, caller_principal) {
                            Some(true) => {
                                reply.status = CRYPTO_OK;
                                reply.key_handle = ctx_handle;
                            }
                            Some(false) => {
                                reply.status = CRYPTO_ERR_AUTH;
                            }
                            None => {
                                reply.status = CRYPTO_ERR_ARGS;
                            }
                        }
                    }
                    VERIFY_OP_ABORT => {
                        let Some(ctx_handle) = read_u32_le(payload, 1) else {
                            reply.status = CRYPTO_ERR_ARGS;
                            REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                            return reply;
                        };
                        if abort_verify_context(ctx_handle, caller_principal) {
                            reply.status = CRYPTO_OK;
                            reply.key_handle = ctx_handle;
                        } else {
                            reply.status = CRYPTO_ERR_ARGS;
                        }
                    }
                    _ => {
                        reply.status = CRYPTO_ERR_ARGS;
                    }
                }
            }
        }
        CRYPTO_TLS_INIT => {
            with_room(hooks, |&status| status == CRYPTO_ERR_BUSY, || {
                tls_init_reply(payload, caller_principal, &mut reply);
                reply.status
            });
        }
        CRYPTO_TLS_HANDSHAKE => {
            tls_handshake_reply(payload, caller_principal, &mut reply);
        }
        CRYPTO_TLS_CLOSE => {
            tls_close_reply(payload, caller_principal, &mut reply);
        }
        CRYPTO_TLS_ENCRYPT => {
            tls_encrypt_reply(payload, caller_principal, &mut reply);
        }
        CRYPTO_TLS_DECRYPT => {
            tls_decrypt_reply(payload, caller_principal, &mut reply);
        }
        CRYPTO_TLS_SERVER_PUBKEY => {
            let key = with_room(hooks, |key| matches!(key, Err(ServerKeyError::NotOwner)), || {
                tls_server_key::public_key(caller_principal, hooks.get_hw_random)
            });
            match key {
                Ok(public_key) => {
                    reply.status = CRYPTO_OK;
                    reply.write_data(&public_key);
                }
                Err(err) => reply.status = server_key_status(err),
            }
        }
        CRYPTO_TLS_SERVER_SIGN => {
            match tls_server_key::sign_certificate_verify(caller_principal, payload) {
                Ok(signature) => {
                    reply.status = CRYPTO_OK;
                    reply.write_data(&signature);
                }
                Err(err) => reply.status = server_key_status(err),
            }
        }
        CRYPTO_KEY_REVOKE => {
            let Some(key_handle) = read_u32_le(payload, 0) else {
                reply.status = CRYPTO_ERR_ARGS;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            };

            report_if_stolen(key_handle, caller_principal, hooks);
            // Atomic ownership check + DoD 5220.22-M shredding (no secret copied to stack).
            if keystore::revoke_key_for_owner(key_handle, caller_principal) {
                reply.status = CRYPTO_OK;
                reply.key_handle = key_handle;
            } else {
                reply.status = CRYPTO_ERR_KEY_INVALID;
            }
        }
        CRYPTO_KEY_ROTATE => {
            let Some(key_handle) = read_u32_le(payload, 0) else {
                reply.status = CRYPTO_ERR_ARGS;
                REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
                return reply;
            };

            report_if_stolen(key_handle, caller_principal, hooks);
            let rotated = keystore::rotate_key(key_handle, caller_principal);
            if rotated != 0 {
                reply.status = CRYPTO_OK;
                reply.key_handle = rotated;
            } else {
                reply.status = CRYPTO_ERR_KEY_INVALID;
            }
        }
        CRYPTO_KEY_REVOKE_OWNER => {
            let revoked = keystore::revoke_all_for_owner(caller_principal);
            let _ = tls_server_key::revoke_for_owner(caller_principal);
            reply.status = CRYPTO_OK;
            reply.key_handle = revoked;
        }
        CRYPTO_KEY_STATS => {
            let stats = keystore::get_stats();
            let active_counter = keystore::active_key_count();
            let mut encoded = [0u8; 20];
            let _ = write_u32_le(&mut encoded, 0, stats.active);
            let _ = write_u32_le(&mut encoded, 4, stats.expired);
            let _ = write_u32_le(&mut encoded, 8, stats.revoked);
            let _ = write_u32_le(&mut encoded, 12, stats.free);
            let _ = write_u32_le(&mut encoded, 16, active_counter);
            reply.status = CRYPTO_OK;
            reply.write_data(&encoded);
        }
        PHOENIX_WAKE_ENTROPY => {
            // FIX-CS-PHOENIX-01 / T20-001: Ring 0 minted `IPC_SEND | IPC_MANAGE` capability
            // was validated above; strictly require `sender_pid == 0` and payload entropy.
            static PHOENIX_EPOCH_ID: AtomicU64 = AtomicU64::new(1);
            let authenticated_kernel_wake = req.sender_pid == 0 && caller_principal != 0;
            if !authenticated_kernel_wake {
                reply.status = CRYPTO_ERR_CAP;
            } else if let Some((entropy, timestamp)) = phoenix_wake_params_from_payload(payload) {
                xchacha20::xchacha20_reseed_with_timestamp(entropy, timestamp);
                let _ = keystore::revoke_all_pre_phoenix();
                let _ = tls::close_all_pre_phoenix();
                let _ = tls_server_key::revoke_all();
                let _ = clear_all_verify_contexts();
                let new_epoch = PHOENIX_EPOCH_ID.fetch_add(1, Ordering::AcqRel) + 1;
                reply.status = CRYPTO_OK;
                reply.write_data(&new_epoch.to_le_bytes());
            } else {
                reply.status = CRYPTO_ERR_ARGS;
            }
        }
        _ => {
            reply.status = CRYPTO_ERR_ARGS;
        }
    }

    if reply.status == CRYPTO_OK {
        REQUESTS_OK.fetch_add(1, Ordering::Relaxed);
    } else {
        REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
    }

    reply
}
