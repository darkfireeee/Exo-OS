//! A persistent TLS client session: one handshake, then any number of
//! request/response exchanges (DNS over TLS keeps one connection open).

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use rustls::client::UnbufferedClientConnection;
use rustls::pki_types::ServerName;
use rustls::unbuffered::{AppDataRecord, ConnectionState, EncodeError, UnbufferedStatus};
use rustls::ClientConfig;

use crate::client::{
    encrypt_result, flush, grow_and_retry, recv_more, recv_more_or_eof, Error, Transport,
    MAX_ITERATIONS, RECORD_BUFFER,
};

/// Most application bytes buffered while waiting for a complete response.
pub const MAX_PENDING: usize = 64 * 1024;

pub struct ClientSession<T: Transport> {
    conn: UnbufferedClientConnection,
    transport: T,
    incoming: Vec<u8>,
    incoming_used: usize,
    outgoing: Vec<u8>,
    outgoing_used: usize,
    /// Application bytes received and not yet returned.
    app: Vec<u8>,
    open: bool,
}

impl<T: Transport> ClientSession<T> {
    /// Handshake over `transport`; returns once the session can carry data.
    pub fn connect(
        config: Arc<ClientConfig>,
        server_name: ServerName<'static>,
        transport: T,
    ) -> Result<Self, Error> {
        let mut s = Self {
            conn: UnbufferedClientConnection::new(config, server_name)?,
            transport,
            incoming: vec![0u8; RECORD_BUFFER],
            incoming_used: 0,
            outgoing: vec![0u8; RECORD_BUFFER],
            outgoing_used: 0,
            app: Vec::new(),
            open: true,
        };
        s.drive(None, &mut |_| true)?;
        Ok(s)
    }

    /// The session has not seen an error or a close from the peer.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// The protocol chosen by the server among those of the configuration.
    pub fn alpn(&self) -> Option<&[u8]> {
        self.conn.alpn_protocol()
    }

    /// Send `request`, then read until `frame_len` reports a complete response
    /// at the start of the received bytes; return exactly that response.
    /// Bytes after it stay buffered for the next call.
    pub fn roundtrip(
        &mut self,
        request: &[u8],
        frame_len: &dyn Fn(&[u8]) -> Option<usize>,
    ) -> Result<Vec<u8>, Error> {
        if !self.open {
            return Err(Error::UnexpectedEof);
        }
        let result = self.drive(Some(request), &mut |app| frame_len(app).is_some());
        if result.is_err() {
            self.open = false;
        }
        result?;
        let n = frame_len(&self.app).ok_or(Error::UnexpectedEof)?;
        let out = self.app[..n].to_vec();
        self.app.drain(..n);
        Ok(out)
    }

    /// Send `close_notify` (best effort) and give the transport back.
    pub fn close(mut self) -> T {
        if self.open {
            let UnbufferedStatus { state, .. } = self
                .conn
                .process_tls_records(&mut self.incoming[..self.incoming_used]);
            if let Ok(ConnectionState::WriteTraffic(mut wt)) = state {
                let used = &mut self.outgoing_used;
                if grow_and_retry(&mut self.outgoing, used, |buf| {
                    encrypt_result(wt.queue_close_notify(buf))
                })
                .is_ok()
                {
                    let _ = flush(&mut self.transport, &self.outgoing, &mut self.outgoing_used);
                }
            }
        }
        self.transport
    }

    /// Run the state machine: send `request` once (if any), then return when
    /// the connection can write and `done(app)` holds.
    fn drive(
        &mut self,
        request: Option<&[u8]>,
        done: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<(), Error> {
        let mut sent = request.is_none();
        for _ in 0..MAX_ITERATIONS {
            let UnbufferedStatus { mut discard, state } = self
                .conn
                .process_tls_records(&mut self.incoming[..self.incoming_used]);
            match state? {
                ConnectionState::ReadTraffic(mut state) => {
                    while let Some(record) = state.next_record() {
                        let AppDataRecord {
                            discard: d,
                            payload,
                        } = record?;
                        discard += d;
                        if self.app.len() + payload.len() > MAX_PENDING {
                            return Err(Error::BufferLimit);
                        }
                        self.app.extend_from_slice(payload);
                    }
                }
                ConnectionState::EncodeTlsData(mut state) => {
                    grow_and_retry(
                        &mut self.outgoing,
                        &mut self.outgoing_used,
                        |buf| match state.encode(buf) {
                            Ok(n) => Ok(n),
                            Err(EncodeError::InsufficientSize(e)) => Err(Some(e.required_size)),
                            Err(EncodeError::AlreadyEncoded) => Err(None),
                        },
                    )?;
                }
                ConnectionState::TransmitTlsData(state) => {
                    flush(&mut self.transport, &self.outgoing, &mut self.outgoing_used)?;
                    state.done();
                }
                ConnectionState::BlockedHandshake => {
                    recv_more(
                        &mut self.transport,
                        &mut self.incoming,
                        &mut self.incoming_used,
                    )?;
                }
                ConnectionState::WriteTraffic(mut wt) => {
                    if !sent {
                        let req = request.unwrap_or(&[]);
                        grow_and_retry(&mut self.outgoing, &mut self.outgoing_used, |buf| {
                            encrypt_result(wt.encrypt(req, buf))
                        })?;
                        flush(&mut self.transport, &self.outgoing, &mut self.outgoing_used)?;
                        sent = true;
                    } else if done(&self.app) {
                        self.compact(discard);
                        return Ok(());
                    } else if !recv_more_or_eof(
                        &mut self.transport,
                        &mut self.incoming,
                        &mut self.incoming_used,
                    )? {
                        self.open = false;
                        return Err(Error::UnexpectedEof);
                    }
                }
                ConnectionState::PeerClosed | ConnectionState::Closed => {
                    self.open = false;
                    self.compact(discard);
                    return if sent && done(&self.app) {
                        Ok(())
                    } else {
                        Err(Error::UnexpectedEof)
                    };
                }
                _ => {
                    return Err(Error::Tls(rustls::Error::General(
                        alloc::string::String::from("exo-tls-client: unexpected unbuffered state"),
                    )))
                }
            }
            self.compact(discard);
        }
        Err(Error::TooManyIterations)
    }

    fn compact(&mut self, discard: usize) {
        if discard != 0 {
            self.incoming.copy_within(discard..self.incoming_used, 0);
            self.incoming_used -= discard;
        }
    }
}

/// `frame_len` for DNS over TCP/TLS (RFC 7766 §8): a 2-byte length prefix.
pub fn dns_tcp_frame_len(buf: &[u8]) -> Option<usize> {
    if buf.len() < 2 {
        return None;
    }
    let n = 2 + u16::from_be_bytes([buf[0], buf[1]]) as usize;
    (buf.len() >= n).then_some(n)
}
