#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

//! # crypto_server — Stratum 1 Cryptography Service (`SRV-04`, endpoint `4`)
//!
//! Centralized Stratum 1 service exposing validated cryptographic primitives to
//! authorized services over authenticated capability-gated IPC:
//! - `wire.rs`: `CryptoRequest`/`CryptoReply` v3 layout validation & volatile wiping.
//! - `dispatch.rs`: Zero-Trust confinement, capability validation, opcode dispatch, and ExoPhoenix wake.
//! - `owners.rs`: Clients under a name that never serves twice; keys of those that ended or are in quarantine are destroyed.
//! - `keystore.rs`: Opaque generation-tagged key storage with DoD 5220.22-M shredding.
//! - `xchacha20.rs`: XChaCha20-Poly1305 AEAD (`chacha20poly1305`) with BLAKE3-conditioned reseeding.
//! - `verify.rs`: Streaming strict Ed25519 verification (`verify_strict`) with timeout eviction.
//! - `tls.rs` & `tls_handler.rs`: `ExoIPC-KX` internal X25519 + BLAKE3-KDF + XChaCha20-Poly1305 sessions.
//! - `pki.rs`: Internal Ed25519 PKI chain and CRL validation anchored at `ROOT_CERTIFICATE`.

use core::sync::atomic::{AtomicU32, Ordering};
use exo_crypto_server::{dispatch, keystore, owners, tls, verify, wire, xchacha20};
use exo_syscall_abi as syscall;

use dispatch::{handle_request, runtime_pid, send_reply, IPC_RECV_TIMEOUTS, RUNTIME_PID};
use wire::{
    validate_received_request_len, wipe_crypto_reply_data, wipe_crypto_request, CryptoReply,
    CryptoRequest, CRYPTO_ERR_ARGS, CRYPTO_PROTOCOL_VERSION, CRYPTO_REQUEST_PAYLOAD_SIZE,
    CRYPTO_SERVER_ENDPOINT, ETIMEDOUT, IPC_FLAG_TIMEOUT, IPC_RECV_TIMEOUT_MS,
};

const MAINTENANCE_REQUEST_STRIDE: u32 = 64;
/// The kernel is asked about the owners of keys once in so many maintenances: about every second.
const MAINTENANCES_BETWEEN_OWNERS: u32 = 20;

fn halt_forever() -> ! {
    // SAFETY: `SYS_EXIT` terminates the current process with exit status `1`.
    unsafe {
        let _ = syscall::syscall1(syscall::SYS_EXIT, 1);
    }
    loop {
        core::hint::spin_loop();
    }
}

fn run_periodic_maintenance() {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    if COUNT.fetch_add(1, Ordering::Relaxed) % MAINTENANCES_BETWEEN_OWNERS == 0 {
        let _ = owners::forget_lost(&dispatch::LIVE_HOOKS);
    }
    let _ = keystore::expire_check();
    let _ = tls::cleanup_expired_sessions();
    let _ = verify::expire_verify_contexts();
}

// Architectural note: `crypto_server` registers static endpoint `4` while its PID is assigned
// dynamically by `init_server` (and changes on ExoPhoenix cold respawn). Clients MUST resolve
// the live PID via `endpoint_owner_pid(CRYPTO_SERVER_ENDPOINT)`.
#[no_mangle]
pub extern "C" fn _start() -> ! {
    syscall::boot_log(b"crypto_server: boot\n");
    // SAFETY: `SYS_GETPID` takes no arguments and returns the current process ID.
    let pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) };
    if pid > 0 {
        RUNTIME_PID.store(pid as u32, Ordering::Release);
    }
    xchacha20::xchacha20_init();
    keystore::keystore_init();
    tls::tls_init();
    verify::clear_all_verify_contexts();

    if !syscall::register_endpoint(b"crypto_server", CRYPTO_SERVER_ENDPOINT) {
        syscall::boot_log(b"crypto_server: register failed\n");
        halt_forever();
    }
    syscall::boot_log(b"crypto_server: registered\n");

    let mut req = CryptoRequest {
        sender_pid: 0,
        msg_type: 0,
        reply_endpoint: 0,
        payload_len: 0,
        version: CRYPTO_PROTOCOL_VERSION,
        flags: 0,
        cap_token: syscall::ExoCapTokenWire::empty(),
        payload: [0u8; CRYPTO_REQUEST_PAYLOAD_SIZE],
    };
    let mut requests_since_maintenance: u32 = 0;

    loop {
        // Scrub the request buffer before every receive so truncated IPC messages
        // can never leak the previous caller's capability token or plaintext.
        wipe_crypto_request(&mut req);

        // SAFETY: `req` is a valid aligned `#[repr(C)]` 240-byte `CryptoRequest` buffer.
        let r = unsafe {
            syscall::syscall4(
                syscall::SYS_EXO_IPC_RECV,
                CRYPTO_SERVER_ENDPOINT,
                &mut req as *mut CryptoRequest as u64,
                core::mem::size_of::<CryptoRequest>() as u64,
                IPC_FLAG_TIMEOUT | IPC_RECV_TIMEOUT_MS,
            )
        };

        if r == ETIMEDOUT {
            IPC_RECV_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
            run_periodic_maintenance();
            requests_since_maintenance = 0;
            continue;
        }
        if r < 0 {
            continue;
        }

        let recv_bytes = r as usize;
        if !validate_received_request_len(&req, recv_bytes) {
            if recv_bytes >= 16 && req.reply_endpoint != 0 {
                let mut err_reply = CryptoReply::new(CRYPTO_ERR_ARGS);
                err_reply.sender_pid = runtime_pid();
                send_reply(req.reply_endpoint, &err_reply);
            }
            wipe_crypto_request(&mut req);
            continue;
        }

        let mut reply = handle_request(&req);
        send_reply(req.reply_endpoint, &reply);
        wipe_crypto_reply_data(&mut reply);
        wipe_crypto_request(&mut req);

        requests_since_maintenance = requests_since_maintenance.wrapping_add(1);
        if requests_since_maintenance >= MAINTENANCE_REQUEST_STRIDE {
            run_periodic_maintenance();
            requests_since_maintenance = 0;
        }
    }
}

#[cfg(not(target_os = "none"))]
fn main() {}

exo_syscall_abi::ring1_panic_handler!(b"crypto_server: panic\n");
