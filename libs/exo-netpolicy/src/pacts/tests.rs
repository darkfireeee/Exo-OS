//! Unit tests of the policy.

use alloc::vec::Vec;

use exo_wire::ip::Ip;
use exo_wire::netpolicy::{
    subject_from_class, subject_from_image, ADMIT_KIND_CONNECT, ADMIT_KIND_LISTEN, ADMIT_NO_EXPIRY,
    ADMIT_PROTO_ICMP, ADMIT_PROTO_TCP, POLICY_MODE_ENFORCE,
};

use crate::name::HostName;
use super::model::{
    ARBITER_CLASS, CLASS_NAMES, Decision, Policy, PolicyError, Requester, UNKNOWN_CLASS,
};
extern crate std;

const SRC: &str = "\
mode enforce
admission_ttl 300 3600
resolver dot 9.9.9.9 853 dns.quad9.net
resolver dot 149.112.112.112 853 dns.quad9.net
pact 1 class:exosh name_tls ports=443,8443 names=*.test.exo,example.org
pact 2 image:00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff name_tls names=api.example.org max=4
pact 3 class:exosh pinned 10.0.2.2 proto=icmp
pact 4 class:exosh listen proto=tcp ports=8443
";

fn exosh() -> Requester {
    Requester {
        class: 14,
        image_prefix: [7; 16],
    }
}

fn host(s: &[u8]) -> HostName {
    HostName::parse(s).unwrap()
}

#[test]
fn source_round_trips_through_the_binary_format() {
    let p = Policy::from_source(SRC).unwrap();
    assert_eq!(p.mode, POLICY_MODE_ENFORCE);
    assert_eq!(p.resolvers.len(), 2);
    assert_eq!(p.resolvers[0].ip, Ip::v4(0x0909_0909));
    assert_eq!(p.pacts.len(), 4);
    let body = p.encode();
    assert_eq!(Policy::parse_body(&body).unwrap(), p);
}

#[test]
fn decisions_follow_subject_name_and_port() {
    let p = Policy::from_source(SRC).unwrap();
    match p.decide(&exosh(), &host(b"www.test.exo"), 443) {
        Decision::Admit {
            pact, ports, proto, ..
        } => {
            assert_eq!(pact, 1);
            assert_eq!(ports, alloc::vec![443]);
            assert_eq!(proto, ADMIT_PROTO_TCP);
        }
        d => panic!("{d:?}"),
    }
    // Port 0: every port of the Pact.
    match p.decide(&exosh(), &host(b"example.org"), 0) {
        Decision::Admit { ports, .. } => assert_eq!(ports, alloc::vec![443, 8443]),
        d => panic!("{d:?}"),
    }
    assert_eq!(
        p.decide(&exosh(), &host(b"www.test.exo"), 80),
        Decision::Denied
    );
    assert_eq!(
        p.decide(&exosh(), &host(b"evil.org"), 443),
        Decision::Denied
    );
    let app = Requester {
        class: UNKNOWN_CLASS,
        image_prefix: [0; 16],
    };
    assert_eq!(
        p.decide(&app, &host(b"www.test.exo"), 443),
        Decision::Denied
    );
    let mut img = [0u8; 16];
    img.copy_from_slice(&[
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
        0xee, 0xff,
    ]);
    let app = Requester {
        class: UNKNOWN_CLASS,
        image_prefix: img,
    };
    match p.decide(&app, &host(b"api.example.org"), 0) {
        Decision::Admit {
            pact,
            ports,
            max_admissions,
            subject,
            ..
        } => {
            assert_eq!(pact, 2);
            assert!(ports.is_empty());
            assert_eq!(max_admissions, 4);
            assert_eq!(subject, subject_from_image(&img));
        }
        d => panic!("{d:?}"),
    }
}

#[test]
fn unknown_class_never_matches_a_class_subject() {
    let p =
        Policy::from_source("mode enforce\nresolver udp 10.0.2.3 53\npact 1 class:exosh any\n")
            .unwrap();
    let app = Requester {
        class: UNKNOWN_CLASS,
        image_prefix: [1; 16],
    };
    assert_eq!(p.decide(&app, &host(b"a.b"), 0), Decision::Denied);
    assert_eq!(
        p.decide(&exosh(), &host(b"a.b"), 0),
        Decision::Unrestricted { pact: 1 }
    );
}

#[test]
fn static_admissions_cover_resolvers_pins_listens_and_any() {
    let p = Policy::from_source(SRC).unwrap();
    let s = p.static_admissions();
    // 2 resolvers (Arbiter, TCP 853) + pinned ICMP (any port) + listen 8443.
    assert_eq!(s.len(), 4);
    assert_eq!(s[0].subject, subject_from_class(ARBITER_CLASS));
    assert_eq!(
        (s[0].ip, s[0].port, s[0].proto),
        (Ip::v4(0x0909_0909), 853, ADMIT_PROTO_TCP)
    );
    assert_eq!(
        (s[2].ip, s[2].port, s[2].proto, s[2].kind),
        (Ip::v4(0x0a00_0202), 0, ADMIT_PROTO_ICMP, ADMIT_KIND_CONNECT)
    );
    assert_eq!((s[3].port, s[3].kind), (8443, ADMIT_KIND_LISTEN));
    assert!(s.iter().all(|e| e.lifetime_secs == ADMIT_NO_EXPIRY));
}

#[test]
fn admission_lifetime_is_clamped() {
    let p = Policy::from_source(SRC).unwrap();
    assert_eq!(p.admission_secs(5), 300);
    assert_eq!(p.admission_secs(1200), 1200);
    assert_eq!(p.admission_secs(86_400), 3600);
}

#[test]
fn source_errors_name_the_line() {
    assert_eq!(
        Policy::from_source("mode enforce\nbogus\n").unwrap_err().0,
        2
    );
    assert_eq!(
        Policy::from_source(
            "mode enforce\nresolver dot 9.9.9.9 853 dns.quad9.net\npact 1 class:nobody any\n"
        )
        .unwrap_err()
        .0,
        3
    );
    assert!(
        Policy::from_source("mode enforce\npact 1 class:exosh any\n").is_err(),
        "no resolver"
    );
    assert!(
        Policy::from_source("mode enforce\nresolver dot 9.9.9.9 853\n").is_err(),
        "DoT without name"
    );
    assert!(Policy::from_source(
        "mode enforce\nresolver udp 10.0.2.3 53\npact 1 class:exosh name_tls names=Bad.Org\n"
    )
    .is_err());
    assert!(Policy::from_source("mode enforce\nresolver udp 10.0.2.3 53\npact 1 class:exosh any\npact 1 class:exosh any\n").is_err(), "duplicate id");
    assert!(Policy::from_source(
        "mode enforce\nadmission_ttl 600 300\nresolver udp 10.0.2.3 53\n"
    )
    .is_err());
    assert!(Policy::from_source("mode enforce\nresolver udp 10.0.2.3 53\npact 1 class:exosh name_tls proto=udp names=a.b\n").is_err());
    assert!(Policy::from_source("mode enforce\nresolver udp 1.2.3.256 53\n").is_err());
}

#[test]
fn binary_parser_refuses_every_truncation_and_trailing_bytes() {
    let body = Policy::from_source(SRC).unwrap().encode();
    for n in 0..body.len() {
        assert_eq!(
            Policy::parse_body(&body[..n]),
            Err(PolicyError::Malformed),
            "len {n}"
        );
    }
    let mut extra = body.clone();
    extra.push(0);
    assert_eq!(Policy::parse_body(&extra), Err(PolicyError::Malformed));
    let mut bad_mode = body.clone();
    bad_mode[10] = 9;
    assert_eq!(Policy::parse_body(&bad_mode), Err(PolicyError::Malformed));
}

#[test]
fn signature_is_required_and_checked() {
    let body = Policy::from_source(SRC).unwrap().encode();
    let seed = [0x42u8; 32];
    let key = exo_verity::public_key_from_seed(&seed);
    let signed = exo_verity::sign_image(&body, &seed).unwrap();
    assert!(Policy::load_signed(&signed, &key).is_ok());
    assert_eq!(Policy::load_signed(&body, &key), Err(PolicyError::Unsigned));
    let other = exo_verity::public_key_from_seed(&[0x43u8; 32]);
    assert_eq!(
        Policy::load_signed(&signed, &other),
        Err(PolicyError::BadSignature)
    );
    let mut tampered = signed.clone();
    tampered[20] ^= 1;
    assert_eq!(
        Policy::load_signed(&tampered, &key),
        Err(PolicyError::BadSignature)
    );
}

/// The policy shipped with the system: only the administration shell goes out.
#[test]
fn shipped_policy_blocks_what_it_does_not_name() {
    let policy = Policy::from_source(include_str!("../../../../config/exonet/pacts.conf")).unwrap();
    assert_eq!(policy.mode, POLICY_MODE_ENFORCE);
    let name = HostName::parse(b"example.com").unwrap();
    for &(class, wire) in CLASS_NAMES {
        let req = Requester { class: wire, image_prefix: [0x5a; 16] };
        let allowed = policy.decide(&req, &name, 443) != Decision::Denied;
        assert_eq!(allowed, class == "exosh", "{class}");
    }
    // An unknown program, and one without identity, which must not match anything.
    for image_prefix in [[0x5a; 16], [0; 16]] {
        let req = Requester { class: UNKNOWN_CLASS, image_prefix };
        assert_eq!(policy.decide(&req, &name, 443), Decision::Denied);
    }
    // No permanent opening for anyone but the shell, and the Arbiter to its resolvers.
    let resolvers: Vec<Ip> = policy.resolvers.iter().map(|r| r.ip).collect();
    for entry in policy.static_admissions() {
        let shell = entry.subject == subject_from_class(14);
        let arbiter = entry.subject == subject_from_class(ARBITER_CLASS)
            && entry.port == 853
            && resolvers.contains(&entry.ip);
        assert!(shell || arbiter);
    }
}

#[test]
fn ipv6_in_the_policy() {
    let source = "mode enforce\nresolver dot 2620:fe::fe 853 dns.quad9.net\nresolver udp fec0::3 53\n\
                  pact 3 class:exosh pinned 2001:db8::2 proto=icmp\n";
    let policy = Policy::from_source(source).unwrap();
    assert_eq!(Policy::parse_body(&policy.encode()).as_ref(), Ok(&policy));
    let entries = policy.static_admissions();
    let ips: Vec<_> = entries.iter().map(|entry| std::format!("{}", entry.ip)).collect();
    assert_eq!(ips, ["2620:fe::fe", "fec0::3", "2001:db8::2"]);
    for bad in ["resolver udp :: 53", "resolver udp fe80::1%eth0 53", "resolver udp 1.2.3 53", "resolver udp 2001:db8::1::2 53"] {
        assert!(Policy::from_source(&source.replace("resolver udp fec0::3 53", bad)).is_err(), "{bad}");
    }
}

/// A machine can keep a policy that was signed before IPv6.
#[test]
fn a_policy_of_the_old_format() {
    let source = "mode enforce\nresolver udp 10.0.2.3 53\npact 3 class:exosh pinned 10.0.2.2 proto=icmp\n";
    let policy = Policy::from_source(source).unwrap();
    let mut body = policy.encode();
    body[8] = 2;
    for address in ["10.0.2.3", "10.0.2.2"] {
        let ip = Ip::from(address.parse::<core::net::IpAddr>().unwrap());
        let at = body.windows(16).position(|bytes| bytes == ip.0).unwrap();
        let old = ip.as_v4().unwrap().to_le_bytes();
        body.splice(at..at + 16, old);
    }
    assert_eq!(Policy::parse_body(&body), Ok(policy));
}
