//! Keeps the date right, with the time servers of the signed policy.
//!
//! Every answer is authenticated (NTS): nobody on the way can move the clock, and with it the
//! certificates that are still good. When several servers are given, most of them must agree.
//!
//! This runs beside the resolutions, that must not wait for it. It has no right of its own on the
//! network: the Arbiter opens the way to each server ([`Door`]).

use std::string::String;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::vec::Vec;

use exo_net_policy_server::any_date::AnyDate;
use exo_netpolicy::pacts::TimeServer;
use exo_nts::choice::{agree, Exchange, Sample};
use exo_nts::ke::{self, Keys, ALPN, MAX_COOKIES, MAX_MESSAGE};
use exo_nts::packet::{PacketError, Request, MAX_PACKET, RANDOM};
use exo_syscall::net::{self, SockAddrIn, Timeval, AF_INET, SOCK_DGRAM, SO_RCVTIMEO};
use exo_syscall_abi as sys;
use exo_tls_client::rustls::pki_types::ServerName;
use exo_tls_client::rustls::{KeyLog, RootCertStore};
use exo_tls_client::{client_config_with, server_verifier, ClientSession, ExoTcp};

use crate::log;

const NS: u64 = 1_000_000_000;
/// 2026-01-01: no date before it can be right.
const NOT_BEFORE: u64 = 1_767_225_600 * NS;
const TLS_TIMEOUT_SECS: i64 = 5;
/// Questions to each server: the fastest answer is the most precise.
const QUESTIONS: usize = 4;
/// A smaller error is not worth a jump of the clock.
const TOLERATED_NS: u64 = 50_000_000;
const EVERY: Duration = Duration::from_secs(3600);
const FIRST_RETRY: Duration = Duration::from_secs(4);

/// What the clock asks the Arbiter.
pub enum Ask {
    /// Addresses of a time server, open for TCP on `port`.
    Find { name: String, port: u16 },
    /// Opens UDP to one address.
    Admit { ip: u32, port: u16 },
}

pub struct Door {
    pub asks: Sender<Ask>,
    pub answers: Receiver<Result<Vec<u32>, i32>>,
}

impl Door {
    fn ask(&self, ask: Ask) -> Result<Vec<u32>, String> {
        self.asks.send(ask).map_err(|_| String::from("the Arbiter has stopped"))?;
        let answer = self.answers.recv().map_err(|_| String::from("the Arbiter has stopped"))?;
        answer.map_err(|errno| format!("errno {errno}"))
    }
}

/// Keeps the secret that RFC 8915 derives its keys from. A TLS 1.2 session has none.
#[derive(Debug, Default)]
struct Exporter(Mutex<Vec<u8>>);

impl KeyLog for Exporter {
    fn log(&self, label: &str, _client_random: &[u8], secret: &[u8]) {
        if label == "EXPORTER_SECRET" {
            if let Ok(mut kept) = self.0.lock() {
                *kept = secret.to_vec();
            }
        }
    }
}

struct Session {
    keys: Keys,
    /// Each one is used once.
    cookies: Vec<Vec<u8>>,
    ip: u32,
    port: u16,
    /// To be checked against the date that the server gives.
    certificate: Arc<AnyDate>,
}

struct Server {
    config: TimeServer,
    session: Option<Session>,
}

fn clock_ns(clock: u64) -> u64 {
    let mut time = [0i64; 2];
    // SAFETY: `time` is a valid, writable 16-byte `timespec`.
    let rc = unsafe { sys::syscall2(sys::SYS_CLOCK_GETTIME, clock, time.as_mut_ptr() as u64) };
    if rc != 0 { 0 } else { time[0] as u64 * NS + time[1] as u64 }
}

fn date() -> u64 {
    clock_ns(0)
}

fn monotonic() -> u64 {
    clock_ns(1)
}

fn set_date(ns: u64) -> Result<(), i64> {
    let time = [(ns / NS) as i64, (ns % NS) as i64];
    // SAFETY: `time` is a valid 16-byte `timespec` for the duration of the call.
    match unsafe { sys::syscall2(sys::SYS_CLOCK_SETTIME, 0, time.as_ptr() as u64) } {
        0 => Ok(()),
        errno => Err(errno),
    }
}

impl Session {
    /// Gets keys and cookies from the server, inside TLS.
    fn open(server: &TimeServer, roots: &RootCertStore, door: &Door) -> Result<Self, String> {
        let exporter = Arc::new(Exporter::default());
        let tls = |e| format!("TLS: {e}");
        let certificate = AnyDate::new(server_verifier(roots.clone()).map_err(tls)?);
        let mut config = client_config_with(certificate.clone()).map_err(tls)?;
        config.alpn_protocols = vec![ALPN.to_vec()];
        config.key_log = exporter.clone();
        let config = Arc::new(config);
        let name = ServerName::try_from(server.name.clone()).map_err(|_| String::from("bad name"))?;
        let addresses = door.ask(Ask::Find { name: server.name.clone(), port: server.port })?;
        let mut why = String::from("no address");
        for ip in addresses {
            let answer = ExoTcp::connect(ip.to_be_bytes(), server.port, TLS_TIMEOUT_SECS)
                .map_err(|errno| format!("connect: errno {errno}"))
                .and_then(|tcp| ClientSession::connect(config.clone(), name.clone(), tcp).map_err(|e| format!("TLS: {e:?}")))
                .and_then(|mut session| {
                    if session.alpn() != Some(ALPN) {
                        return Err(String::from("not a time server"));
                    }
                    let whole = |bytes: &[u8]| ke::message_len(bytes).or((bytes.len() > MAX_MESSAGE).then_some(bytes.len()));
                    session.roundtrip(&ke::request(), &whole).map_err(|e| format!("TLS: {e:?}"))
                })
                .and_then(|message| ke::parse(&message).map_err(|e| format!("{e:?}")));
            let granted = match answer {
                Ok(granted) => granted,
                Err(reason) => {
                    why = reason;
                    continue;
                }
            };
            let secret = exporter.0.lock().map(|secret| secret.clone()).unwrap_or_default();
            let keys = Keys::from_exporter_secret(&secret).ok_or("not TLS 1.3")?;
            let ip = granted.address.map_or(ip, u32::from_be_bytes);
            door.ask(Ask::Admit { ip, port: granted.port })?;
            return Ok(Self { keys, cookies: granted.cookies, ip, port: granted.port, certificate });
        }
        Err(why)
    }

    /// Asks once. `Ok(None)`: no answer in time.
    fn ask(&mut self, socket: i32) -> Result<Option<Sample>, String> {
        const WAIT_NS: u64 = 1_500_000_000;
        let cookie = self.cookies.pop().ok_or("no cookie left")?;
        let mut random = [0u8; RANDOM];
        if exo_syscall::process::getrandom(&mut random, 0) != Ok(RANDOM) {
            return Err(String::from("no random numbers"));
        }
        let room = (MAX_PACKET - 200) / (cookie.len() + 4);
        let more = (MAX_COOKIES - 1 - self.cookies.len().min(MAX_COOKIES - 1)).min(room.saturating_sub(1));
        let request = Request::new(&cookie, more, &self.keys.to_server, &random);
        let (sent, started) = (date(), monotonic());
        net::sendto(socket, &request.bytes, 0, None).map_err(|e| format!("send: errno {}", e.0))?;
        while monotonic().saturating_sub(started) < WAIT_NS {
            let mut packet = [0u8; MAX_PACKET + 1];
            let Ok(size) = net::recvfrom(socket, &mut packet, 0, None) else { continue };
            let elapsed = monotonic().saturating_sub(started);
            match request.check(&packet[..size], &self.keys.to_client) {
                Ok(reply) => {
                    let sample = Sample::new(Exchange { sent, elapsed }, &reply, NOT_BEFORE);
                    self.cookies.extend(reply.cookies);
                    self.cookies.truncate(MAX_COOKIES);
                    return Ok(sample);
                }
                // Somebody else speaks, or repeats: the right answer may still come.
                Err(PacketError::NotOurs) => {}
                Err(PacketError::Refused(why)) => {
                    return Err(format!("refused: {}", String::from_utf8_lossy(&why)));
                }
                Err(PacketError::NotSynchronized) => return Err(String::from("its own clock is not right")),
            }
        }
        Ok(None)
    }
}

fn udp_socket(ip: u32, port: u16) -> Result<i32, String> {
    let failed = |e: exo_syscall::SysError| format!("socket: errno {}", e.0);
    let socket = net::socket(AF_INET, SOCK_DGRAM, 0).map_err(failed)?;
    let address = SockAddrIn {
        sin_family: AF_INET as u16,
        sin_port: port.to_be(),
        sin_addr: ip.to_be_bytes(),
        sin_zero: [0; 8],
    };
    let ready = net::set_socket_timeout(socket, SO_RCVTIMEO, Timeval { tv_sec: 0, tv_usec: 300_000 })
        .and_then(|()| net::connect(socket, &address).map(drop));
    ready.map(|()| socket).map_err(|e| {
        close(socket);
        failed(e)
    })
}

fn close(fd: i32) {
    // SAFETY: `fd` was returned by `socket`, and is closed once.
    unsafe {
        let _ = sys::syscall1(sys::SYS_CLOSE, fd as u64);
    }
}

impl Server {
    /// The most precise of a few answers.
    fn measure(&mut self, roots: &RootCertStore, door: &Door) -> Result<Sample, String> {
        let mut session = match self.session.take() {
            Some(session) => session,
            None => Session::open(&self.config, roots, door)?,
        };
        // The admission may have expired since the last time.
        door.ask(Ask::Admit { ip: session.ip, port: session.port })?;
        let socket = udp_socket(session.ip, session.port)?;
        let mut best: Option<Sample> = None;
        let mut result = Ok(());
        for _ in 0..QUESTIONS {
            match session.ask(socket) {
                Ok(Some(sample)) if best.is_none_or(|best| sample.error < best.error) => best = Some(sample),
                Ok(_) => {}
                Err(why) => {
                    result = Err(why);
                    break;
                }
            }
        }
        close(socket);
        if let Some(given) = best.map(|best| date().saturating_add_signed(best.offset)) {
            if !session.certificate.is_valid_at(given / NS) {
                return Err(String::from("its certificate was not good at the date that it gives"));
            }
        }
        // After an error or silence, the next time starts from new keys.
        if result.is_ok() && best.is_some() && !session.cookies.is_empty() {
            self.session = Some(session);
        }
        match best {
            Some(sample) => Ok(sample),
            None => Err(result.err().unwrap_or(String::from("no answer"))),
        }
    }
}

/// Never returns: asks every hour, sooner after a failure.
pub fn keep(servers: Vec<TimeServer>, roots: RootCertStore, door: Door) {
    let mut servers: Vec<Server> = servers.into_iter().map(|config| Server { config, session: None }).collect();
    let mut wait = FIRST_RETRY;
    let mut was_right = false;
    loop {
        let mut samples = Vec::new();
        for server in &mut servers {
            match server.measure(&roots, &door) {
                Ok(sample) => samples.push(sample),
                Err(why) => log(&format!("time server {}: {why}", server.config.name)),
            }
        }
        match agree(&samples, servers.len()) {
            Some(correction) => {
                let ms = correction.offset / 1_000_000;
                if correction.offset.unsigned_abs() > TOLERATED_NS {
                    let new = date().saturating_add_signed(correction.offset);
                    match set_date(new) {
                        Ok(()) => log(&format!("clock set: {ms:+} ms, {} of {} servers", samples.len(), servers.len())),
                        Err(errno) => log(&format!("cannot set the clock: errno {errno}")),
                    }
                } else if !was_right {
                    log(&format!("clock right: {ms:+} ms, {} of {} servers", samples.len(), servers.len()));
                }
                was_right = true;
                wait = EVERY;
            }
            None => {
                if !samples.is_empty() {
                    log(&format!("{} of {} time servers answer, and most do not agree: clock not changed", samples.len(), servers.len()));
                }
                wait = if wait == EVERY { FIRST_RETRY } else { (wait * 2).min(EVERY) };
            }
        }
        std::thread::sleep(wait);
    }
}
