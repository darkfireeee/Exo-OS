//! `tlsget` — HTTPS GET over the Exo-OS TLS client (network/TLS plan, phase 2).

use std::string::String;
use std::sync::Arc;
use std::vec::Vec;

use exo_syscall_abi as syscall;
use exo_tls_client::rustls;
use exo_tls_client::rustls::pki_types::{IpAddr, Ipv4Addr, Ipv6Addr, ServerName};

use super::*;
use crate::util::*;

/// Signed trust-anchor store (TLS plan, phase 3): EXOROOT1 body + EXOSIG01
/// Ed25519 footer, verified against `exo_tls_client::TLS_ROOTS_PUBLIC_KEY`.
const ROOTS_PATH: &[u8] = b"/etc/exo-tls/roots.signed\0";
const ROOTS_MAX: usize = 1024 * 1024;

pub fn cmd_tlsget(rest: &[u8]) {
    let (host, tail) = next_arg(rest);
    if host.is_empty() {
        write_all(b"tlsget: usage: tlsget <ip|name> [port] [name] [path]\n");
        return;
    }
    let (port_arg, tail) = next_arg(tail);
    let port = if port_arg.is_empty() {
        443
    } else {
        match parse_u64(port_arg) {
            Some(p) if p > 0 && p <= u16::MAX as u64 => p as u16,
            _ => {
                write_all(b"tlsget: invalid port\n");
                return;
            }
        }
    };
    let (name_arg, tail) = next_arg(tail);
    let (path_arg, _) = next_arg(tail);
    // A host name is resolved under the caller's Pact (phase 4) and is also the
    // certificate name unless one is given.
    let host_is_ip = parse_ip(host).is_some();
    let Some(addr) = resolve_host(b"tlsget", host, port) else {
        return;
    };
    let name_arg = if name_arg.is_empty() && !host_is_ip { host } else { name_arg };
    let path = if path_arg.is_empty() {
        &b"/"[..]
    } else {
        path_arg
    };

    let server_name = if name_arg.is_empty() {
        ServerName::IpAddress(match addr {
            core::net::IpAddr::V4(addr) => IpAddr::V4(Ipv4Addr::from(addr.octets())),
            core::net::IpAddr::V6(addr) => IpAddr::V6(Ipv6Addr::from(addr.segments())),
        })
    } else {
        match core::str::from_utf8(name_arg)
            .ok()
            .and_then(|n| ServerName::try_from(String::from(n)).ok())
        {
            Some(n) => n,
            None => {
                write_all(b"tlsget: invalid server name\n");
                return;
            }
        }
    };

    let signed = match read_file(ROOTS_PATH) {
        Ok(pem) => pem,
        Err(rc) => {
            print_errno(b"tlsget: /etc/exo-tls/roots.signed", rc);
            return;
        }
    };
    let roots = match exo_tls_client::load_signed_roots(&signed) {
        Ok((roots, ignored)) => {
            write_all(
                format!(
                    "tlsget: root store signature verified, {} anchors ({} ignored)\n",
                    roots.len(),
                    ignored
                )
                .as_bytes(),
            );
            roots
        }
        Err(e) => {
            write_all(
                format!("tlsget: refused root store /etc/exo-tls/roots.signed: {e:?}\n").as_bytes(),
            );
            return;
        }
    };
    let config = match exo_tls_client::client_config(roots) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            write_all(format!("tlsget: config: {e}\n").as_bytes());
            return;
        }
    };

    let mut tcp = match exo_tls_client::ExoTcp::connect(addr, port, 30) {
        Ok(t) => t,
        Err(errno) => {
            print_errno(b"tlsget connect", -(errno as i64));
            return;
        }
    };

    let host_header = match &server_name {
        ServerName::DnsName(d) => String::from(d.as_ref()),
        _ if addr.is_ipv6() => format!("[{addr}]"),
        _ => format!("{addr}"),
    };
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: exo-tlsget/0.2\r\nConnection: close\r\n\r\n",
        String::from_utf8_lossy(path),
        host_header
    );

    let mut head: Vec<u8> = Vec::new();
    let result = exo_tls_client::exchange(
        config,
        server_name,
        &mut tcp,
        request.as_bytes(),
        &mut |data| {
            if head.len() < 256 {
                let take = (256 - head.len()).min(data.len());
                head.extend_from_slice(&data[..take]);
            }
        },
    );

    match result {
        Ok(s) => {
            let status = head
                .split(|&b| b == b'\r' || b == b'\n')
                .next()
                .unwrap_or(&[]);
            write_all(
                format!(
                    "tlsget: {:?} {:?}, certificate verified, {} bytes, {}\n",
                    s.version,
                    s.suite,
                    s.received,
                    if s.clean_close {
                        "close_notify"
                    } else {
                        "TCP close without close_notify"
                    }
                )
                .as_bytes(),
            );
            write_all(b"tlsget: ");
            write_all(status);
            write_all(b"\n");
        }
        Err(exo_tls_client::Error::Tls(rustls::Error::FailedToGetRandomBytes)) => {
            write_all(b"tlsget: refused: kernel RNG has no hardware entropy (TSC fallback)\n");
        }
        Err(exo_tls_client::Error::Tls(rustls::Error::FailedToGetCurrentTime)) => {
            write_all(b"tlsget: refused: CLOCK_REALTIME is earlier than the build floor\n");
        }
        Err(e) => write_all(format!("tlsget: failed: {e:?}\n").as_bytes()),
    }
}

/// Reads a whole file (NUL-terminated absolute path) up to `ROOTS_MAX` bytes.
fn read_file(path: &[u8]) -> Result<Vec<u8>, i64> {
    // SAFETY: `path` is NUL-terminated; flags/mode are plain integers.
    let fd = unsafe {
        syscall::syscall4(
            syscall::SYS_OPENAT,
            AT_FDCWD,
            path.as_ptr() as u64,
            syscall::O_RDONLY,
            0,
        )
    };
    if fd < 0 {
        return Err(fd);
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let result = loop {
        // SAFETY: `buf` is a valid writable buffer of `buf.len()` bytes.
        let n = unsafe {
            syscall::syscall3(
                syscall::SYS_READ,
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
        if out.len() > ROOTS_MAX {
            break Err(syscall::EFBIG);
        }
    };
    // SAFETY: `fd` was returned by SYS_OPENAT above and is closed once.
    let _ = unsafe { syscall::syscall1(syscall::SYS_CLOSE, fd as u64) };
    result.map(|()| out)
}
