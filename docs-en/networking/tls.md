# TLS for Exo-OS applications

Status: network/TLS plan phases 0–3 and the client half of phase 6 (December 2026).
Phases 4 (`NameBoundTls` Pact in the Arbiter) and 5 (TLS server with keys held
by `crypto_server`) are not implemented.

## Layout

| Crate | Ring | Role |
|---|---|---|
| `libs/exo-tls` | 3 | System gates: `entropy::fill_secure` (getrandom with `GRND_EXO_REQUIRE_HW`, fails closed on a TSC-fallback seed) and `time::unix_time_secs` (`CLOCK_REALTIME`, refused before the build floor). |
| `libs/exo-tls-provider` | 3 | rustls 0.23 `CryptoProvider` on RustCrypto crates; `ExoTimeProvider`. Client only: `KeyProvider` refuses private keys. |
| `libs/exo-tls-client` | 3 | One request/response exchange over the rustls unbuffered API; `ExoTcp` transport (with `SO_RCVTIMEO`/`SO_SNDTIMEO`); signed root store loader. |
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

`tlsget <ipv4> [port] [name] [path]` in exosh. QEMU needs RDRAND (`-cpu max`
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
representative. Not measured yet: TLS server cost, behaviour across an
ExoPhoenix restart, and timings on real Exo-OS hardware.
