//! Host measurement of the Exo-OS TLS server (TLS plan, phase 5/6, server side).
//!
//! Runs `exo_tls_client::serve_one` with a local Ed25519 signer that stands in for
//! `crypto_server`, against an in-process rustls + ring client, and reports for the
//! server side only:
//! - peak heap held while serving one connection, and heap still held after,
//! - server CPU time per connection (wall clock minus time spent in the client peer),
//! - of which time spent in the signer (on Exo-OS this is the `crypto_server` IPC call;
//!   here it is only the Ed25519 signature, the IPC cost is not included).
//!
//! Numbers are for the host CPU (`cargo run --release --example measure_server`).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ed25519_dalek::{Signer as _, SigningKey};
use exo_tls_client::rustls::{self, ClientConfig, ClientConnection, RootCertStore};
use exo_tls_client::{serve_one, server_config_with, TlsSigner, Transport};
use rustls::pki_types::{ServerName, UnixTime};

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

fn uncounted<R>(f: impl FnOnce() -> R) -> R {
    let was = COUNTING.with(|c| c.replace(false));
    let r = f();
    COUNTING.with(|c| c.set(was));
    r
}

#[expect(deprecated, reason = "ring peer for host measurement only")]
fn ring() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[derive(Debug)]
struct Fixed;
impl rustls::time_provider::TimeProvider for Fixed {
    fn current_time(&self) -> Option<UnixTime> {
        Some(UnixTime::since_unix_epoch(Duration::from_secs(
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

/// Stand-in for `crypto_server`: local Ed25519 key, timed.
#[derive(Debug)]
struct LocalSigner {
    key: SigningKey,
    nanos: AtomicU64,
}

impl TlsSigner for LocalSigner {
    fn public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }
    fn sign_certificate_verify(&self, message: &[u8]) -> Result<[u8; 64], i32> {
        let start = Instant::now();
        let sig = self.key.sign(message).to_bytes();
        self.nanos
            .fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        Ok(sig)
    }
}

struct Ed25519Public([u8; 32]);
impl rcgen::PublicKeyData for Ed25519Public {
    fn der_bytes(&self) -> &[u8] {
        &self.0
    }
    fn algorithm(&self) -> &rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ED25519
    }
}

/// The client peer, driven from inside the server's transport calls.
struct Peer {
    client: ClientConnection,
    sent: bool,
    pending: Vec<u8>,
    got: usize,
    client_time: Duration,
}

impl Peer {
    fn timed<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let start = Instant::now();
        let r = uncounted(|| f(self));
        self.client_time += start.elapsed();
        r
    }
}

impl Transport for Peer {
    fn send(&mut self, data: &[u8]) -> Result<(), i32> {
        self.timed(|p| {
            p.client.read_tls(&mut &data[..]).map_err(|_| 5)?;
            p.client.process_new_packets().map_err(|_| 5)?;
            let mut buf = [0u8; 2048];
            while let Ok(n) = p.client.reader().read(&mut buf) {
                if n == 0 {
                    break;
                }
                p.got += n;
            }
            if !p.client.is_handshaking() && !p.sent {
                p.client
                    .writer()
                    .write_all(b"GET / HTTP/1.1\r\nHost: exo-test.local\r\n\r\n")
                    .unwrap();
                p.sent = true;
            }
            p.client.write_tls(&mut p.pending).map_err(|_| 5)?;
            Ok(())
        })
    }
    fn recv(&mut self, buf: &mut [u8]) -> Result<usize, i32> {
        self.timed(|p| {
            if p.pending.is_empty() {
                p.client.write_tls(&mut p.pending).map_err(|_| 5)?;
            }
            let n = p.pending.len().min(buf.len());
            buf[..n].copy_from_slice(&p.pending[..n]);
            p.pending.drain(..n);
            Ok(n)
        })
    }
}

fn main() {
    let runs: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(200);
    let mut seed = [0u8; 32];
    rustls::crypto::SecureRandom::fill(&HostRandom, &mut seed).unwrap();
    let signer = Arc::new(LocalSigner {
        key: SigningKey::from_bytes(&seed),
        nanos: AtomicU64::new(0),
    });

    let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut ca_p = rcgen::CertificateParams::new(Vec::new()).unwrap();
    ca_p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_p.not_before = rcgen::date_time_ymd(2026, 12, 1);
    ca_p.not_after = rcgen::date_time_ymd(2126, 12, 1);
    let ca = ca_p.self_signed(&ca_key).unwrap();
    let mut lp = rcgen::CertificateParams::new(vec!["exo-test.local".into()]).unwrap();
    lp.not_before = rcgen::date_time_ymd(2026, 12, 1);
    lp.not_after = rcgen::date_time_ymd(2126, 12, 1);
    let leaf = lp
        .signed_by(&Ed25519Public(signer.public_key()), &ca, &ca_key)
        .unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(ca.der().clone()).unwrap();

    let suites = [
        rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
        rustls::CipherSuite::TLS13_AES_128_GCM_SHA256,
        rustls::CipherSuite::TLS13_AES_256_GCM_SHA384,
    ];
    println!("runs per case: {runs} (host CPU, release build), Ed25519 server key, X25519");
    println!("| suite | peak server heap | heap after | median | p90 | signing (median) |");
    println!("|---|---|---|---|---|---|");
    for suite in suites {
        let mut provider = exo_tls_provider::provider();
        provider.secure_random = &HostRandom;
        provider.cipher_suites.retain(|s| s.suite() == suite);
        let server_cfg = Arc::new(
            server_config_with(
                Arc::new(provider),
                Arc::new(Fixed),
                vec![leaf.der().clone(), ca.der().clone()],
                signer.clone(),
            )
            .unwrap(),
        );
        let mut client_cfg = ClientConfig::builder_with_provider(Arc::new(ring()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots.clone())
            .with_no_client_auth();
        client_cfg.resumption = rustls::client::Resumption::disabled();
        let client_cfg = Arc::new(client_cfg);

        let mut times = Vec::with_capacity(runs);
        let mut signs = Vec::with_capacity(runs);
        let (mut peak, mut after) = (0isize, 0isize);
        for _ in 0..runs {
            let mut peer = Peer {
                client: ClientConnection::new(
                    client_cfg.clone(),
                    ServerName::try_from("exo-test.local").unwrap(),
                )
                .unwrap(),
                sent: false,
                pending: Vec::new(),
                got: 0,
                client_time: Duration::ZERO,
            };
            signer.nanos.store(0, Ordering::Relaxed);
            CURRENT.store(0, Ordering::Relaxed);
            PEAK.store(0, Ordering::Relaxed);
            let start = Instant::now();
            COUNTING.with(|c| c.set(true));
            let s = serve_one(server_cfg.clone(), &mut peer, &mut |req: &[u8]| {
                req.windows(4).any(|w| w == b"\r\n\r\n").then(|| {
                    [
                        b"HTTP/1.1 200 OK\r\ncontent-length: 1024\r\n\r\n" as &[u8],
                        &[b'x'; 1024],
                    ]
                    .concat()
                })
            });
            COUNTING.with(|c| c.set(false));
            let elapsed = start.elapsed().saturating_sub(peer.client_time);
            let s = s.unwrap();
            assert_eq!(s.suite, suite);
            // Let the client read the last flight (response + close_notify).
            let _ = peer.recv(&mut [0u8; 0]);
            times.push(elapsed);
            signs.push(Duration::from_nanos(signer.nanos.load(Ordering::Relaxed)));
            peak = peak.max(PEAK.load(Ordering::Relaxed));
            after = after.max(CURRENT.load(Ordering::Relaxed));
        }
        times.sort();
        signs.sort();
        println!(
            "| {:?} | {} B | {} B | {:.2} ms | {:.2} ms | {:.3} ms |",
            suite,
            peak,
            after,
            times[runs / 2].as_secs_f64() * 1e3,
            times[runs * 9 / 10].as_secs_f64() * 1e3,
            signs[runs / 2].as_secs_f64() * 1e3
        );
    }
}
