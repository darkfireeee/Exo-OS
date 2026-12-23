//! TLS 1.3 server whose private key stays in a [`TlsSigner`] (network/TLS plan, phase 5).
//!
//! On Exo-OS the signer is `crypto_server`: the Ed25519 identity key is created and kept
//! there, and this side only ever sees the public key and `CertificateVerify` signatures.
//! TLS 1.2 is not offered, because its `ServerKeyExchange` signature is not a message
//! `crypto_server` agrees to sign.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use rustls::pki_types::{CertificateDer, SubjectPublicKeyInfoDer};
use rustls::server::{ClientHello, ResolvesServerCert, UnbufferedServerConnection};
use rustls::sign::{CertifiedKey, Signer, SigningKey};
use rustls::unbuffered::{AppDataRecord, ConnectionState, EncodeError, UnbufferedStatus};
use rustls::{ProtocolVersion, ServerConfig, SignatureAlgorithm, SignatureScheme};

use crate::client::{
    encrypt_result, flush, grow_and_retry, recv_more, recv_more_or_eof, Error, Transport,
    MAX_ITERATIONS, RECORD_BUFFER,
};

/// DER prefix of an Ed25519 `SubjectPublicKeyInfo` (RFC 8410), followed by the 32 key bytes.
pub const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// Largest request [`serve_one`] buffers before refusing it.
pub const MAX_REQUEST: usize = 8 * 1024;

/// Holder of the server's Ed25519 private key.
pub trait TlsSigner: Send + Sync + fmt::Debug {
    /// The Ed25519 public key that the server certificate must carry.
    fn public_key(&self) -> [u8; 32];
    /// Signs a TLS 1.3 server `CertificateVerify` input (RFC 8446 §4.4.3).
    fn sign_certificate_verify(&self, message: &[u8]) -> Result<[u8; 64], i32>;
}

/// The Ed25519 `SubjectPublicKeyInfo` DER of `public_key`.
pub fn ed25519_spki(public_key: &[u8; 32]) -> [u8; 44] {
    let mut der = [0u8; 44];
    der[..12].copy_from_slice(&ED25519_SPKI_PREFIX);
    der[12..].copy_from_slice(public_key);
    der
}

#[derive(Debug)]
struct RemoteKey {
    signer: Arc<dyn TlsSigner>,
    spki: [u8; 44],
}

impl SigningKey for RemoteKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        offered
            .contains(&SignatureScheme::ED25519)
            .then(|| Box::new(RemoteSigner(self.signer.clone())) as Box<dyn Signer>)
    }

    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        Some(SubjectPublicKeyInfoDer::from(&self.spki[..]))
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::ED25519
    }
}

#[derive(Debug)]
struct RemoteSigner(Arc<dyn TlsSigner>);

impl Signer for RemoteSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        self.0
            .sign_certificate_verify(message)
            .map(|sig| sig.to_vec())
            .map_err(|_| rustls::Error::General(String::from("exo-tls: server signing refused")))
    }

    fn scheme(&self) -> SignatureScheme {
        SignatureScheme::ED25519
    }
}

#[derive(Debug)]
struct OneCert(Arc<CertifiedKey>);

impl ResolvesServerCert for OneCert {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.clone())
    }
}

/// TLS 1.3-only server configuration for `chain` (leaf first) whose key is held by `signer`.
/// Fails if the leaf certificate does not carry the signer's public key. Session tickets
/// and early data are off: every connection is a full handshake.
pub fn server_config(
    chain: Vec<CertificateDer<'static>>,
    signer: Arc<dyn TlsSigner>,
) -> Result<ServerConfig, rustls::Error> {
    server_config_with(
        Arc::new(exo_tls_provider::provider()),
        Arc::new(exo_tls_provider::ExoTimeProvider),
        chain,
        signer,
    )
}

/// [`server_config`] with an explicit provider and clock (host tests and measurements).
#[doc(hidden)]
pub fn server_config_with(
    provider: Arc<rustls::crypto::CryptoProvider>,
    time: Arc<dyn rustls::time_provider::TimeProvider>,
    chain: Vec<CertificateDer<'static>>,
    signer: Arc<dyn TlsSigner>,
) -> Result<ServerConfig, rustls::Error> {
    let spki = ed25519_spki(&signer.public_key());
    let key = Arc::new(RemoteKey { signer, spki });
    let certified = CertifiedKey::new(chain, key);
    certified.keys_match()?;
    let mut config = ServerConfig::builder_with_details(provider, time)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(OneCert(Arc::new(certified))));
    config.send_tls13_tickets = 0;
    config.max_early_data_size = 0;
    Ok(config)
}

/// What one served connection negotiated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServeSummary {
    pub version: ProtocolVersion,
    pub suite: rustls::CipherSuite,
    /// Request bytes received from the client.
    pub request_len: usize,
    /// Response bytes sent.
    pub response_len: usize,
}

/// Serves one connection: handshake, read the request until `handler` returns a
/// response (it sees all request bytes so far), send it, then `close_notify`.
pub fn serve_one<T: Transport>(
    config: Arc<ServerConfig>,
    transport: &mut T,
    handler: &mut dyn FnMut(&[u8]) -> Option<Vec<u8>>,
) -> Result<ServeSummary, Error> {
    let mut conn = UnbufferedServerConnection::new(config)?;
    let mut incoming = vec![0u8; RECORD_BUFFER];
    let mut incoming_used = 0usize;
    let mut outgoing: Vec<u8> = vec![0u8; RECORD_BUFFER];
    let mut outgoing_used = 0usize;

    let mut request: Vec<u8> = Vec::new();
    let mut response: Option<Vec<u8>> = None;

    for _ in 0..MAX_ITERATIONS {
        let UnbufferedStatus { mut discard, state } =
            conn.process_tls_records(&mut incoming[..incoming_used]);
        let state = match state {
            Ok(state) => state,
            Err(e) => {
                send_queued_alert(&mut conn, transport);
                return Err(Error::Tls(e));
            }
        };
        match state {
            ConnectionState::ReadTraffic(mut state) => {
                while let Some(record) = state.next_record() {
                    let AppDataRecord {
                        discard: d,
                        payload,
                    } = record?;
                    discard += d;
                    if request.len() + payload.len() > MAX_REQUEST {
                        return Err(Error::BufferLimit);
                    }
                    request.extend_from_slice(payload);
                }
                if response.is_none() {
                    response = handler(&request);
                }
            }
            ConnectionState::EncodeTlsData(mut state) => {
                grow_and_retry(&mut outgoing, &mut outgoing_used, |buf| {
                    match state.encode(buf) {
                        Ok(n) => Ok(n),
                        Err(EncodeError::InsufficientSize(e)) => Err(Some(e.required_size)),
                        Err(EncodeError::AlreadyEncoded) => Err(None),
                    }
                })?;
            }
            ConnectionState::TransmitTlsData(state) => {
                flush(transport, &outgoing, &mut outgoing_used)?;
                state.done();
            }
            ConnectionState::BlockedHandshake => {
                recv_more(transport, &mut incoming, &mut incoming_used)?;
            }
            ConnectionState::WriteTraffic(mut wt) => {
                if let Some(body) = response.as_ref() {
                    grow_and_retry(&mut outgoing, &mut outgoing_used, |buf| {
                        encrypt_result(wt.encrypt(body, buf))
                    })?;
                    grow_and_retry(&mut outgoing, &mut outgoing_used, |buf| {
                        encrypt_result(wt.queue_close_notify(buf))
                    })?;
                    flush(transport, &outgoing, &mut outgoing_used)?;
                    return Ok(ServeSummary {
                        version: conn
                            .protocol_version()
                            .unwrap_or(ProtocolVersion::Unknown(0)),
                        suite: conn
                            .negotiated_cipher_suite()
                            .map(|s| s.suite())
                            .unwrap_or(rustls::CipherSuite::Unknown(0)),
                        request_len: request.len(),
                        response_len: body.len(),
                    });
                } else if !recv_more_or_eof(transport, &mut incoming, &mut incoming_used)? {
                    return Err(Error::UnexpectedEof);
                }
            }
            ConnectionState::PeerClosed | ConnectionState::Closed => {
                return Err(Error::UnexpectedEof);
            }
            // Early data is off in `server_config`; any other state is a bug.
            _ => {
                return Err(Error::Tls(rustls::Error::General(String::from(
                    "exo-tls: unexpected unbuffered server state",
                ))))
            }
        }

        if discard != 0 {
            incoming.copy_within(discard..incoming_used, 0);
            incoming_used -= discard;
        }
    }
    Err(Error::TooManyIterations)
}

/// After a handshake error rustls queues a fatal alert; send it so the peer sees why
/// (for example `protocol_version` for a TLS 1.2-only client). Best effort.
fn send_queued_alert<T: Transport>(conn: &mut UnbufferedServerConnection, transport: &mut T) {
    let mut buf = [0u8; 64];
    for _ in 0..4 {
        let UnbufferedStatus { state, .. } = conn.process_tls_records(&mut []);
        match state {
            Ok(ConnectionState::EncodeTlsData(mut state)) => match state.encode(&mut buf) {
                Ok(n) => {
                    if transport.send(&buf[..n]).is_err() {
                        return;
                    }
                }
                Err(_) => return,
            },
            Ok(ConnectionState::TransmitTlsData(state)) => state.done(),
            _ => return,
        }
    }
}
