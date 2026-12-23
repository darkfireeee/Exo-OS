//! `tlsserve` — one-shot HTTPS server whose private key stays in `crypto_server`
//! (network/TLS plan, phase 5).
//!
//! `crypto_server` creates the Ed25519 identity key from hardware entropy and only
//! returns its public key and TLS 1.3 `CertificateVerify` signatures. The certificate is
//! issued after boot by a development CA reached over plain TCP: exosh sends the public
//! key in hex, the CA answers with a PEM chain (leaf first). Development setup only.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::vec::Vec;

use exo_syscall_abi as syscall;
use exo_tls_client::{TlsSigner, Transport};

use super::*;
use crate::util::*;

/// Reply endpoint slot for exosh's crypto_server replies.
const TLS_SIGN_REPLY_SLOT: u64 = 0x7153;
const CRYPTO_RECV_TIMEOUT_MS: u64 = 2000;
const CHAIN_MAX: usize = 64 * 1024;

/// [`TlsSigner`] backed by `crypto_server` IPC (`CRYPTO_TLS_SERVER_PUBKEY` / `_SIGN`).
#[derive(Debug)]
struct CryptoServerSigner {
    reply_endpoint: u64,
    public_key: [u8; 32],
    lock: Mutex<()>,
    /// Time spent in the last `CRYPTO_TLS_SERVER_SIGN` round trip (ns, monotonic clock).
    last_sign_ns: AtomicU64,
}

impl CryptoServerSigner {
    fn connect() -> Result<Self, &'static str> {
        // SAFETY: SYS_GETPID takes no pointer arguments.
        let pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) };
        if pid <= 0 {
            return Err("getpid failed");
        }
        let reply_endpoint = ((pid as u64) << 32) | TLS_SIGN_REPLY_SLOT;
        let name = b"exosh_tls_server";
        // SAFETY: `name` is a valid static byte slice with matching pointer and length.
        let rc = unsafe {
            syscall::syscall3(
                syscall::SYS_IPC_REGISTER,
                name.as_ptr() as u64,
                name.len() as u64,
                reply_endpoint,
            )
        };
        if rc < 0 && rc != syscall::EEXIST {
            return Err("cannot register the reply endpoint");
        }
        let mut signer = Self {
            reply_endpoint,
            public_key: [0; 32],
            lock: Mutex::new(()),
            last_sign_ns: AtomicU64::new(0),
        };
        let reply = signer.call(syscall::CRYPTO_TLS_SERVER_PUBKEY, &[])?;
        if reply.data_len != 32 {
            return Err("crypto_server returned a malformed public key");
        }
        signer.public_key.copy_from_slice(&reply.data[..32]);
        Ok(signer)
    }

    fn call(&self, msg_type: u32, payload: &[u8]) -> Result<syscall::CryptoReply, &'static str> {
        if payload.len() > syscall::CRYPTO_REQUEST_PAYLOAD_SIZE {
            return Err("request too large");
        }
        let _guard = self.lock.lock().map_err(|_| "signer lock poisoned")?;
        let token = mint_crypto_token().ok_or("cannot get a crypto_server capability")?;
        let mut req = syscall::CryptoRequest {
            sender_pid: 0, // stamped by the kernel (IPC_FLAG_INJECT_SRC_PID)
            msg_type,
            reply_endpoint: self.reply_endpoint,
            payload_len: payload.len() as u16,
            version: syscall::CRYPTO_PROTOCOL_VERSION,
            flags: 0,
            cap_token: token,
            payload: [0u8; syscall::CRYPTO_REQUEST_PAYLOAD_SIZE],
        };
        req.payload[..payload.len()].copy_from_slice(payload);
        let reply = roundtrip(&req, self.reply_endpoint);
        revoke_token(&token);
        let reply = reply.ok_or("no authentic reply from crypto_server")?;
        if reply.status != syscall::CRYPTO_OK {
            return Err(match reply.status {
                syscall::CRYPTO_ERR_CAP => "crypto_server refused the capability",
                syscall::CRYPTO_ERR_KEY_INVALID => "the server key belongs to another process",
                syscall::CRYPTO_ERR_CRYPTO_FAULT => "no hardware entropy for the server key",
                _ => "crypto_server refused the request",
            });
        }
        Ok(reply)
    }
}

impl TlsSigner for CryptoServerSigner {
    fn public_key(&self) -> [u8; 32] {
        self.public_key
    }

    fn sign_certificate_verify(&self, message: &[u8]) -> Result<[u8; 64], i32> {
        let start = monotonic_ns().unwrap_or(0);
        let reply = self.call(syscall::CRYPTO_TLS_SERVER_SIGN, message);
        let end = monotonic_ns().unwrap_or(start);
        self.last_sign_ns
            .store(end.saturating_sub(start), Ordering::Relaxed);
        let reply = reply.map_err(|_| 1)?;
        if reply.data_len != 64 {
            return Err(1);
        }
        let mut sig = [0u8; 64];
        sig.copy_from_slice(&reply.data[..64]);
        Ok(sig)
    }
}

fn mint_crypto_token() -> Option<syscall::ExoCapTokenWire> {
    let crypto_pid = syscall::endpoint_owner_pid(syscall::CRYPTO_SERVER_ENDPOINT)?;
    let mut token = syscall::ExoCapTokenWire::empty();
    // SAFETY: `token` is a valid stack-allocated `ExoCapTokenWire` output buffer.
    let rc = unsafe {
        syscall::exo_cap_create(
            syscall::EXO_CAP_TYPE_IPC_ENDPOINT,
            syscall::EXO_CAP_RIGHT_IPC_SEND,
            crypto_pid,
            &mut token,
        )
    };
    (rc >= 0 && !token.is_empty()).then_some(token)
}

fn revoke_token(token: &syscall::ExoCapTokenWire) {
    let oid = token.object_id();
    if oid != 0 && oid <= u32::MAX as u64 {
        // SAFETY: `oid` is the `u32` capability handle minted by `exo_cap_create` for this process.
        let _ = unsafe { syscall::exo_cap_revoke(oid as u32) };
    }
}

fn roundtrip(req: &syscall::CryptoRequest, reply_endpoint: u64) -> Option<syscall::CryptoReply> {
    let mut reply = syscall::CryptoReply::new(syscall::CRYPTO_ERR_AUTH);
    // Drop replies left over from an earlier timed-out call.
    for _ in 0..8 {
        // SAFETY: `reply` is a valid aligned `#[repr(C)]` receive buffer.
        let rc = unsafe {
            syscall::syscall4(
                syscall::SYS_EXO_IPC_RECV_NB,
                reply_endpoint,
                &mut reply as *mut syscall::CryptoReply as u64,
                core::mem::size_of::<syscall::CryptoReply>() as u64,
                0,
            )
        };
        if rc <= 0 {
            break;
        }
    }
    // SAFETY: `req` is a valid `#[repr(C)]` request buffer of exact size `size_of::<CryptoRequest>()`.
    let send_rc = unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            syscall::CRYPTO_SERVER_ENDPOINT,
            req as *const syscall::CryptoRequest as u64,
            core::mem::size_of::<syscall::CryptoRequest>() as u64,
            syscall::IPC_FLAG_INJECT_SRC_PID,
            0,
            0,
        )
    };
    if send_rc < 0 {
        return None;
    }
    reply = syscall::CryptoReply::new(syscall::CRYPTO_ERR_AUTH);
    // SAFETY: `reply` is a valid `#[repr(C)]` reply buffer of exact size `size_of::<CryptoReply>()`.
    let recv_rc = unsafe {
        syscall::syscall4(
            syscall::SYS_EXO_IPC_RECV,
            reply_endpoint,
            &mut reply as *mut syscall::CryptoReply as u64,
            core::mem::size_of::<syscall::CryptoReply>() as u64,
            syscall::IPC_FLAG_TIMEOUT | CRYPTO_RECV_TIMEOUT_MS,
        )
    };
    if recv_rc as usize != core::mem::size_of::<syscall::CryptoReply>()
        || reply.version != syscall::CRYPTO_PROTOCOL_VERSION
        || reply.sender_pid == 0
        || syscall::peer_service_class(reply.sender_pid) != syscall::SVC_CRYPTO_SERVER
    {
        return None;
    }
    Some(reply)
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Asks the development CA at `ca:port` for a chain for `public_key`.
fn fetch_chain(ca: [u8; 4], port: u16, public_key: &[u8; 32]) -> Result<Vec<u8>, String> {
    let mut tcp = exo_tls_client::ExoTcp::connect(ca, port, 10)
        .map_err(|e| format!("connect to the CA failed (errno {e})"))?;
    let line = format!("{}\n", hex(public_key));
    tcp.send(line.as_bytes())
        .map_err(|e| format!("send to the CA failed (errno {e})"))?;
    let mut out = Vec::new();
    let mut buf = [0u8; 2048];
    loop {
        let n = tcp
            .recv(&mut buf)
            .map_err(|e| format!("read from the CA failed (errno {e})"))?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        if out.len() > CHAIN_MAX {
            return Err(String::from("the CA answer is too large"));
        }
    }
    Ok(out)
}

fn parse_port(arg: &[u8]) -> Option<u16> {
    match parse_u64(arg) {
        Some(p) if p > 0 && p <= u16::MAX as u64 => Some(p as u16),
        _ => None,
    }
}

/// `tlsserve <port> <ca-ipv4> <ca-port> [count]`
pub fn cmd_tlsserve(rest: &[u8]) {
    const USAGE: &[u8] = b"tlsserve: usage: tlsserve <port> <ca-ipv4> <ca-port> [count]\n";
    let (port_arg, tail) = next_arg(rest);
    let (ca_arg, tail) = next_arg(tail);
    let (ca_port_arg, tail) = next_arg(tail);
    let (count_arg, _) = next_arg(tail);
    let (Some(port), Some(ca), Some(ca_port)) = (
        parse_port(port_arg),
        parse_ipv4(ca_arg),
        parse_port(ca_port_arg),
    ) else {
        write_all(USAGE);
        return;
    };
    let count = if count_arg.is_empty() {
        1
    } else {
        match parse_u64(count_arg) {
            Some(c) if c > 0 && c <= 1000 => c,
            _ => {
                write_all(USAGE);
                return;
            }
        }
    };

    let signer = match CryptoServerSigner::connect() {
        Ok(s) => Arc::new(s),
        Err(e) => {
            write_all(format!("tlsserve: {e}\n").as_bytes());
            return;
        }
    };
    write_all(
        format!(
            "tlsserve: server key held by crypto_server, public key {}\n",
            hex(&signer.public_key)
        )
        .as_bytes(),
    );

    let pem = match fetch_chain(ca, ca_port, &signer.public_key) {
        Ok(p) => p,
        Err(e) => {
            write_all(format!("tlsserve: certificate request failed: {e}\n").as_bytes());
            return;
        }
    };
    let chain = match exo_tls_client::parse_pem_certs(&pem) {
        Ok(c) => c,
        Err(e) => {
            write_all(format!("tlsserve: the CA answer is not a PEM chain: {e:?}\n").as_bytes());
            return;
        }
    };
    let config = match exo_tls_client::server_config(chain, signer.clone()) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            write_all(format!("tlsserve: refused the certificate: {e}\n").as_bytes());
            return;
        }
    };

    let listener = match exo_tls_client::ExoTcpListener::bind(port, 4) {
        Ok(l) => l,
        Err(errno) => {
            print_errno(b"tlsserve listen", -(errno as i64));
            return;
        }
    };
    write_all(format!("tlsserve: listening on port {port}, TLS 1.3 only\n").as_bytes());

    for i in 1..=count {
        let (mut conn, peer, peer_port) = match listener.accept(30) {
            Ok(c) => c,
            Err(errno) => {
                print_errno(b"tlsserve accept", -(errno as i64));
                return;
            }
        };
        let mut handler = |req: &[u8]| {
            req.windows(4).any(|w| w == b"\r\n\r\n").then(|| {
                b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 34\r\nconnection: close\r\n\r\nhello from Exo-OS (key in crypto)\n"
                    .to_vec()
            })
        };
        signer.last_sign_ns.store(0, Ordering::Relaxed);
        let start = monotonic_ns().unwrap_or(0);
        let served = exo_tls_client::serve_one(config.clone(), &mut conn, &mut handler);
        let total_us = monotonic_ns().unwrap_or(start).saturating_sub(start) / 1000;
        let sign_us = signer.last_sign_ns.load(Ordering::Relaxed) / 1000;
        match served {
            Ok(s) => write_all(
                format!(
                    "tlsserve: [{i}] {}.{}.{}.{}:{peer_port} {:?} {:?}, request {} bytes, response sent, close_notify, {total_us} us from accept to close, {sign_us} us of it in the crypto_server signature round trip\n",
                    peer[0], peer[1], peer[2], peer[3], s.version, s.suite, s.request_len
                )
                .as_bytes(),
            ),
            Err(e) => write_all(
                format!(
                    "tlsserve: [{i}] {}.{}.{}.{}:{peer_port} failed: {e:?}\n",
                    peer[0], peer[1], peer[2], peer[3]
                )
                .as_bytes(),
            ),
        }
    }
}
