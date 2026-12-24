# TLS for Exo-OS applications

Status: network/TLS plan phases 0–3, 5 and 6 (December 2026). Phase 4
(Pacts, Arbiter and admissions): see [netpolicy.md](netpolicy.md); `tlsget`
accepts a host name, resolved under the caller's Pact.

## Layout

| Crate | Ring | Role |
|---|---|---|
| `libs/exo-tls` | 3 | System gates: `entropy::fill_secure` (getrandom with `GRND_EXO_REQUIRE_HW`, fails closed on a TSC-fallback seed) and `time::unix_time_secs` (`CLOCK_REALTIME`, refused before the build floor). |
| `libs/exo-tls-provider` | 3 | rustls 0.23 `CryptoProvider` on RustCrypto crates; `ExoTimeProvider`. Client only: `KeyProvider` refuses private keys. |
| `libs/exo-tls-client` | 3 | Client: one request/response exchange over the rustls unbuffered API; `ExoTcp` transport (with `SO_RCVTIMEO`/`SO_SNDTIMEO`); signed root store loader. Server (phase 5): `server_config` + `serve_one`, TLS 1.3 only, private key behind a `TlsSigner`; `ExoTcpListener`. |
| `servers/crypto_server` (`tls_server_key`) | 1 | Holds the TLS server identity key (Ed25519): `CRYPTO_TLS_SERVER_PUBKEY` (16) and `CRYPTO_TLS_SERVER_SIGN` (17). |
| `tools/tls_roots` | host | `tls-roots pack <pem> <out>`: EXOROOT1 store packer. |

TLS runs in the application, never in the network Engine (V5 `NameBoundTls`:
the application validates the certificate and the name).

Suites: TLS 1.3 CHACHA20-POLY1305-SHA256, AES-256-GCM-SHA384, AES-128-GCM-SHA256;
TLS 1.2 ECDHE-{ECDSA,RSA}-CHACHA20-POLY1305-SHA256. Groups: X25519, secp256r1.
Certificate signatures: ECDSA P-256/P-384 (with the TLS 1.2 curve/hash mix),
Ed25519, RSA PKCS#1 v1.5 and PSS with SHA-256/384/512, RSA >= 2048 bits.

## Root store

`/etc/exo-tls/roots.signed` = EXOROOT1 body (magic, count, length-prefixed DER)
followed by the EXOSIG01 Ed25519 footer produced by `tools/kernel_signer`
(the same `exo-verity` code as the kernel signature). `load_signed_roots`
refuses an unsigned, tampered, foreign-key or malformed store.

```
make keygen-tls-roots                    # once: .secrets/tls_roots.seed + public key
make iso EXO_TLS_ROOTS=/path/to/roots.pem
```

The committed `libs/exo-tls-client/src/roots_pubkey.rs` is a **test key**
whose private seed was never distributed: replace it with `make keygen-tls-roots`.

## Running `tlsget`

`tlsget <ip|name> [port] [name] [path]` in exosh. QEMU needs RDRAND (`-cpu max`
under TCG, or KVM `-cpu host`); without it the entropy gate refuses TLS:

```
tlsget: refused: kernel RNG has no hardware entropy (TSC fallback)
```

Under QEMU, virtio-net behind `-device intel-iommu` also needs `iommu_platform=on`.

## Measurements (client side, host CPU)

`cargo run --release -p exo-tls-client --example measure 300` (in `libs/`).
Each run is a full handshake (resumption disabled) plus one GET and a 1 KiB
response, against an in-process rustls + ring server whose time and
allocations are excluded. Host: Intel Xeon @ 2.30 GHz (cloud VM), 300 runs.

| Case | Peak client heap | Heap after | Median | p90 |
|---|---|---|---|---|
| TLS 1.3 CHACHA20 / X25519 / ECDSA P-256 | 36 904 B | 0 B | 0.49 ms | 0.50 ms |
| TLS 1.3 AES-128-GCM / X25519 / ECDSA P-256 | 38 320 B | 0 B | 0.48 ms | 0.48 ms |
| TLS 1.3 CHACHA20 / X25519 / Ed25519 | 36 904 B | 0 B | 0.18 ms | 0.20 ms |
| TLS 1.2 ECDHE-ECDSA-CHACHA20 / X25519 / P-256 | 36 701 B | 0 B | 0.50 ms | 0.50 ms |

About 33.5 KiB of the peak are the two record buffers of `exo-tls-client`
(16 KiB + 261 B each, RFC 8446 §5.2). These numbers come from the host, not
from Exo-OS hardware: the userspace target is built without AES-NI
(`-aes`), so AES-GCM will be slower there, and QEMU TCG timings are not
representative. Not measured yet: behaviour across an ExoPhoenix restart
and timings on real Exo-OS hardware.

## TLS server (phase 5)

The server's private key never leaves `crypto_server`:

- `CRYPTO_TLS_SERVER_PUBKEY` creates the Ed25519 key on first use, from
  `getrandom(GRND_EXO_REQUIRE_HW)` (refused with `CRYPTO_ERR_CRYPTO_FAULT` when
  the kernel CSPRNG has no hardware seed), and returns the 32-byte public key.
- `CRYPTO_TLS_SERVER_SIGN` signs only a TLS 1.3 *server* `CertificateVerify`
  input (64 × `0x20`, `"TLS 1.3, server CertificateVerify\0"`, then a 32- or
  48-byte transcript hash). Anything else gets `CRYPTO_ERR_ARGS`, so the key is
  not a general signing oracle. TLS 1.2 is therefore not offered by the server.
- The key belongs to the first caller (kernel-stamped PID). Another process gets
  `CRYPTO_ERR_KEY_INVALID`. It is shredded on `CRYPTO_KEY_REVOKE_OWNER` from its
  owner, on ExoPhoenix wake, and when `crypto_server` restarts.

It is a per-boot key, so its certificate is issued after boot. In the
development setup, `tlsserve <port> <ca-ip> <ca-port> [count]` in exosh prints
the public key, sends it in hex to a development CA over plain TCP, gets a PEM
chain back (leaf first), checks that the leaf carries the key, then serves
`count` HTTPS connections with a fixed response. There is no production
issuance path yet (ACME, or a long-lived key sealed by `crypto_server`).

QEMU (TCG, `-cpu max`, virtio-net behind intel-iommu, `hostfwd` to port 8443),
December 23, 2026: `openssl s_client -tls1_3` and `curl` verify the chain and
name against the test CA (`Peer signature type: Ed25519`, `TLS_AES_256_GCM_SHA384`)
and receive the page with `close_notify`; `openssl s_client -tls1_2` gets a
`protocol_version` alert. After the LAPIC timer calibration fix (below), ten
`curl` connections in a row took 40 to 56 ms each (handshake 33 to 50 ms), and the
`crypto_server` signature round trip took 2 to 4.5 ms of that.

Before that fix, connections took 3.5 to 7 s and some stalled until the 30 s socket
timeout. The cause was not TLS: the kernel calibrated the LAPIC timer in early boot
against the provisional TSC frequency and never recalibrated it, so with some CPU
models under QEMU TCG (`-cpu max`, or Skylake with PKU or MPX added) the 1 ms scheduler
tick fired about every 2 s. Every timed sleep and IPC timeout then lasted seconds,
including network_server's 20 ms receive loop, so each incoming TCP segment waited
for the next tick. The boot-time TSC calibration now recalibrates the LAPIC timer
before the scheduler arms the tick.

Host measurement (`cargo run --release --example measure_server 300`, local
Ed25519 signer standing in for `crypto_server`, so the IPC cost is not included;
X25519; ring client peer excluded from time and heap):

| suite | peak server heap | heap after | median | p90 | signing (median) |
|---|---|---|---|---|---|
| TLS13_CHACHA20_POLY1305_SHA256 | 38 455 B | 0 B | 0.20 ms | 0.24 ms | 0.030 ms |
| TLS13_AES_128_GCM_SHA256 | 39 289 B | 0 B | 0.16 ms | 0.19 ms | 0.024 ms |
| TLS13_AES_256_GCM_SHA384 | 40 219 B | 0 B | 0.13 ms | 0.17 ms | 0.021 ms |
