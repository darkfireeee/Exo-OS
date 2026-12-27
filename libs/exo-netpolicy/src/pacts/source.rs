//! The policy as a person writes it.

use alloc::string::String;
use alloc::vec::Vec;

use exo_wire::ip::Ip;
use exo_wire::netpolicy::{
    ADMIT_PROTO_ANY, ADMIT_PROTO_ICMP, ADMIT_PROTO_TCP, ADMIT_PROTO_UDP, POLICY_MODE_ENFORCE,
    POLICY_MODE_OBSERVE,
};

use super::model::{CLASS_NAMES, Pact, PactKind, Policy, Resolver, Subject, TimeServer, Transport};

impl Policy {

    // ── Text source ──────────────────────────────────────────────────────────

    /// Compile the text source. Returns the line number (1-based) and reason of
    /// the first error.
    ///
    /// ```text
    /// mode enforce                               # or observe
    /// admission_ttl 300 3600                     # floor and ceiling, seconds
    /// resolver dot 9.9.9.9 853 dns.quad9.net     # or: resolver udp 10.0.2.3 53
    /// time nts time.example.org                  # port 4460 unless another one follows
    /// pact 1 class:exosh any
    /// pact 2 image:<64 hex> name_tls ports=443 names=*.example.org,example.org
    /// pact 3 class:exosh pinned 10.0.2.2 proto=icmp     # or an IPv6 address
    /// pact 4 class:exosh listen proto=tcp ports=8443
    /// ```
    /// Options: `proto=tcp|udp|icmp|any` (default tcp; `any` pacts default to
    /// any), `ports=` (comma list, absent = any port), `names=` (name_tls),
    /// `max=` (admissions per resolution, default 16).
    pub fn from_source(src: &str) -> Result<Self, (usize, &'static str)> {
        let mut mode = None;
        let mut ttl = None;
        let mut resolvers = Vec::new();
        let mut time_servers = Vec::new();
        let mut pacts = Vec::new();
        for (idx, raw) in src.lines().enumerate() {
            let line_no = idx + 1;
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let mut words = line.split_whitespace();
            let keyword = words.next().unwrap_or("");
            let err = |m: &'static str| (line_no, m);
            match keyword {
                "mode" => {
                    mode = Some(match words.next() {
                        Some("observe") => POLICY_MODE_OBSERVE,
                        Some("enforce") => POLICY_MODE_ENFORCE,
                        _ => return Err(err("mode must be observe or enforce")),
                    });
                }
                "admission_ttl" => {
                    let floor =
                        parse_u32(words.next()).ok_or(err("admission_ttl <floor> <ceiling>"))?;
                    let ceil =
                        parse_u32(words.next()).ok_or(err("admission_ttl <floor> <ceiling>"))?;
                    ttl = Some((floor, ceil));
                }
                "resolver" => {
                    let transport = match words.next() {
                        Some("dot") => Transport::Dot,
                        Some("udp") => Transport::Udp,
                        _ => return Err(err("resolver dot|udp <address> <port> [tls-name]")),
                    };
                    let ip = parse_ip(words.next()).ok_or(err("bad resolver address"))?;
                    let port = parse_port(words.next()).ok_or(err("bad resolver port"))?;
                    let tls_name = String::from(words.next().unwrap_or(""));
                    resolvers.push(Resolver {
                        transport,
                        ip,
                        port,
                        tls_name,
                    });
                }
                "time" => {
                    if words.next() != Some("nts") {
                        return Err(err("time nts <name> [port]"));
                    }
                    let name = String::from(words.next().ok_or(err("time nts <name> [port]"))?);
                    let port = match words.next() {
                        None => 4460,
                        word => parse_port(word).ok_or(err("bad time server port"))?,
                    };
                    time_servers.push(TimeServer { name, port });
                }
                "pact" => {
                    let id = words
                        .next()
                        .and_then(|w| w.parse::<u16>().ok())
                        .ok_or(err("pact <id> <subject> <kind> ..."))?;
                    let subject = parse_subject(words.next())
                        .ok_or(err("subject must be class:<name> or image:<64 hex>"))?;
                    let kind_word = words.next().ok_or(err("missing pact kind"))?;
                    let mut pinned_ip = None;
                    if kind_word == "pinned" {
                        pinned_ip = Some(parse_ip(words.next()).ok_or(err("pinned <address>"))?);
                    }
                    let mut proto = if kind_word == "any" {
                        ADMIT_PROTO_ANY
                    } else {
                        ADMIT_PROTO_TCP
                    };
                    let mut ports = Vec::new();
                    let mut names = Vec::new();
                    let mut max_admissions = 16u16;
                    for opt in words {
                        let (k, v) = opt.split_once('=').ok_or(err("options are key=value"))?;
                        match k {
                            "proto" => {
                                proto = match v {
                                    "tcp" => ADMIT_PROTO_TCP,
                                    "udp" => ADMIT_PROTO_UDP,
                                    "icmp" => ADMIT_PROTO_ICMP,
                                    "any" => ADMIT_PROTO_ANY,
                                    _ => return Err(err("proto must be tcp, udp, icmp or any")),
                                }
                            }
                            "ports" => {
                                for p in v.split(',') {
                                    ports.push(parse_port(Some(p)).ok_or(err("bad port"))?);
                                }
                            }
                            "names" => {
                                for n in v.split(',') {
                                    names.push(String::from(n));
                                }
                            }
                            "max" => {
                                max_admissions = v.parse::<u16>().map_err(|_| err("bad max"))?;
                            }
                            _ => return Err(err("unknown option")),
                        }
                    }
                    if kind_word != "name_tls" && !names.is_empty() {
                        return Err(err("names= only applies to name_tls"));
                    }
                    let kind = match kind_word {
                        "name_tls" => PactKind::NameTls { patterns: names },
                        "pinned" => PactKind::Pinned {
                            ip: pinned_ip.unwrap_or_default(),
                        },
                        "listen" => PactKind::Listen,
                        "any" => PactKind::Any,
                        _ => return Err(err("kind must be name_tls, pinned, listen or any")),
                    };
                    pacts.push(Pact {
                        id,
                        subject,
                        kind,
                        proto,
                        ports,
                        max_admissions,
                    });
                }
                _ => return Err(err("unknown keyword")),
            }
        }
        let (ttl_floor, ttl_ceiling) = ttl.unwrap_or((300, 3600));
        let policy = Policy {
            mode: mode.ok_or((0, "missing mode line"))?,
            ttl_floor,
            ttl_ceiling,
            resolvers,
            time_servers,
            pacts,
        };
        policy.validate().map_err(|m| (0, m))?;
        Ok(policy)
    }
}

fn parse_u32(w: Option<&str>) -> Option<u32> {
    w?.parse::<u32>().ok()
}

fn parse_port(w: Option<&str>) -> Option<u16> {
    let p = w?.parse::<u16>().ok()?;
    (p != 0).then_some(p)
}

/// Dotted quad to host-order `u32`.
pub fn parse_ip(w: Option<&str>) -> Option<Ip> {
    w?.parse::<core::net::IpAddr>().ok().map(Ip::from)
}

fn parse_subject(w: Option<&str>) -> Option<Subject> {
    let w = w?;
    if let Some(name) = w.strip_prefix("class:") {
        return CLASS_NAMES
            .iter()
            .find(|&&(n, _)| n == name)
            .map(|&(_, id)| Subject::Class(id));
    }
    let hex = w.strip_prefix("image:")?;
    if hex.len() != 64 {
        return None;
    }
    let mut full = [0u8; 32];
    for (i, chunk) in hex.as_bytes().chunks(2).enumerate() {
        let s = core::str::from_utf8(chunk).ok()?;
        full[i] = u8::from_str_radix(s, 16).ok()?;
    }
    let mut prefix = [0u8; 16];
    prefix.copy_from_slice(&full[..16]);
    Some(Subject::Image(prefix))
}
