//! One request/response exchange over rustls' unbuffered client API.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use rustls::client::danger::ServerCertVerifier;
use rustls::client::{UnbufferedClientConnection, WebPkiServerVerifier};
use rustls::pki_types::ServerName;
use rustls::unbuffered::{
    AppDataRecord, ConnectionState, EncodeError, EncryptError, UnbufferedStatus,
};
use rustls::{ClientConfig, ProtocolVersion, RootCertStore};

/// Byte stream under TLS. `recv` returns 0 at end of stream.
pub trait Transport {
    fn send(&mut self, data: &[u8]) -> Result<(), i32>;
    fn recv(&mut self, buf: &mut [u8]) -> Result<usize, i32>;
}

/// Why an exchange failed.
#[derive(Debug)]
pub enum Error {
    /// rustls refused the peer, the certificate, or the record layer.
    Tls(rustls::Error),
    /// The transport failed (positive errno).
    Transport(i32),
    /// The peer closed TCP before the TLS session ended.
    UnexpectedEof,
    /// rustls asked for a larger buffer than [`MAX_RECORD_BUFFER`].
    BufferLimit,
    /// The state machine did not converge (defensive bound).
    TooManyIterations,
}

impl From<rustls::Error> for Error {
    fn from(e: rustls::Error) -> Self {
        Self::Tls(e)
    }
}

/// What a successful exchange negotiated and received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub version: ProtocolVersion,
    pub suite: rustls::CipherSuite,
    /// Application bytes received from the server.
    pub received: usize,
    /// The server ended the session with `close_notify` (not just a TCP close).
    pub clean_close: bool,
}

/// Client configuration: Exo crypto provider, `CLOCK_REALTIME` time, TLS 1.2 + 1.3.
pub fn client_config(roots: RootCertStore) -> Result<ClientConfig, rustls::Error> {
    Ok(ClientConfig::builder_with_details(
        Arc::new(exo_tls_provider::provider()),
        Arc::new(exo_tls_provider::ExoTimeProvider),
    )
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth())
}

/// Checks the certificates of servers against `roots`.
pub fn server_verifier(roots: RootCertStore) -> Result<Arc<dyn ServerCertVerifier>, rustls::Error> {
    let verifier = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::new(exo_tls_provider::provider())).build();
    verifier.map(|v| v as Arc<dyn ServerCertVerifier>).map_err(|e| rustls::Error::General(alloc::format!("{e}")))
}

/// Like [`client_config`], with another way to check certificates.
pub fn client_config_with(verifier: Arc<dyn ServerCertVerifier>) -> Result<ClientConfig, rustls::Error> {
    Ok(ClientConfig::builder_with_details(
        Arc::new(exo_tls_provider::provider()),
        Arc::new(exo_tls_provider::ExoTimeProvider),
    )
    .with_safe_default_protocol_versions()?
    .dangerous()
    .with_custom_certificate_verifier(verifier)
    .with_no_client_auth())
}

/// One full TLS record plus header and AEAD overhead (RFC 8446 §5.2: 2^14 + 256).
pub(crate) const RECORD_BUFFER: usize = 16 * 1024 + 256 + 5;
/// Hard cap on buffer growth requested by rustls.
pub const MAX_RECORD_BUFFER: usize = 64 * 1024;
pub(crate) const MAX_ITERATIONS: usize = 4096;

/// Handshake, send `request` once, pass every application byte to `sink`, then
/// close. Ends when the server sends `close_notify` or closes TCP after data.
pub fn exchange<T: Transport>(
    config: Arc<ClientConfig>,
    server_name: ServerName<'static>,
    transport: &mut T,
    request: &[u8],
    sink: &mut dyn FnMut(&[u8]),
) -> Result<Summary, Error> {
    let mut conn = UnbufferedClientConnection::new(config, server_name)?;
    let mut incoming = vec![0u8; RECORD_BUFFER];
    let mut incoming_used = 0usize;
    let mut outgoing: Vec<u8> = vec![0u8; RECORD_BUFFER];
    let mut outgoing_used = 0usize;

    let mut sent_request = false;
    let mut received = 0usize;

    for _ in 0..MAX_ITERATIONS {
        let UnbufferedStatus { mut discard, state } =
            conn.process_tls_records(&mut incoming[..incoming_used]);
        match state? {
            ConnectionState::ReadTraffic(mut state) => {
                while let Some(record) = state.next_record() {
                    let AppDataRecord {
                        discard: d,
                        payload,
                    } = record?;
                    discard += d;
                    received += payload.len();
                    sink(payload);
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
                if !sent_request {
                    grow_and_retry(&mut outgoing, &mut outgoing_used, |buf| {
                        encrypt_result(wt.encrypt(request, buf))
                    })?;
                    flush(transport, &outgoing, &mut outgoing_used)?;
                    sent_request = true;
                } else if !recv_more_or_eof(transport, &mut incoming, &mut incoming_used)? {
                    // TCP closed without close_notify: accepted only after some data
                    // (HTTP/1.1 `Connection: close` servers do this); reported as unclean.
                    if received == 0 {
                        return Err(Error::UnexpectedEof);
                    }
                    return Ok(summary(&conn, received, false));
                }
            }
            // The server sent close_notify: the response is complete.
            ConnectionState::PeerClosed | ConnectionState::Closed => {
                return Ok(summary(&conn, received, true));
            }
            // Early data is never enabled in `client_config`; any other state is a bug.
            _ => {
                return Err(Error::Tls(rustls::Error::General(
                    alloc::string::String::from("exo-tls-client: unexpected unbuffered state"),
                )))
            }
        }

        if discard != 0 {
            incoming.copy_within(discard..incoming_used, 0);
            incoming_used -= discard;
        }
    }
    Err(Error::TooManyIterations)
}

fn summary(conn: &UnbufferedClientConnection, received: usize, clean_close: bool) -> Summary {
    Summary {
        version: conn
            .protocol_version()
            .unwrap_or(ProtocolVersion::Unknown(0)),
        suite: conn
            .negotiated_cipher_suite()
            .map(|s| s.suite())
            .unwrap_or(rustls::CipherSuite::Unknown(0)),
        received,
        clean_close,
    }
}

pub(crate) fn encrypt_result(r: Result<usize, EncryptError>) -> Result<usize, Option<usize>> {
    match r {
        Ok(n) => Ok(n),
        Err(EncryptError::InsufficientSize(e)) => Err(Some(e.required_size)),
        Err(_) => Err(None),
    }
}

/// Runs `f` on the free tail of `buf`; grows `buf` once if rustls asks for more room.
pub(crate) fn grow_and_retry(
    buf: &mut Vec<u8>,
    used: &mut usize,
    mut f: impl FnMut(&mut [u8]) -> Result<usize, Option<usize>>,
) -> Result<(), Error> {
    let written = match f(&mut buf[*used..]) {
        Ok(n) => n,
        Err(Some(required)) => {
            let new_len = used.checked_add(required).ok_or(Error::BufferLimit)?;
            if new_len > MAX_RECORD_BUFFER {
                return Err(Error::BufferLimit);
            }
            buf.resize(new_len, 0);
            f(&mut buf[*used..]).map_err(|_| Error::BufferLimit)?
        }
        Err(None) => {
            return Err(Error::Tls(rustls::Error::General(
                alloc::string::String::from("exo-tls-client: record encoding refused"),
            )))
        }
    };
    *used += written;
    Ok(())
}

pub(crate) fn flush<T: Transport>(t: &mut T, out: &[u8], used: &mut usize) -> Result<(), Error> {
    if *used > 0 {
        t.send(&out[..*used]).map_err(Error::Transport)?;
        *used = 0;
    }
    Ok(())
}

pub(crate) fn recv_more<T: Transport>(
    t: &mut T,
    buf: &mut Vec<u8>,
    used: &mut usize,
) -> Result<(), Error> {
    if recv_more_or_eof(t, buf, used)? {
        Ok(())
    } else {
        Err(Error::UnexpectedEof)
    }
}

/// Reads into the free tail of `buf`; `Ok(false)` at end of stream.
pub(crate) fn recv_more_or_eof<T: Transport>(
    t: &mut T,
    buf: &mut Vec<u8>,
    used: &mut usize,
) -> Result<bool, Error> {
    if *used == buf.len() {
        if buf.len() >= MAX_RECORD_BUFFER {
            return Err(Error::BufferLimit);
        }
        let grown = (buf.len() * 2).min(MAX_RECORD_BUFFER);
        buf.resize(grown, 0);
    }
    let n = t.recv(&mut buf[*used..]).map_err(Error::Transport)?;
    *used += n;
    Ok(n > 0)
}
