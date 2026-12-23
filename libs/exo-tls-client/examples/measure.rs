//! Host measurement of the Exo-OS TLS client (TLS plan, phase 6).
//!
//! Runs `exo_tls_client::exchange` against an in-process rustls + ring server
//! and reports, for the client side only:
//! - peak heap held during one full exchange (handshake + request + response),
//! - heap still held after the exchange returns,
//! - client CPU time per exchange (wall clock minus time spent in the in-process
//!   server peer), median / p90 of N full handshakes (resumption disabled).
//!
//! Numbers are for the host CPU (`cargo run --release --example measure`), not
//! for Exo-OS hardware or QEMU; allocation sizes are the same code path.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use exo_tls_client::rustls::{self, ClientConfig, RootCertStore, ServerConfig, ServerConnection};
use exo_tls_client::{exchange, Transport};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};

// ── Client-only heap accounting ─────────────────────────────────────────────

struct Counting;
static CURRENT: AtomicIsize = AtomicIsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);
thread_local!(static COUNTING: Cell<bool> = const { Cell::new(false) });

fn counting() -> bool {
    COUNTING.try_with(|c| c.get()).unwrap_or(false)
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        // SAFETY: forwards to the system allocator with the caller's layout.
        let p = unsafe { System.alloc(l) };
        if !p.is_null() && counting() {
            let now = CURRENT.fetch_add(l.size() as isize, Ordering::Relaxed) + l.size() as isize;
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        if counting() {
            CURRENT.fetch_sub(l.size() as isize, Ordering::Relaxed);
        }
        // SAFETY: `p` was allocated by `alloc` above with the same layout.
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Runs `f` with client accounting suspended (server-side work).
fn uncounted<R>(f: impl FnOnce() -> R) -> R {
    let was = COUNTING.with(|c| c.replace(false));
    let r = f();
    COUNTING.with(|c| c.set(was));
    r
}

// ── Peer and configuration ──────────────────────────────────────────────────

#[expect(deprecated, reason = "ring peer for host measurement only")]
fn ring() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[derive(Debug)]
struct Fixed;
impl rustls::time_provider::TimeProvider for Fixed {
    fn current_time(&self) -> Option<UnixTime> {
        Some(UnixTime::since_unix_epoch(std::time::Duration::from_secs(
            1_798_761_600,
        )))
    }
}

#[derive(Debug)]
struct HostRandom;
impl rustls::crypto::SecureRandom for HostRandom {
    fn fill(&self, b: &mut [u8]) -> Result<(), rustls::crypto::GetRandomFailed> {
        ring().secure_random.fill(b)
    }
}

struct Loop {
    server: ServerConnection,
    out: Vec<u8>,
    answered: bool,
    /// Time spent in the server peer, subtracted from the client measurement.
    server_time: std::time::Duration,
}

impl Loop {
    fn peer<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let start = Instant::now();
        let r = uncounted(|| f(self));
        self.server_time += start.elapsed();
        r
    }
}

impl Transport for Loop {
    fn send(&mut self, data: &[u8]) -> Result<(), i32> {
        self.peer(|this| {
            this.server.read_tls(&mut &data[..]).map_err(|_| 5)?;
            this.server.process_new_packets().map_err(|_| 5)?;
            let mut req = [0u8; 512];
            if !this.answered && this.server.reader().read(&mut req).unwrap_or(0) > 0 {
                this.server
                    .writer()
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 1024\r\n\r\n")
                    .unwrap();
                this.server.writer().write_all(&[b'x'; 1024]).unwrap();
                this.server.send_close_notify();
                this.answered = true;
            }
            this.server.write_tls(&mut this.out).map_err(|_| 5)?;
            Ok(())
        })
    }
    fn recv(&mut self, buf: &mut [u8]) -> Result<usize, i32> {
        self.peer(|this| {
            if this.out.is_empty() {
                this.server.write_tls(&mut this.out).map_err(|_| 5)?;
            }
            let n = this.out.len().min(buf.len());
            buf[..n].copy_from_slice(&this.out[..n]);
            this.out.drain(..n);
            Ok(n)
        })
    }
}

struct Case {
    name: &'static str,
    key_alg: &'static rcgen::SignatureAlgorithm,
    suite: rustls::CipherSuite,
    tls12: bool,
}

fn main() {
    let runs: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(200);
    let cases = [
        Case {
            name: "TLS1.3 CHACHA20 / X25519 / ECDSA P-256",
            key_alg: &rcgen::PKCS_ECDSA_P256_SHA256,
            suite: rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
            tls12: false,
        },
        Case {
            name: "TLS1.3 AES-128-GCM / X25519 / ECDSA P-256",
            key_alg: &rcgen::PKCS_ECDSA_P256_SHA256,
            suite: rustls::CipherSuite::TLS13_AES_128_GCM_SHA256,
            tls12: false,
        },
        Case {
            name: "TLS1.3 CHACHA20 / X25519 / Ed25519",
            key_alg: &rcgen::PKCS_ED25519,
            suite: rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
            tls12: false,
        },
        Case {
            name: "TLS1.2 ECDHE-ECDSA-CHACHA20 / X25519 / P-256",
            key_alg: &rcgen::PKCS_ECDSA_P256_SHA256,
            suite: rustls::CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
            tls12: true,
        },
    ];
    println!("runs per case: {runs} (host CPU, release build)");
    println!("| case | peak client heap | heap after | median | p90 |");
    println!("|---|---|---|---|---|");
    for case in &cases {
        let ca_key = rcgen::KeyPair::generate_for(case.key_alg).unwrap();
        let mut ca_p = rcgen::CertificateParams::new(Vec::new()).unwrap();
        ca_p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_p.not_before = rcgen::date_time_ymd(2026, 12, 1);
        ca_p.not_after = rcgen::date_time_ymd(2126, 12, 1);
        let ca = ca_p.self_signed(&ca_key).unwrap();
        let leaf_key = rcgen::KeyPair::generate_for(case.key_alg).unwrap();
        let mut lp = rcgen::CertificateParams::new(vec!["exo-test.local".into()]).unwrap();
        lp.not_before = rcgen::date_time_ymd(2026, 12, 1);
        lp.not_after = rcgen::date_time_ymd(2126, 12, 1);
        let leaf = lp.signed_by(&leaf_key, &ca, &ca_key).unwrap();

        let mut server_provider = ring();
        server_provider
            .cipher_suites
            .retain(|s| s.suite() == case.suite);
        let versions: &[&rustls::SupportedProtocolVersion] = if case.tls12 {
            &[&rustls::version::TLS12]
        } else {
            &[&rustls::version::TLS13]
        };
        let server_cfg = Arc::new(
            ServerConfig::builder_with_provider(Arc::new(server_provider))
                .with_protocol_versions(versions)
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![leaf.der().clone(), ca.der().clone()],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
                )
                .unwrap(),
        );
        let mut roots = RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();
        let mut client_provider = exo_tls_provider::provider();
        client_provider.secure_random = &HostRandom;
        let mut client_cfg =
            ClientConfig::builder_with_details(Arc::new(client_provider), Arc::new(Fixed))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
        // Every run is a full handshake: no session resumption.
        client_cfg.resumption = rustls::client::Resumption::disabled();
        let client_cfg = Arc::new(client_cfg);

        let mut times = Vec::with_capacity(runs);
        let mut peak = 0isize;
        let mut after = 0isize;
        for _ in 0..runs {
            let mut t = Loop {
                server: ServerConnection::new(server_cfg.clone()).unwrap(),
                out: Vec::new(),
                answered: false,
                server_time: std::time::Duration::ZERO,
            };
            CURRENT.store(0, Ordering::Relaxed);
            PEAK.store(0, Ordering::Relaxed);
            let start = Instant::now();
            COUNTING.with(|c| c.set(true));
            let s = exchange(
                client_cfg.clone(),
                ServerName::try_from("exo-test.local").unwrap(),
                &mut t,
                b"GET / HTTP/1.1\r\nHost: exo-test.local\r\n\r\n",
                &mut |_| {},
            );
            COUNTING.with(|c| c.set(false));
            let elapsed = start.elapsed().saturating_sub(t.server_time);
            let s = s.unwrap();
            assert_eq!(s.suite, case.suite);
            times.push(elapsed);
            peak = peak.max(PEAK.load(Ordering::Relaxed));
            after = after.max(CURRENT.load(Ordering::Relaxed));
        }
        times.sort();
        let med = times[times.len() / 2];
        let p90 = times[times.len() * 9 / 10];
        println!(
            "| {} | {} B | {} B | {:.2} ms | {:.2} ms |",
            case.name,
            peak,
            after,
            med.as_secs_f64() * 1e3,
            p90.as_secs_f64() * 1e3
        );
    }
}
