//! `net_policy_server` — the network policy Arbiter (network/TLS plan, phase 4).
//!
//! 1. Loads `/etc/exonet/pacts.signed` (EXOPACT1 + EXOSIG01, verified against
//!    `NET_PACTS_PUBLIC_KEY`). Without a valid file the network stays frozen
//!    (loopback only): fail-closed.
//! 2. Pushes the static admissions and the mode to the Engine (`network_server`).
//! 3. Serves `net_resolve` calls made by the kernel bridge: Pact decision, DNS
//!    (DNS over TLS by default, through a persistent session), admissions
//!    installed in the Engine *before* the caller gets the addresses.
//! 4. Keeps the date right, with the time servers of the policy ([`clock`]).
//! 5. Keeps the reference copy of every admission and re-pushes it when the
//!    Engine restarts.

mod clock;

use std::net::{IpAddr, SocketAddr};
use std::string::String;
use std::sync::mpsc;
use std::sync::Arc;
use std::vec::Vec;

use exo_net_policy_server::any_date::AnyDate;
use exo_net_policy_server::cache::DnsCache;
use exo_net_policy_server::plan::admissions_for;
use exo_netpolicy::admissions::{Admission, AdmissionTable};
use exo_netpolicy::dns::{self, Answer, DnsError, Kind};
use exo_netpolicy::name::HostName;
use exo_netpolicy::pacts::{Decision, Policy, PolicyError, Requester, Transport, ARBITER_CLASS, POLICY_PATH};
use exo_netpolicy::NET_PACTS_PUBLIC_KEY;
use exo_syscall::net::{self, Timeval, SOCK_DGRAM, SO_RCVTIMEO, SO_SNDTIMEO};
use exo_syscall_abi as sys;
use exo_syscall_abi::Ip;
use exo_tls_client::rustls::pki_types::ServerName;
use exo_tls_client::rustls::{ClientConfig, RootCertStore};
use exo_tls_client::{ClientSession, ExoTcp};

const ENDPOINT: u64 = sys::NET_POLICY_SERVER_ENDPOINT;
const ENDPOINT_NAME: &[u8] = b"net_policy_server";
const ACK_ENDPOINT_NAME: &[u8] = b"net_policy_ack";
const ACK_ENDPOINT_TAG: u64 = 0x4E50_4143; // "NPAC"
const ROOTS_PATH: &[u8] = b"/etc/exo-tls/roots.signed\0";
const RECV_BUF: usize = 256;
const CALL_HEADER: usize = 24;
/// Even (bit 0 is `IPC_FLAG_TIMEOUT`).
const LOOP_RECV_TIMEOUT_MS: u64 = 500;
const ACK_TIMEOUT_MS: u64 = 2_000;
const DNS_TIMEOUT_SECS: i64 = 4;
/// Reference copy of the admissions (same capacity as the Engine's table).
const MIRROR_CAPACITY: usize = 1024;

const EACCES: i32 = -13;
const EAGAIN: i32 = -11;
const EINVAL: i32 = -22;
const ENOENT: i32 = -2;
const ENOBUFS: i32 = -105;
const ETIMEDOUT: i32 = -110;

fn log(msg: &str) {
    let line = format!("net_policy_server: {msg}\n");
    // SAFETY: `line` is a valid buffer for the duration of the call.
    unsafe {
        let _ = sys::syscall3(sys::SYS_EXO_LOG, line.as_ptr() as u64, line.len() as u64, 1);
    }
}

fn monotonic_ms() -> u64 {
    let mut ts = [0i64; 2];
    // SAFETY: `ts` is a valid, writable 16-byte `timespec`.
    let rc = unsafe { sys::syscall2(sys::SYS_CLOCK_GETTIME, 1, ts.as_mut_ptr() as u64) };
    if rc != 0 || ts[0] < 0 || ts[1] < 0 {
        return 0;
    }
    (ts[0] as u64)
        .saturating_mul(1000)
        .saturating_add(ts[1] as u64 / 1_000_000)
}

fn random_u16() -> u16 {
    let mut b = [0u8; 2];
    match exo_syscall::process::getrandom(&mut b, 0) {
        Ok(2) => u16::from_le_bytes(b),
        // Never send a predictable query ID: fall back to the clock only if the
        // kernel refuses, and say so.
        _ => {
            log("getrandom failed; DNS query ID from the clock");
            monotonic_ms() as u16 ^ 0x5A5A
        }
    }
}

fn read_file(path: &[u8], max: usize) -> Result<Vec<u8>, i64> {
    // SAFETY: `path` is NUL-terminated; scalar flags.
    let fd = unsafe {
        sys::syscall4(
            sys::SYS_OPENAT,
            -100i64 as u64,
            path.as_ptr() as u64,
            sys::O_RDONLY,
            0,
        )
    };
    if fd < 0 {
        return Err(fd);
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let res = loop {
        // SAFETY: `buf` is writable for `buf.len()` bytes.
        let n = unsafe {
            sys::syscall3(
                sys::SYS_READ,
                fd as u64,
                buf.as_mut_ptr() as u64,
                buf.len() as u64,
            )
        };
        if n < 0 {
            break Err(n);
        }
        if n == 0 {
            break Ok(());
        }
        out.extend_from_slice(&buf[..n as usize]);
        if out.len() > max {
            break Err(sys::EFBIG);
        }
    };
    // SAFETY: `fd` was opened above and is closed once.
    unsafe {
        let _ = sys::syscall1(sys::SYS_CLOSE, fd as u64);
    }
    res.map(|()| out)
}

/// One upstream resolver and its open DNS-over-TLS session, if any.
struct Upstream {
    cfg: exo_netpolicy::pacts::Resolver,
    session: Option<ClientSession<ExoTcp>>,
}

struct Arbiter {
    policy: Option<Policy>,
    upstreams: Vec<Upstream>,
    tls: Option<Arc<ClientConfig>>,
    /// For the names of the time servers only.
    tls_any_date: Option<Arc<ClientConfig>>,
    cache: DnsCache,
    mirror: Box<AdmissionTable<MIRROR_CAPACITY>>,
    static_entries: Vec<sys::AdmitEntry>,
    ack_ep: u64,
    engine_pid: Option<u32>,
    /// Kinds of addresses that the machine can speak to, as the Engine said last.
    reaches: u32,
    seq: u32,
    /// Questions of the clock, and where their answers go.
    clock: Option<(mpsc::Receiver<clock::Ask>, mpsc::Sender<Result<Vec<Ip>, i32>>)>,
}

impl Arbiter {
    fn new(ack_ep: u64) -> Self {
        Self {
            policy: None,
            upstreams: Vec::new(),
            tls: None,
            tls_any_date: None,
            cache: DnsCache::new(),
            mirror: Box::new(AdmissionTable::new()),
            static_entries: Vec::new(),
            ack_ep,
            engine_pid: None,
            reaches: 0,
            seq: 0,
            clock: None,
        }
    }

    // ── Clock ───────────────────────────────────────────────────────────────

    /// Starts to follow the time servers of the policy, if it has some.
    fn start_clock(&mut self) {
        let servers = self.policy.as_ref().map(|p| p.time_servers.clone()).unwrap_or_default();
        if servers.is_empty() {
            return;
        }
        let Some(roots) = load_roots() else { return };
        // The name of a time server is asked before the date is known. A wrong answer leads to a server
        // without the right certificate, and to no date.
        self.tls_any_date = exo_tls_client::server_verifier(roots.clone())
            .and_then(|verifier| exo_tls_client::client_config_with(AnyDate::new(verifier)))
            .ok()
            .map(Arc::new);
        let ((asks, asked), (answer, answers)) = (mpsc::channel(), mpsc::channel());
        let door = clock::Door { asks, answers };
        match std::thread::Builder::new().spawn(move || clock::keep(servers, roots, door)) {
            Ok(_) => self.clock = Some((asked, answer)),
            Err(e) => log(&format!("cannot start the clock: {e}")),
        }
    }

    fn serve_clock(&mut self) {
        while let Some(ask) = self.clock.as_ref().and_then(|(asked, _)| asked.try_recv().ok()) {
            let answer = self.open_for_clock(ask);
            if let Some((_, answers)) = &self.clock {
                if answers.send(answer).is_err() {
                    self.clock = None;
                }
            }
        }
    }

    fn take_sessions(&mut self) -> Vec<Option<ClientSession<ExoTcp>>> {
        self.upstreams.iter_mut().map(|upstream| upstream.session.take()).collect()
    }

    /// The time servers are in the signed policy: the Arbiter reaches them in its own name.
    fn open_for_clock(&mut self, ask: clock::Ask) -> Result<Vec<Ip>, i32> {
        let (addresses, port, proto) = match ask {
            clock::Ask::Find { name, port } => {
                let name = HostName::parse(name.as_bytes()).map_err(|_| EINVAL)?;
                // Not with the sessions of the others, that need certificates good today.
                let usual = (core::mem::replace(&mut self.tls, self.tls_any_date.clone()), self.take_sessions());
                let answer = self.query_upstreams(&name);
                (self.tls, _) = (usual.0, self.take_sessions());
                self.upstreams.iter_mut().zip(usual.1).for_each(|(upstream, session)| upstream.session = session);
                let answer = answer?;
                (answer.addrs().to_vec(), port, sys::ADMIT_PROTO_TCP)
            }
            clock::Ask::Admit { ip, port } => (vec![ip], port, sys::ADMIT_PROTO_UDP),
        };
        const ADMITTED_SECS: u32 = 300;
        let arbiter = sys::subject_from_class(ARBITER_CLASS);
        let (entries, kept) = admissions_for(arbiter, 0, proto, &[port], &addresses, sys::RESOLVE_MAX_ADDRS as u16, ADMITTED_SECS);
        self.install(&entries, monotonic_ms())?;
        Ok(addresses[..kept].to_vec())
    }

    fn load_policy(&mut self) {
        let signed = match read_file(POLICY_PATH, 256 * 1024) {
            Ok(b) => b,
            Err(rc) => {
                log(&format!("no policy file /etc/exonet/pacts.signed (errno {rc}): network frozen, loopback only"));
                return;
            }
        };
        let policy = match Policy::load_signed(&signed, &NET_PACTS_PUBLIC_KEY) {
            Ok(p) => p,
            Err(e) => {
                let why = match e {
                    PolicyError::Unsigned => "not signed",
                    PolicyError::BadSignature => "signature does not verify",
                    PolicyError::Malformed => "malformed",
                };
                log(&format!(
                    "refused /etc/exonet/pacts.signed ({why}): network frozen, loopback only"
                ));
                return;
            }
        };
        log(&format!(
            "policy verified: {} pacts, {} resolvers, {} time servers, mode {}, admissions {}..{} s",
            policy.pacts.len(),
            policy.resolvers.len(),
            policy.time_servers.len(),
            if policy.mode == sys::POLICY_MODE_ENFORCE {
                "enforce"
            } else {
                "observe"
            },
            policy.ttl_floor,
            policy.ttl_ceiling
        ));
        if policy
            .resolvers
            .iter()
            .any(|r| r.transport == Transport::Dot)
        {
            self.tls = load_tls_config();
        }
        self.upstreams = policy
            .resolvers
            .iter()
            .map(|r| Upstream {
                cfg: r.clone(),
                session: None,
            })
            .collect();
        self.static_entries = policy.static_admissions();
        self.policy = Some(policy);
    }

    // ── Engine link ─────────────────────────────────────────────────────────

    /// Push (if the Engine is new or `force`): reset, static admissions, the
    /// mirror's live admissions, then the mode.
    fn sync_engine(&mut self, force: bool) {
        let pid = sys::endpoint_owner_pid(sys::NETWORK_SERVER_ENDPOINT);
        if pid.is_none() || (!force && pid == self.engine_pid) {
            return;
        }
        let Some(mode) = self.policy.as_ref().map(|p| p.mode) else {
            // No valid policy: the Engine starts frozen and stays so.
            self.engine_pid = pid;
            return;
        };
        let now = monotonic_ms();
        let mut entries = self.static_entries.clone();
        entries.extend(self.mirror.live(now).filter_map(|a| a.to_entry(now)));
        let ok = self.send_ctrl(sys::POLICY_OP_RESET, 0, &[]).is_ok()
            && entries
                .chunks(sys::POLICY_CTRL_MAX_ENTRIES)
                .all(|c| self.send_ctrl(sys::POLICY_OP_ADMIT, 0, c).is_ok())
            && self.send_ctrl(sys::POLICY_OP_SET_MODE, mode, &[]).is_ok();
        if ok {
            log(&format!(
                "engine pid {} synced: {} admissions",
                pid.unwrap_or(0),
                entries.len()
            ));
            self.engine_pid = pid;
        } else {
            log("engine sync failed; retrying");
        }
    }

    /// One control envelope to the Engine, waiting for its ack.
    fn send_ctrl(&mut self, op: u8, mode: u8, entries: &[sys::AdmitEntry]) -> Result<u32, i32> {
        self.seq = self.seq.wrapping_add(1);
        let hdr = sys::PolicyCtrlHeader {
            op,
            count: entries.len() as u8,
            mode,
            _pad: 0,
            seq: self.seq,
            reply_ep: self.ack_ep,
        };
        let mut msg = sys::DriverCtrlMsg::zeroed();
        msg.msg_type = sys::NET_CTRL_POLICY;
        let hs = core::mem::size_of::<sys::PolicyCtrlHeader>();
        let es = core::mem::size_of::<sys::AdmitEntry>();
        // SAFETY: header and entries are plain `repr(C)` data and fit in the
        // 192-byte payload (`count <= POLICY_CTRL_MAX_ENTRIES`).
        unsafe {
            core::ptr::write_unaligned(msg.payload.as_mut_ptr() as *mut sys::PolicyCtrlHeader, hdr);
            for (i, e) in entries.iter().enumerate() {
                core::ptr::write_unaligned(
                    msg.payload[hs + i * es..].as_mut_ptr() as *mut sys::AdmitEntry,
                    *e,
                );
            }
        }
        // SAFETY: `msg` is a valid 200-byte envelope for the duration of the call.
        let rc = unsafe {
            sys::syscall6(
                sys::SYS_IPC_SEND,
                sys::NETWORK_SERVER_ENDPOINT,
                &msg as *const sys::DriverCtrlMsg as u64,
                core::mem::size_of::<sys::DriverCtrlMsg>() as u64,
                sys::IPC_FLAG_INJECT_SRC_PID | sys::ipc_send_timeout_flags(ACK_TIMEOUT_MS),
                0,
                0,
            )
        };
        if rc < 0 {
            return Err(rc as i32);
        }
        let deadline = monotonic_ms() + ACK_TIMEOUT_MS;
        loop {
            let mut ack = sys::DriverCtrlMsg::zeroed();
            match sys::recv_ipc_timeout(self.ack_ep, &mut ack, 200) {
                Ok(true) if ack.msg_type == sys::NET_CTRL_POLICY_ACK => {
                    // SAFETY: `PolicyAck` is plain data at the start of the payload.
                    let a = unsafe {
                        core::ptr::read_unaligned(ack.payload.as_ptr() as *const sys::PolicyAck)
                    };
                    if a.seq == self.seq {
                        self.reaches = a.reaches;
                        return if a.status < 0 {
                            Err(a.status)
                        } else {
                            Ok(a.applied)
                        };
                    }
                }
                Ok(_) => {}
                Err(e) => return Err(e as i32),
            }
            if monotonic_ms() > deadline {
                return Err(ETIMEDOUT);
            }
        }
    }

    // ── Resolution ──────────────────────────────────────────────────────────

    fn handle_message(&mut self, buf: &[u8]) {
        if buf.len() < CALL_HEADER {
            return;
        }
        let magic = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let len = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
        let cookie = u64::from_le_bytes(buf[8..16].try_into().unwrap_or([0; 8]));
        let reply_ep = u64::from_le_bytes(buf[16..24].try_into().unwrap_or([0; 8]));
        if magic != sys::NET_CALL_MAGIC || CALL_HEADER + len > buf.len() || reply_ep == 0 {
            return;
        }
        let reply = self.resolve_call(&buf[CALL_HEADER..CALL_HEADER + len]);
        send_call_reply(reply_ep, cookie, &reply);
    }

    fn resolve_call(&mut self, payload: &[u8]) -> sys::ResolveReply {
        let mut reply = sys::ResolveReply::default();
        let rs = core::mem::size_of::<sys::ResolveRequest>();
        if payload.len() < rs {
            reply.status = EINVAL;
            return reply;
        }
        // SAFETY: `payload` holds a full `ResolveRequest`; plain data.
        let req =
            unsafe { core::ptr::read_unaligned(payload.as_ptr() as *const sys::ResolveRequest) };
        let name_len = req.name_len as usize;
        if req.magic != sys::RESOLVE_MAGIC
            || req.version != sys::RESOLVE_VERSION
            || payload.len() < rs + name_len
        {
            reply.status = EINVAL;
            return reply;
        }
        let Ok(name) = HostName::parse(&payload[rs..rs + name_len]) else {
            reply.status = EINVAL;
            return reply;
        };
        let Some(policy) = self.policy.as_ref() else {
            reply.status = EAGAIN;
            return reply;
        };
        let requester = Requester {
            class: req.sender_class,
            image_prefix: req.image_prefix,
        };
        let decision = policy.decide(&requester, &name, req.port);
        let (subject, pact, proto, ports, max_adm) = match decision {
            // Observe mode blocks nothing: the name is resolved as if unrestricted and
            // the refusal it would get in enforce mode is only logged.
            Decision::Denied if policy.mode == sys::POLICY_MODE_OBSERVE => {
                log(&format!(
                    "observe, would refuse: no pact for pid {} class {} name {:?} port {}",
                    req.sender_pid, req.sender_class, name, req.port
                ));
                (0, 0, 0, Vec::new(), 0)
            }
            Decision::Denied => {
                log(&format!(
                    "refused: no pact for pid {} class {} name {:?} port {}",
                    req.sender_pid, req.sender_class, name, req.port
                ));
                reply.status = EACCES;
                return reply;
            }
            Decision::Unrestricted { .. } => (0, 0, 0, Vec::new(), 0),
            Decision::Admit {
                pact,
                subject,
                proto,
                ports,
                max_admissions,
            } => (subject, pact, proto, ports, max_admissions),
        };
        let now = monotonic_ms();
        self.ask_what_is_reached();
        let (addrs, secs) = match self.cache.get(name.as_bytes(), now) {
            Some(hit) => hit,
            None => match self.query_upstreams(&name) {
                Ok(answer) => {
                    let secs = self
                        .policy
                        .as_ref()
                        .map(|p| p.admission_secs(answer.ttl))
                        .unwrap_or(0);
                    self.cache
                        .insert(name.as_bytes(), answer.addrs(), secs, now);
                    (answer.addrs().to_vec(), secs)
                }
                Err(e) => {
                    reply.status = e;
                    return reply;
                }
            },
        };
        let kept = if subject == 0 {
            addrs.len().min(sys::RESOLVE_MAX_ADDRS)
        } else {
            let (entries, kept) =
                admissions_for(subject, pact, proto, &ports, &addrs, max_adm, secs);
            if let Err(e) = self.install(&entries, now) {
                log(&format!("engine refused admissions for {:?}: {e}", name));
                reply.status = if e == ENOBUFS { ENOBUFS } else { EAGAIN };
                return reply;
            }
            kept.min(sys::RESOLVE_MAX_ADDRS)
        };
        reply.count = kept as u16;
        reply.admitted_secs = secs;
        reply.addrs[..kept].copy_from_slice(&addrs[..kept]);
        reply
    }

    /// Mirror first, then the Engine: the reply waits for the Engine's ack.
    fn install(&mut self, entries: &[sys::AdmitEntry], now: u64) -> Result<(), i32> {
        for e in entries {
            if self
                .mirror
                .insert(Admission::from_entry(e, now), now)
                .is_err()
            {
                return Err(ENOBUFS);
            }
        }
        // A restarted Engine first gets the full state back.
        self.sync_engine(false);
        for chunk in entries.chunks(sys::POLICY_CTRL_MAX_ENTRIES) {
            self.send_ctrl(sys::POLICY_OP_ADMIT, 0, chunk)?;
        }
        Ok(())
    }

    /// The machine may have gone to another network since the last question.
    fn ask_what_is_reached(&mut self) {
        let before = self.reaches;
        if let Err(errno) = self.send_ctrl(sys::POLICY_OP_ADMIT, 0, &[]) {
            log(&format!("the engine does not answer ({errno})"));
        }
        if self.reaches != before {
            self.cache.clear();
        }
    }

    /// Whether an address can be of use now. All of them, as long as nothing is known.
    fn is_reached(&self, ip: Ip) -> bool {
        let kind = if ip.is_v4() { sys::REACHES_V4 } else { sys::REACHES_V6 };
        self.reaches == 0 || self.reaches & kind != 0
    }

    /// The addresses of the kinds that this machine can speak to, IPv4 first.
    fn query_upstreams(&mut self, name: &HostName) -> Result<Answer, i32> {
        let mut found: Option<Answer> = None;
        let mut result = Err(ENOENT);
        for (kind, any) in [(Kind::A, Ip::ANY_V4), (Kind::Aaaa, Ip::ANY)] {
            if !self.is_reached(any) {
                continue;
            }
            match self.query_kind(name, kind, found.is_some()) {
                Ok(answer) => found = Some(found.map_or(answer, |first| first.and(&answer))),
                Err(QueryError::Dns(DnsError::NoSuchName)) => return Err(ENOENT),
                Err(QueryError::Dns(DnsError::NoAddress)) => {}
                Err(QueryError::Timeout) => result = Err(ETIMEDOUT),
                Err(_) => result = Err(EAGAIN),
            }
        }
        found.map_or(result, Ok)
    }

    /// Asks each resolver, until one answers. `is_optional`: something was already found.
    fn query_kind(&mut self, name: &HostName, kind: Kind, is_optional: bool) -> Result<Answer, QueryError> {
        let mut last = QueryError::Config;
        for i in 0..self.upstreams.len() {
            if !self.is_reached(self.upstreams[i].cfg.ip) {
                continue;
            }
            let r = match self.upstreams[i].cfg.transport {
                Transport::Dot => self.query_dot(i, name, kind),
                Transport::Udp => query_udp(&self.upstreams[i].cfg, name, kind, if is_optional { 1 } else { 2 }),
            };
            match r {
                // What it says is so: asking another resolver will not change that.
                Ok(_) | Err(QueryError::Dns(DnsError::NoSuchName | DnsError::NoAddress)) => return r,
                Err(e) => {
                    log(&format!("resolver {} failed: {e}", self.upstreams[i].cfg.ip));
                    last = e;
                }
            }
        }
        Err(last)
    }

    fn query_dot(&mut self, i: usize, name: &HostName, kind: Kind) -> Result<Answer, QueryError> {
        let id = random_u16();
        let mut q = [0u8; 2 + dns::QUERY_MAX];
        let n = dns::encode_query(id, name, kind, &mut q[2..]).map_err(QueryError::Dns)?;
        q[..2].copy_from_slice(&(n as u16).to_be_bytes());
        // One reconnect if the kept-open session was closed by the server.
        for attempt in 0..2 {
            if self.upstreams[i].session.is_none() {
                let tls = self.tls.clone().ok_or(QueryError::NoTrustAnchors)?;
                let cfg = &self.upstreams[i].cfg;
                let server_name = ServerName::try_from(String::from(cfg.tls_name.as_str()))
                    .map_err(|_| QueryError::Config)?;
                let tcp = ExoTcp::connect(cfg.ip, cfg.port, DNS_TIMEOUT_SECS)
                    .map_err(QueryError::Connect)?;
                let s = ClientSession::connect(tls, server_name, tcp)
                    .map_err(|e| QueryError::Tls(format!("{e:?}")))?;
                self.upstreams[i].session = Some(s);
            }
            let session = self.upstreams[i]
                .session
                .as_mut()
                .ok_or(QueryError::Config)?;
            match session.roundtrip(&q[..2 + n], &exo_tls_client::dns_tcp_frame_len) {
                Ok(resp) => {
                    return dns::parse_response(id, name, kind, &resp[2..]).map_err(QueryError::Dns)
                }
                Err(e) => {
                    self.upstreams[i].session = None;
                    if attempt == 1 {
                        return Err(QueryError::Tls(format!("{e:?}")));
                    }
                }
            }
        }
        Err(QueryError::Timeout)
    }
}

enum QueryError {
    Connect(i32),
    Tls(String),
    Dns(DnsError),
    NoTrustAnchors,
    Config,
    Timeout,
    Io(i32),
}

impl core::fmt::Display for QueryError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            QueryError::Connect(e) => write!(f, "connect failed (errno {e})"),
            QueryError::Tls(e) => write!(f, "TLS: {e}"),
            QueryError::Dns(e) => write!(f, "DNS answer refused: {e:?}"),
            QueryError::NoTrustAnchors => f.write_str("no verified TLS root store"),
            QueryError::Config => f.write_str("bad resolver configuration"),
            QueryError::Timeout => f.write_str("no answer in time"),
            QueryError::Io(e) => write!(f, "socket error (errno {e})"),
        }
    }
}

fn query_udp(
    cfg: &exo_netpolicy::pacts::Resolver,
    name: &HostName,
    kind: Kind,
    tries: u32,
) -> Result<Answer, QueryError> {
    let server = SocketAddr::new(IpAddr::from(cfg.ip), cfg.port);
    let fd = net::socket(net::domain_of(server.ip()), SOCK_DGRAM, 0).map_err(|e| QueryError::Io(e.0))?;
    let result = (|| {
        let tv = Timeval {
            tv_sec: DNS_TIMEOUT_SECS / 2,
            tv_usec: 0,
        };
        net::set_socket_timeout(fd, SO_RCVTIMEO, tv).map_err(|e| QueryError::Io(e.0))?;
        net::set_socket_timeout(fd, SO_SNDTIMEO, tv).map_err(|e| QueryError::Io(e.0))?;
        net::connect(fd, &server).map_err(|e| QueryError::Connect(e.0))?;
        for _ in 0..tries {
            let id = random_u16();
            let mut q = [0u8; dns::QUERY_MAX];
            let n = dns::encode_query(id, name, kind, &mut q).map_err(QueryError::Dns)?;
            net::sendto(fd, &q[..n], 0, None).map_err(|e| QueryError::Io(e.0))?;
            let mut resp = [0u8; 1500];
            let Ok(m) = net::recvfrom(fd, &mut resp, 0, None) else {
                continue;
            };
            match dns::parse_response(id, name, kind, &resp[..m]) {
                // A stray datagram is not an answer: wait for the next try.
                Err(DnsError::Mismatch) => continue,
                other => return other.map_err(QueryError::Dns),
            }
        }
        Err(QueryError::Timeout)
    })();
    // SAFETY: `fd` was returned by `socket` above and is closed once.
    unsafe {
        let _ = sys::syscall1(sys::SYS_CLOSE, fd as u64);
    }
    result
}

fn load_roots() -> Option<RootCertStore> {
    let signed = match read_file(ROOTS_PATH, 1024 * 1024) {
        Ok(s) => s,
        Err(rc) => {
            log(&format!("no TLS root store /etc/exo-tls/roots.signed (errno {rc}): neither DNS over TLS nor time"));
            return None;
        }
    };
    match exo_tls_client::load_signed_roots(&signed) {
        Ok((roots, _)) => Some(roots),
        Err(e) => {
            log(&format!("TLS root store refused ({e:?}): neither DNS over TLS nor time"));
            None
        }
    }
}

fn load_tls_config() -> Option<Arc<ClientConfig>> {
    match exo_tls_client::client_config(load_roots()?) {
        Ok(c) => Some(Arc::new(c)),
        Err(e) => {
            log(&format!("TLS config: {e}"));
            None
        }
    }
}

fn send_call_reply(reply_ep: u64, cookie: u64, reply: &sys::ResolveReply) {
    let mut out = [0u8; CALL_HEADER + core::mem::size_of::<sys::ResolveReply>()];
    out[0..4].copy_from_slice(&sys::NET_CALL_MAGIC.to_le_bytes());
    out[4..8].copy_from_slice(&(core::mem::size_of::<sys::ResolveReply>() as u32).to_le_bytes());
    out[8..16].copy_from_slice(&cookie.to_le_bytes());
    out[16..24].copy_from_slice(&reply_ep.to_le_bytes());
    // SAFETY: `ResolveReply` is plain data; `out` has room after the header.
    unsafe {
        core::ptr::write_unaligned(
            out[CALL_HEADER..].as_mut_ptr() as *mut sys::ResolveReply,
            *reply,
        );
    }
    // SAFETY: `out` is valid for the duration of the call; flags 0 keep byte 0..4 intact.
    let rc = unsafe {
        sys::syscall6(
            sys::SYS_IPC_SEND,
            reply_ep,
            out.as_ptr() as u64,
            out.len() as u64,
            0,
            0,
            0,
        )
    };
    if rc < 0 {
        log(&format!("reply to the kernel failed ({rc})"));
    }
}

fn main() {
    // SAFETY: no arguments.
    let pid = unsafe { sys::syscall0(sys::SYS_GETPID) } as u64;
    if !sys::register_endpoint(ENDPOINT_NAME, ENDPOINT) {
        log("cannot register the net_policy_server endpoint");
    }
    let ack_ep = (pid << 32) | ACK_ENDPOINT_TAG;
    if !sys::register_endpoint(ACK_ENDPOINT_NAME, ack_ep) {
        log("cannot register the Engine ack endpoint");
    }
    let mut arbiter = Arbiter::new(ack_ep);
    arbiter.load_policy();
    arbiter.sync_engine(true);
    arbiter.start_clock();
    let mut buf = [0u8; RECV_BUF];
    let mut last_purge = monotonic_ms();
    loop {
        // SAFETY: `buf` is writable for `RECV_BUF` bytes.
        let rc = unsafe {
            sys::syscall4(
                sys::SYS_IPC_RECV,
                ENDPOINT,
                buf.as_mut_ptr() as u64,
                RECV_BUF as u64,
                sys::IPC_FLAG_TIMEOUT | LOOP_RECV_TIMEOUT_MS,
            )
        };
        if rc > 0 {
            arbiter.handle_message(&buf[..rc as usize]);
        }
        arbiter.sync_engine(false);
        arbiter.serve_clock();
        let now = monotonic_ms();
        if now.saturating_sub(last_purge) > 30_000 {
            arbiter.mirror.purge_expired(now);
            last_purge = now;
        }
    }
}
