# Network policy: Pacts, the Arbiter and admissions

Status: network/TLS plan phase 4, first implementation (December 2026). Design: "Arbiter design, version 2".

## What it does

An application reaches the network only through a signed policy (Pacts):

1. It resolves a name with `SYS_NET_RESOLVE` (550). musl's `getaddrinfo` and
   exosh `resolve`, `tcping` and `tlsget` use it. The kernel bridge attaches
   the caller's identity and calls the Arbiter (`net_policy_server`, service
   class 18, endpoint 19), with a 15 s timeout.
2. The Arbiter checks the caller's Pacts. A name outside them is refused
   before any DNS query leaves the machine (`EACCES`).
3. It resolves the name (DNS over TLS on a persistent session, or UDP), caches
   the answer, and installs admissions in the network Engine: (subject,
   address, port, protocol, expiry). It answers only after the Engine's ack,
   so the connect that follows finds its admission.
4. The Engine checks admissions at `connect`, at `sendto` with an explicit
   destination and at `listen` (non-loopback). There is no per-packet cost.

Modes: frozen (no valid policy: loopback only), observe (nothing is blocked,
refusals are logged as `netpolicy: observe, would refuse`), enforce.

## Identity

A subject is a u64. Bit 63 set: a service class. Otherwise, the first 8 bytes
of the BLAKE3 hash of the executable image, recorded at `execve` and inherited
on `fork` (`net-pacts image-id <file>` prints the full hash for a Pact). Signed
package names are not used yet: exec does not go through exo-pkg.

## Policy file

Source syntax: `Policy::from_source` in `libs/exo-netpolicy/src/pacts.rs`;
default source: `config/exonet/pacts.conf` (enforce mode, Quad9 over TLS,
exosh unrestricted).

```
mode enforce
admission_ttl 300 3600
resolver dot 9.9.9.9 853 dns.quad9.net
resolver dot 2620:fe::fe 853 dns.quad9.net
pact 1 class:exosh any
pact 10 image:<64 hex> name_tls ports=443 names=api.example.org,*.example.org
pact 11 class:exosh pinned 10.0.2.2 proto=icmp
```

Kinds: `name_tls` (names, resolved only through the Arbiter), `pinned`
(a fixed address, IPv4 or IPv6), `listen` (both kinds), `any`. Admission lifetime = DNS TTL clamped to
`admission_ttl` (5 min to 1 h by default).

A name is resolved to the kinds of addresses that the machine can speak to at
that moment (the Engine says so in each acknowledgement): `A`, `AAAA`, or both,
IPv4 first. Resolvers of a kind that the network does not carry are skipped.

Build: `net-pacts pack` compiles the source (EXOPACT1), `kernel-signer sign`
adds the EXOSIG01 Ed25519 footer; `make iso` stages it at
`/etc/exonet/pacts.signed` when the seed exists:

```
make keygen-net-pacts                       # once: .secrets/net_pacts.seed + public key
make iso EXO_NET_PACTS=config/exonet/pacts.conf
```

The committed `libs/exo-netpolicy/src/pacts_pubkey.rs` is a **test key**:
replace it with `make keygen-net-pacts`.

## Limits of this first version

- Names longer than 176 bytes are refused (`ENAMETOOLONG`): the request must
  fit one kernel IPC message.
- The Arbiter is single-threaded; a slow upstream delays other resolutions
  (each query is bounded by its timeouts).
- Pacts are read at start; a new policy needs a restart of the Arbiter.
- The Engine trusts the drivers: a driver that sent frames on its own would
  bypass admissions. A barrier in the drivers is remaining work.
- Capability types 12 to 16 (`NetworkPact` .. `ObservationScope`) are kept,
  reserved for the V5 kernel lease model and unused.
