//! Host tests for the phase 5 server: the Exo server loop with a remote-style signer,
//! against rustls + ring and against the Exo client itself.

extern crate std;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::io::{Read, Write};
use std::sync::mpsc;

use ed25519_dalek::{Signer as _, SigningKey};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig};

use crate::tests::{ring_provider, test_provider, FixedTime, HostRandom};
use crate::{exchange, serve_one, server_config_with, Error, TlsSigner, Transport};

const NAME: &str = "exo-test.local";
const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: exo-test.local\r\nConnection: close\r\n\r\n";
const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\nexo-phase5";

/// Stand-in for `crypto_server`: signs only TLS 1.3 server CertificateVerify inputs.
#[derive(Debug)]
struct TestSigner {
    key: SigningKey,
    calls: AtomicUsize,
    refuse: bool,
}

impl TestSigner {
    fn new(refuse: bool) -> Arc<Self> {
        let mut seed = [0u8; 32];
        rustls::crypto::SecureRandom::fill(&HostRandom, &mut seed).unwrap();
        Arc::new(Self {
            key: SigningKey::from_bytes(&seed),
            calls: AtomicUsize::new(0),
            refuse,
        })
    }
}

fn is_server_cv(m: &[u8]) -> bool {
    const CTX: &[u8] = b"TLS 1.3, server CertificateVerify\0";
    m.len() >= 98
        && matches!(m.len() - 98, 32 | 48)
        && m[..64].iter().all(|b| *b == 0x20)
        && &m[64..98] == CTX
}

impl TlsSigner for TestSigner {
    fn public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    fn sign_certificate_verify(&self, message: &[u8]) -> Result<[u8; 64], i32> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if self.refuse || !is_server_cv(message) {
            return Err(22);
        }
        Ok(self.key.sign(message).to_bytes())
    }
}

/// Only the public half of an Ed25519 key, for rcgen.
struct Ed25519Public([u8; 32]);

impl rcgen::PublicKeyData for Ed25519Public {
    fn der_bytes(&self) -> &[u8] {
        &self.0
    }
    fn algorithm(&self) -> &rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ED25519
    }
}

struct Pki {
    ca: CertificateDer<'static>,
    leaf: CertificateDer<'static>,
}

/// A test CA issues a certificate for `public_key` without ever seeing its private key.
fn issue(public_key: [u8; 32]) -> Pki {
    let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut ca_params = rcgen::CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Exo Test CA");
    ca_params.not_before = rcgen::date_time_ymd(2026, 12, 1);
    ca_params.not_after = rcgen::date_time_ymd(2126, 12, 1);
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let mut leaf_params = rcgen::CertificateParams::new(vec![String::from(NAME)]).unwrap();
    leaf_params.not_before = rcgen::date_time_ymd(2026, 12, 1);
    leaf_params.not_after = rcgen::date_time_ymd(2126, 12, 1);
    let leaf = leaf_params
        .signed_by(&Ed25519Public(public_key), &ca, &ca_key)
        .unwrap();
    Pki {
        ca: ca.der().clone(),
        leaf: leaf.der().clone(),
    }
}

fn exo_server(p: &Pki, signer: Arc<TestSigner>) -> Result<ServerConfig, rustls::Error> {
    server_config_with(
        Arc::new(test_provider()),
        Arc::new(FixedTime),
        vec![p.leaf.clone(), p.ca.clone()],
        signer,
    )
}

fn roots(p: &Pki) -> RootCertStore {
    let mut r = RootCertStore::empty();
    r.add(p.ca.clone()).unwrap();
    r
}

fn http_handler(req: &[u8]) -> Option<Vec<u8>> {
    req.windows(4)
        .any(|w| w == b"\r\n\r\n")
        .then(|| RESPONSE.to_vec())
}

/// rustls + ring client driven from inside the server's transport calls.
struct RingClient {
    client: ClientConnection,
    sent: bool,
    pending: Vec<u8>,
    response: Vec<u8>,
    close_notify: bool,
}

impl RingClient {
    fn new(p: &Pki, versions: &[&'static rustls::SupportedProtocolVersion]) -> Self {
        let cfg = ClientConfig::builder_with_provider(Arc::new(ring_provider()))
            .with_protocol_versions(versions)
            .unwrap()
            .with_root_certificates(roots(p))
            .with_no_client_auth();
        let client =
            ClientConnection::new(Arc::new(cfg), ServerName::try_from(NAME).unwrap()).unwrap();
        Self {
            client,
            sent: false,
            pending: Vec::new(),
            response: Vec::new(),
            close_notify: false,
        }
    }
}

impl Transport for RingClient {
    fn send(&mut self, data: &[u8]) -> Result<(), i32> {
        self.client.read_tls(&mut &data[..]).map_err(|_| 5)?;
        if self.client.process_new_packets().is_err() {
            let _ = self.client.write_tls(&mut self.pending);
            return Ok(());
        }
        let mut buf = [0u8; 512];
        loop {
            match self.client.reader().read(&mut buf) {
                Ok(0) => {
                    self.close_notify = true;
                    break;
                }
                Ok(n) => self.response.extend_from_slice(&buf[..n]),
                Err(_) => break,
            }
        }
        if !self.client.is_handshaking() && !self.sent {
            self.client.writer().write_all(REQUEST).unwrap();
            self.sent = true;
        }
        self.client.write_tls(&mut self.pending).map_err(|_| 5)?;
        Ok(())
    }

    fn recv(&mut self, buf: &mut [u8]) -> Result<usize, i32> {
        if self.pending.is_empty() {
            self.client.write_tls(&mut self.pending).map_err(|_| 5)?;
        }
        let n = self.pending.len().min(buf.len());
        buf[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        Ok(n)
    }
}

#[test]
fn ring_client_gets_a_response_signed_by_the_remote_key() {
    let signer = TestSigner::new(false);
    let p = issue(signer.public_key());
    let mut client = RingClient::new(&p, &[&rustls::version::TLS13]);
    let s = serve_one(
        Arc::new(exo_server(&p, signer.clone()).unwrap()),
        &mut client,
        &mut http_handler,
    )
    .unwrap();
    assert_eq!(s.version, rustls::ProtocolVersion::TLSv1_3);
    assert_eq!(s.request_len, REQUEST.len());
    assert_eq!(client.response, RESPONSE);
    assert!(client.close_notify);
    assert_eq!(signer.calls.load(Ordering::Relaxed), 1);
}

#[test]
fn tls12_only_client_is_refused() {
    let signer = TestSigner::new(false);
    let p = issue(signer.public_key());
    let mut client = RingClient::new(&p, &[&rustls::version::TLS12]);
    let err = serve_one(
        Arc::new(exo_server(&p, signer.clone()).unwrap()),
        &mut client,
        &mut http_handler,
    )
    .unwrap_err();
    assert!(matches!(err, Error::Tls(_)), "{err:?}");
    assert_eq!(signer.calls.load(Ordering::Relaxed), 0);
    // The client is told why (protocol_version alert), not just disconnected.
    let client_err = client.client.process_new_packets().unwrap_err();
    assert!(
        matches!(
            client_err,
            rustls::Error::AlertReceived(rustls::AlertDescription::ProtocolVersion)
        ),
        "{client_err:?}"
    );
}

#[test]
fn certificate_for_another_key_is_refused_at_configuration() {
    let signer = TestSigner::new(false);
    let other = TestSigner::new(false);
    let p = issue(other.public_key());
    assert!(exo_server(&p, signer).is_err());
}

#[test]
fn refused_signature_aborts_the_handshake() {
    let signer = TestSigner::new(true);
    let p = issue(signer.public_key());
    let mut client = RingClient::new(&p, &[&rustls::version::TLS13]);
    let err = serve_one(
        Arc::new(exo_server(&p, signer.clone()).unwrap()),
        &mut client,
        &mut http_handler,
    )
    .unwrap_err();
    assert!(matches!(err, Error::Tls(_)), "{err:?}");
    assert!(client.response.is_empty());
}

/// One end of an in-memory byte pipe; `recv` blocks until the other end writes or drops.
struct Pipe {
    tx: Option<mpsc::Sender<Vec<u8>>>,
    rx: mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
}

fn pipe_pair() -> (Pipe, Pipe) {
    let (a_tx, b_rx) = mpsc::channel();
    let (b_tx, a_rx) = mpsc::channel();
    (
        Pipe {
            tx: Some(a_tx),
            rx: a_rx,
            buf: Vec::new(),
        },
        Pipe {
            tx: Some(b_tx),
            rx: b_rx,
            buf: Vec::new(),
        },
    )
}

impl Transport for Pipe {
    fn send(&mut self, data: &[u8]) -> Result<(), i32> {
        self.tx
            .as_ref()
            .ok_or(32)?
            .send(data.to_vec())
            .map_err(|_| 32)
    }

    fn recv(&mut self, out: &mut [u8]) -> Result<usize, i32> {
        if self.buf.is_empty() {
            match self.rx.recv() {
                Ok(d) => self.buf = d,
                Err(_) => return Ok(0),
            }
        }
        let n = self.buf.len().min(out.len());
        out[..n].copy_from_slice(&self.buf[..n]);
        self.buf.drain(..n);
        Ok(n)
    }
}

#[test]
fn exo_client_and_exo_server_talk_to_each_other() {
    let signer = TestSigner::new(false);
    let p = issue(signer.public_key());
    let server_cfg = Arc::new(exo_server(&p, signer.clone()).unwrap());
    let (mut server_end, mut client_end) = pipe_pair();
    let server = std::thread::spawn(move || {
        let r = serve_one(server_cfg, &mut server_end, &mut http_handler);
        drop(server_end); // TCP close after close_notify
        r
    });
    let client_cfg =
        ClientConfig::builder_with_details(Arc::new(test_provider()), Arc::new(FixedTime))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots(&p))
            .with_no_client_auth();
    let mut body = Vec::new();
    let s = exchange(
        Arc::new(client_cfg),
        ServerName::try_from(NAME).unwrap(),
        &mut client_end,
        REQUEST,
        &mut |d| body.extend_from_slice(d),
    )
    .unwrap();
    let served = server.join().unwrap().unwrap();
    assert_eq!(body, RESPONSE);
    assert!(s.clean_close);
    assert_eq!(s.suite, served.suite);
    assert_eq!(signer.calls.load(Ordering::Relaxed), 1);
}
