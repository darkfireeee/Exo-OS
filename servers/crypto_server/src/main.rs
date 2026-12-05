#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

//! # crypto_server — Cryptography Service (SRV-04)
//!
//! Only Ring 1 service authorized to expose cryptographic primitives.
//! Other servers delegate key derivation, encryption, signing, verification,
//! and key rotation/revocation operations here.
//!
//! Modular layout:
//! - `wire.rs`: Request/response structures and serialization.
//! - `verify.rs`: Streaming and strict Ed25519 verification.
//! - `tls_handler.rs`: TLS record and session handling.
//! - `dispatch.rs`: Opcode dispatch and capability validation.
//! - `keystore.rs`: Secure in-memory key management.
//! - `pki.rs`: Certificate hierarchy and root validation.
//! - `tls.rs`: TLS 1.3 / session protocol implementation.
//! - `xchacha20.rs`: Pure u32 symmetric encryption (SRV-02).

extern crate blake3;

use core::sync::atomic::Ordering;

pub(crate) use exo_crypto_server::{keystore, wire, xchacha20};
use exo_syscall_abi as syscall;

mod dispatch;
mod pki;
mod tls;
mod tls_handler;
mod verify;

use dispatch::{handle_request, send_reply, IPC_RECV_TIMEOUTS};
use wire::{
    CryptoRequest, CRYPTO_PROTOCOL_VERSION, CRYPTO_REQUEST_PAYLOAD_SIZE, CRYPTO_SERVER_ENDPOINT,
    ETIMEDOUT, IPC_FLAG_TIMEOUT, IPC_RECV_TIMEOUT_MS,
};

fn halt_forever() -> ! {
    unsafe {
        let _ = syscall::syscall1(syscall::SYS_EXIT, 1);
    }
    loop {
        core::hint::spin_loop();
    }
}

/// REAL cryptographic entropy via the kernel CSPRNG (`getrandom` → hardened
/// RDSEED/RDRAND RNG + Blake3 conditioning + ChaCha20).
pub(crate) fn secure_random(buf: &mut [u8]) -> bool {
    let r = unsafe {
        syscall::syscall3(
            syscall::SYS_GETRANDOM,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
            0,
        )
    };
    r >= 0 && (r as usize) == buf.len()
}

// FIX-SRV-M7 (ANALYSE_SERVERS §M7): Important architectural NOTE.
// crypto_server registers with ENDPOINT_ID=4 (SYS_IPC_CREATE), while its PID
// assigned by init_server is dynamic.
// The endpoint ID (4) is the public interface constant; the PID is internal.
#[no_mangle]
pub extern "C" fn _start() -> ! {
    syscall::boot_log(b"crypto_server: boot\n");
    let pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) };
    if pid > 0 {
        dispatch::RUNTIME_PID.store(pid as u32, Ordering::Release);
    }
    xchacha20::xchacha20_init();
    keystore::keystore_init();
    tls::tls_init();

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

    loop {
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
            let _ = keystore::expire_check();
            continue;
        }
        if r < 0 {
            continue;
        }

        let reply = handle_request(&req);
        send_reply(req.reply_endpoint, &reply);
    }
}

#[cfg(not(target_os = "none"))]
fn main() {}

exo_syscall_abi::ring1_cfg_panic_exit_handler!(b"crypto_server: panic\n");
