//! Host tests: the unbuffered client loop against rustls + ring as the server.

extern crate std;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use std::io::{Read, Write};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::time_provider::TimeProvider;
use rustls::{ClientConfig, RootCertStore, ServerConfig, ServerConnection};

use crate::{exchange, Error, Transport};

const NAME: &str = "exo-test.local";

struct Pki {
    ca: CertificateDer<'static>,
    ca_pem: String,
    leaf: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

fn pki() -> Pki {
    let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut ca_params = rcgen::CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Exo Test CA");
    ca_params.not_before = rcgen::date_time_ymd(2026, 12, 1);
    ca_params.not_after = rcgen::date_time_ymd(2126, 12, 1);
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let leaf_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut leaf_params = rcgen::CertificateParams::new(alloc::vec![String::from(NAME)]).unwrap();
    leaf_params.not_before = rcgen::date_time_ymd(2026, 12, 1);
    leaf_params.not_after = rcgen::date_time_ymd(2126, 12, 1);
    let leaf = leaf_params.signed_by(&leaf_key, &ca, &ca_key).unwrap();
    Pki {
        ca: ca.der().clone(),
        ca_pem: ca.pem(),
        leaf: leaf.der().clone(),
        key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
    }
}

#[derive(Debug)]
pub(crate) struct FixedTime;

impl TimeProvider for FixedTime {
    fn current_time(&self) -> Option<UnixTime> {
        // 2027-01-01T00:00:00Z.
        Some(UnixTime::since_unix_epoch(core::time::Duration::from_secs(
            1_798_761_600,
        )))
    }
}

/// Same as `crate::client_config` but with a fixed clock (the host has no Exo
/// `CLOCK_REALTIME` gate) and the host RNG is reached through the provider's tests cfg.
fn config(roots: RootCertStore) -> ClientConfig {
    ClientConfig::builder_with_details(Arc::new(test_provider()), Arc::new(FixedTime))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// `exo_tls_provider::provider()` draws randomness with `GRND_EXO_REQUIRE_HW`,
/// which Linux rejects (EINVAL). The host test keeps the Exo suites and
/// verifiers and swaps the random source and the key-exchange groups for ring's;
/// the Exo groups are covered by exo-tls-provider's own tests.
pub(crate) fn test_provider() -> rustls::crypto::CryptoProvider {
    let mut p = exo_tls_provider::provider();
    p.secure_random = &HostRandom;
    p.kx_groups = ring_provider().kx_groups;
    p
}

#[derive(Debug)]
pub(crate) struct HostRandom;

impl rustls::crypto::SecureRandom for HostRandom {
    fn fill(&self, buf: &mut [u8]) -> Result<(), rustls::crypto::GetRandomFailed> {
        ring_provider().secure_random.fill(buf)
    }
}

#[expect(
    deprecated,
    reason = "rustls 0.23.48 deprecates ring::default_provider for lacking post-quantum \
              groups; irrelevant for an interop peer in host tests"
)]
pub(crate) fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// In-memory server: answers the first request with `response`, then close_notify
/// (or a bare TCP close when `clean` is false).
struct Loopback {
    server: ServerConnection,
    response: &'static [u8],
    clean: bool,
    answered: bool,
    pending: Vec<u8>,
    request: Vec<u8>,
}

impl Loopback {
    fn new(p: &Pki, response: &'static [u8], clean: bool) -> Self {
        let cfg = ServerConfig::builder_with_provider(Arc::new(ring_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(alloc::vec![p.leaf.clone(), p.ca.clone()], p.key.clone_key())
            .unwrap();
        Self {
            server: ServerConnection::new(Arc::new(cfg)).unwrap(),
            response,
            clean,
            answered: false,
            pending: Vec::new(),
            request: Vec::new(),
        }
    }
}

impl Transport for Loopback {
    fn send(&mut self, data: &[u8]) -> Result<(), i32> {
        self.server.read_tls(&mut &data[..]).map_err(|_| 5)?;
        if self.server.process_new_packets().is_err() {
            // Let the client see the server's alert.
            let _ = self.server.write_tls(&mut self.pending);
            return Ok(());
        }
        let mut buf = [0u8; 256];
        while let Ok(n) = self.server.reader().read(&mut buf) {
            if n == 0 {
                break;
            }
            self.request.extend_from_slice(&buf[..n]);
        }
        if !self.answered && !self.request.is_empty() {
            self.server.writer().write_all(self.response).unwrap();
            if self.clean {
                self.server.send_close_notify();
            }
            self.answered = true;
        }
        self.server.write_tls(&mut self.pending).map_err(|_| 5)?;
        Ok(())
    }

    fn recv(&mut self, buf: &mut [u8]) -> Result<usize, i32> {
        if self.pending.is_empty() {
            self.server.write_tls(&mut self.pending).map_err(|_| 5)?;
        }
        let n = self.pending.len().min(buf.len());
        buf[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        Ok(n) // 0 = TCP close
    }
}

fn roots(p: &Pki) -> RootCertStore {
    crate::parse_pem_roots(p.ca_pem.as_bytes()).unwrap().0
}

#[test]
fn https_get_with_close_notify() {
    let p = pki();
    let mut t = Loopback::new(&p, b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok", true);
    let mut body = Vec::new();
    let s = exchange(
        Arc::new(config(roots(&p))),
        ServerName::try_from(NAME).unwrap(),
        &mut t,
        b"GET / HTTP/1.1\r\nHost: exo-test.local\r\nConnection: close\r\n\r\n",
        &mut |d| body.extend_from_slice(d),
    )
    .unwrap();
    assert!(body.starts_with(b"HTTP/1.1 200 OK"));
    assert_eq!(s.received, body.len());
    assert!(s.clean_close);
    assert_eq!(s.version, rustls::ProtocolVersion::TLSv1_3);
    assert!(t.request.starts_with(b"GET / HTTP/1.1"));
}

#[test]
fn tcp_close_after_data_is_reported_unclean() {
    let p = pki();
    let mut t = Loopback::new(&p, b"HTTP/1.0 200 OK\r\n\r\nbye", false);
    let s = exchange(
        Arc::new(config(roots(&p))),
        ServerName::try_from(NAME).unwrap(),
        &mut t,
        b"GET / HTTP/1.0\r\n\r\n",
        &mut |_| {},
    )
    .unwrap();
    assert!(!s.clean_close);
    assert!(s.received > 0);
}

#[test]
fn untrusted_server_is_refused_before_any_request() {
    let p = pki();
    let other = pki();
    let mut t = Loopback::new(&p, b"secret", true);
    let err = exchange(
        Arc::new(config(roots(&other))),
        ServerName::try_from(NAME).unwrap(),
        &mut t,
        b"GET / HTTP/1.1\r\n\r\n",
        &mut |_| panic!("no application data may be delivered"),
    )
    .unwrap_err();
    assert!(
        matches!(err, Error::Tls(rustls::Error::InvalidCertificate(_))),
        "{err:?}"
    );
    assert!(
        t.request.is_empty(),
        "the request must not leave before verification"
    );
}

#[test]
fn pem_bundle_parsing() {
    let p = pki();
    let two = alloc::format!("{}\n{}", p.ca_pem, pki().ca_pem);
    let (store, ignored) = crate::parse_pem_roots(two.as_bytes()).unwrap();
    assert_eq!(store.len(), 2);
    assert_eq!(ignored, 0);
    assert!(matches!(
        crate::parse_pem_roots(b"no pem here"),
        Err(crate::RootsError::Empty)
    ));
}

// ── Signed root store (phase 3) ─────────────────────────────────────────────

fn pack(certs: &[&CertificateDer<'static>]) -> Vec<u8> {
    let mut out = b"EXOROOT1".to_vec();
    out.extend_from_slice(&(certs.len() as u32).to_le_bytes());
    for c in certs {
        out.extend_from_slice(&(c.len() as u32).to_le_bytes());
        out.extend_from_slice(c);
    }
    out
}

fn test_seed() -> [u8; 32] {
    let mut seed = [0u8; 32];
    rustls::crypto::SecureRandom::fill(&HostRandom, &mut seed).unwrap();
    seed
}

#[test]
fn signed_store_verifies_and_serves_a_handshake() {
    use crate::roots::load_signed_roots_with_key;
    let p = pki();
    let seed = test_seed();
    let pubkey = exo_verity::public_key_from_seed(&seed);
    let signed = exo_verity::sign_image(&pack(&[&p.ca]), &seed).unwrap();
    let (store, ignored) = load_signed_roots_with_key(&signed, &pubkey).unwrap();
    assert_eq!((store.len(), ignored), (1, 0));
    let mut t = Loopback::new(&p, b"HTTP/1.1 204 No Content\r\n\r\n", true);
    exchange(
        Arc::new(config(store)),
        ServerName::try_from(NAME).unwrap(),
        &mut t,
        b"GET / HTTP/1.1\r\n\r\n",
        &mut |_| {},
    )
    .unwrap();
}

#[test]
fn tampered_unsigned_or_foreign_stores_are_refused() {
    use crate::roots::load_signed_roots_with_key;
    use crate::RootsError;
    let p = pki();
    let seed = test_seed();
    let pubkey = exo_verity::public_key_from_seed(&seed);
    let body = pack(&[&p.ca]);
    let signed = exo_verity::sign_image(&body, &seed).unwrap();

    // One flipped bit inside a certificate.
    let mut tampered = signed.clone();
    tampered[20] ^= 0x01;
    assert_eq!(
        load_signed_roots_with_key(&tampered, &pubkey).unwrap_err(),
        RootsError::BadSignature
    );
    // Never signed.
    assert_eq!(
        load_signed_roots_with_key(&body, &pubkey).unwrap_err(),
        RootsError::Unsigned
    );
    // Signed with another key.
    let other = exo_verity::public_key_from_seed(&test_seed());
    assert_eq!(
        load_signed_roots_with_key(&signed, &other).unwrap_err(),
        RootsError::BadSignature
    );
    // Valid signature over a malformed body.
    let mut bad = body.clone();
    bad.push(0);
    let bad = exo_verity::sign_image(&bad, &seed).unwrap();
    assert_eq!(
        load_signed_roots_with_key(&bad, &pubkey).unwrap_err(),
        RootsError::Malformed
    );
}

#[test]
fn embedded_key_is_not_a_test_vector() {
    // exo-verity refuses all-zero / RFC 8032 test-vector keys (NoVerifierKey).
    assert!(crate::TLS_ROOTS_PUBLIC_KEY.iter().any(|&b| b != 0));
    assert_eq!(
        crate::load_signed_roots(b"short").unwrap_err(),
        crate::RootsError::Unsigned
    );
}

/// In-memory DNS-over-TLS-style server: echoes every complete 2-byte-length
/// frame back with its first payload byte incremented; counts handshakes.
struct FrameEcho {
    server: ServerConnection,
    pending: Vec<u8>,
    inbox: Vec<u8>,
}

impl FrameEcho {
    fn new(p: &Pki) -> Self {
        let cfg = ServerConfig::builder_with_provider(Arc::new(ring_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(alloc::vec![p.leaf.clone(), p.ca.clone()], p.key.clone_key())
            .unwrap();
        Self {
            server: ServerConnection::new(Arc::new(cfg)).unwrap(),
            pending: Vec::new(),
            inbox: Vec::new(),
        }
    }
}

impl Transport for FrameEcho {
    fn send(&mut self, data: &[u8]) -> Result<(), i32> {
        self.server.read_tls(&mut &data[..]).map_err(|_| 5)?;
        self.server.process_new_packets().map_err(|_| 71)?;
        let mut buf = [0u8; 512];
        while let Ok(n) = self.server.reader().read(&mut buf) {
            if n == 0 {
                break;
            }
            self.inbox.extend_from_slice(&buf[..n]);
        }
        while let Some(n) = crate::dns_tcp_frame_len(&self.inbox) {
            let mut frame: Vec<u8> = self.inbox.drain(..n).collect();
            if frame.len() > 2 {
                frame[2] = frame[2].wrapping_add(1);
            }
            self.server.writer().write_all(&frame).unwrap();
        }
        while self.server.wants_write() {
            self.server.write_tls(&mut self.pending).unwrap();
        }
        Ok(())
    }

    fn recv(&mut self, buf: &mut [u8]) -> Result<usize, i32> {
        while self.server.wants_write() {
            self.server.write_tls(&mut self.pending).unwrap();
        }
        let n = self.pending.len().min(buf.len());
        buf[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        if n == 0 {
            return Err(11);
        }
        Ok(n)
    }
}

#[test]
fn session_carries_many_framed_exchanges_on_one_handshake() {
    let p = pki();
    let mut roots = RootCertStore::empty();
    roots.add(p.ca.clone()).unwrap();
    let cfg = Arc::new(config(roots));
    let name = ServerName::try_from(String::from(NAME)).unwrap();
    let mut s = crate::ClientSession::connect(cfg, name, FrameEcho::new(&p)).unwrap();
    for i in 0u8..5 {
        let req = [0u8, 3, i, 0xAA, 0xBB];
        let resp = s.roundtrip(&req, &crate::dns_tcp_frame_len).unwrap();
        assert_eq!(resp, [0, 3, i.wrapping_add(1), 0xAA, 0xBB]);
    }
    assert!(s.is_open());
    let _transport = s.close();
}

#[test]
fn session_refuses_a_certificate_for_another_name() {
    let p = pki();
    let mut roots = RootCertStore::empty();
    roots.add(p.ca.clone()).unwrap();
    let cfg = Arc::new(config(roots));
    let name = ServerName::try_from(String::from("other.local")).unwrap();
    match crate::ClientSession::connect(cfg, name, FrameEcho::new(&p)) {
        Err(Error::Tls(_)) => {}
        Err(e) => panic!("unexpected error {e:?}"),
        Ok(_) => panic!("a certificate for another name was accepted"),
    }
}

#[test]
fn dns_tcp_frames_need_their_full_length() {
    assert_eq!(crate::dns_tcp_frame_len(&[]), None);
    assert_eq!(crate::dns_tcp_frame_len(&[0]), None);
    assert_eq!(crate::dns_tcp_frame_len(&[0, 2, 1]), None);
    assert_eq!(crate::dns_tcp_frame_len(&[0, 2, 1, 2, 3]), Some(4));
    assert_eq!(crate::dns_tcp_frame_len(&[0, 0]), Some(2));
}
