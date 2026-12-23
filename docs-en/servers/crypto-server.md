# `crypto_server` — Stratum 1 Cryptography Service (`SRV-04`, Endpoint `4`)

> **Source of truth:** `servers/crypto_server/src/{lib,main,wire,dispatch,keystore,xchacha20,verify,tls,tls_handler,pki}.rs`, `libs/exo-wire/src/crypto.rs`, `libs/exo-srv-rt/src/lib.rs`, `libs/exo-abi/src/syscall_arch.rs`, `kernel/src/syscall/table/ipc/{channel,security_ops}.rs`, `kernel/src/exophoenix/{handoff,fault_inject}.rs`, `servers/exo_shield/src/signatures/update.rs`, `servers/exosh/src/builtins/bench.rs`, `libs/exo-pkg/src/verify.rs`, and `tests/ring1-unit/src/lib.rs`.

`crypto_server` (`exo-crypto-server`, `#![no_std]` library + `#![cfg_attr(target_os = "none", no_std)] #![cfg_attr(target_os = "none", no_main)]` binary, zero heap allocation) is the centralized Stratum 1 cryptography service executing in hardware Ring 3 (DPL 3, `SVC_CRYPTO_SERVER = 4`) on canonical IPC endpoint `4`. All primitives are delegated to audited RustCrypto crates (`blake3`, `chacha20poly1305`, `ed25519-dalek`, `x25519-dalek`) per `SRV-CRYPTO-01` — zero from-scratch cipher implementations.

It owns:

1. **Zero-Trust IPC access gate & scrubbed receive loop** (`main.rs`, `wire.rs`, `dispatch.rs`): wipes the 240-byte `CryptoRequest` before and after every `SYS_EXO_IPC_RECV`, validates received byte count against `40 + req.payload_len`, rejects confined callers (`EXO_RESTRICT_SANDBOX_FULL | EXO_RESTRICT_NO_RING1_CRITICAL_IPC`), validates `ExoCapTokenWire` against `RUNTIME_PID` via `SYS_EXO_CAP_CHECK`, stamps `reply.sender_pid = runtime_pid()`, sends bounded replies via `ipc_send_timeout_flags(12)`, and runs periodic key/session/verify maintenance on both `ETIMEDOUT` and every `64` requests.
2. **Generation-tagged opaque keystore** (`keystore.rs`): stores up to `64` 256-bit keys (`8` per owner, ~300 s TSC lifetime) behind ABA-safe generation-tagged handles `(gen24 << 8) | (slot_idx + 1)`. Raw keys never cross IPC; revocation, expiration, and rotation apply 3-pass DoD 5220.22-M volatile shredding (`crypto_shred`). Enforces strict `owner == caller_principal` isolation (no owner `0` wildcard bypass) and atomic `revoke_key_for_owner` without copying secrets onto the stack.
3. **XChaCha20-Poly1305 AEAD & post-ExoPhoenix reseeding** (`xchacha20.rs`): uses 192-bit nonces (`monotonic_counter[8] || epoch_salt[16]`) with exhaustion guard (`u64::MAX - 4_000_000`). `xchacha20_open` returns `Option<usize>` so valid 0-byte plaintexts (`Some(0)`) are strictly distinct from authentication failures (`None`). `xchacha20_reseed_with_timestamp` conditions fresh kernel CSPRNG bytes, wake entropy, wake timestamp, prior salt, and counter via BLAKE3.
4. **Streaming strict Ed25519 verification** (`verify.rs`): `8` generation-tagged verification contexts (`4` per owner, `4096`-byte max message, ~30 s abandonment timeout, explicit `VERIFY_OP_ABORT = 3`) using `ed25519_dalek::VerifyingKey::verify_strict` (anti-malleability and anti-low-order-key checks).
5. **`ExoIPC-KX` internal session protocol** (`tls.rs`, `tls_handler.rs`): lightweight X25519 + domain-separated BLAKE3-KDF + XChaCha20-Poly1305 inter-server session protection (`16` sessions, `4` per owner, ~60 s idle timeout). Wire opcodes remain `CRYPTO_TLS_*` for ABI compatibility, while documentation and implementation explicitly distinguish `ExoIPC-KX` from RFC 8446 / X.509 TLS 1.3. Uses dedicated `ephemeral_private` storage (scrubbed immediately on DH or error), deterministic sequence-bound nonces (`write_iv[12] || seq[8] || dir_tag[4]`), AAD binding `(ContentType, suite, seq)`, and strict monotonic `recv_counter` anti-replay protection.
6. **Anchored internal Ed25519 PKI & hole-safe CRL** (`pki.rs`): generates an ephemeral boot Root CA from `SYS_GETRANDOM`, rejects forged/untrusted self-signed `Root` certificates, anchors `validate_chain` strictly at `ROOT_CERTIFICATE`, enforces `SIGN_CERTIFICATES` and strict `Root -> Intermediate -> Leaf` hierarchy, and scans all `64` CRL slots so `unrevoke_certificate` never hides higher-index revocations.
7. **Authenticated ExoPhoenix Wave R0 wake** (`dispatch.rs`): validates Ring 0 `IPC_SEND | IPC_MANAGE` capability AND `sender_pid == 0`, reads `(entropy, timestamp)` strictly from request payload (never `cap_token` bytes), reseeds XChaCha20 nonce salt, shreds all pre-Phoenix keystore keys, closes all pre-Phoenix `ExoIPC-KX` sessions, clears all verify contexts, and returns a monotonic `epoch_id`.

---

## 1. Module Architecture

| Path | Responsibility |
| :--- | :--- |
| `servers/crypto_server/src/lib.rs` | `#![no_std]` library root exposing all modules and `secure_random()` (`SYS_GETRANDOM` with retry on bare-metal `target_os = "none"`). |
| `servers/crypto_server/src/main.rs` | `#![no_std] #![no_main]` entry point (`_start`), `RUNTIME_PID` capture, endpoint `4` registration, scrubbed receive loop, exact `recv_bytes` length check, and periodic maintenance (`ETIMEDOUT` + stride `64`). |
| `servers/crypto_server/src/wire.rs` | Re-exports canonical `exo-wire` 240-byte `CryptoRequest`/`CryptoReply`, `CRYPTO_REQUEST_HEADER_SIZE = 40`, `IPC_REPLY_TIMEOUT_MS = 12`, volatile `wipe_bytes`, request/reply scrubbers, and keyed BLAKE3 KDF (`derive_key_hkdf`). |
| `servers/crypto_server/src/dispatch.rs` | Zero-Trust confinement gate, capability check, stable authenticated principal derivation, all 17 opcode handlers, bounded `send_reply`, and testable `DispatchHooks` (`handle_request_with`). |
| `servers/crypto_server/src/keystore.rs` | 64-slot static keystore (`8`/owner), 24-bit generation-tagged handles, strict owner isolation, CSPRNG-backed in-place rotation, atomic `revoke_key_for_owner`, expiration, and DoD 5220.22-M shredding. |
| `servers/crypto_server/src/xchacha20.rs` | `XChaCha20-Poly1305` AEAD (`xchacha20_seal`, `xchacha20_seal_with_nonce`, `Option<usize>` `xchacha20_open`) with overflow-guarded monotonic nonce counter and BLAKE3-conditioned `xchacha20_reseed_with_timestamp`. |
| `servers/crypto_server/src/verify.rs` | 8-slot streaming `verify_strict` Ed25519 engine with generation-tagged handles, `VERIFY_OP_ABORT`, ~30 s timeout eviction, and volatile scrubbing. |
| `servers/crypto_server/src/tls.rs` | `ExoIPC-KX` session pool (`16` slots, `4`/owner), X25519 ECDH (RFC 7748 §6 neutral-point rejection), BLAKE3-KDF traffic keys/IVs, deterministic counter nonces, AAD, anti-replay, and `close_all_pre_phoenix()`. |
| `servers/crypto_server/src/tls_handler.rs` | Wire framing for `CRYPTO_TLS_*` opcodes, distinguishing exact 67-byte legacy ClientHello from 74-byte `TLS_OP_COMPLETE_CLIENT`, and scrubbing temporary record buffers. |
| `servers/crypto_server/src/pki.rs` | CSPRNG-bootstrapped internal Root CA, strict `verify_certificate` / `validate_chain` anchored at `ROOT_CERTIFICATE`, and full-table 64-entry CRL. |

---

## 2. IPC Wire Protocol (`v3`)

Requests arrive in a 240-byte `CryptoRequest` (`40`-byte header + `200`-byte payload, `cap_token` at bytes `[20..40]`). Replies use a 240-byte `CryptoReply` (`16`-byte header with `sender_pid = runtime_pid()` + `224`-byte `data`) transmitted with `ipc_send_timeout_flags(12)`.

**Owner principal rule:** For userspace callers (`req.sender_pid != 0`, kernel-stamped by Ring 0 on endpoint `4`), the authenticated owner principal is `req.sender_pid as u64`. This allows callers to hold 300 s keystore keys and 60 s `ExoIPC-KX` sessions across 1 s ExoKairos `CapToken` refreshes without losing ownership. Ring 0 callers (`req.sender_pid == 0`, such as ExoPhoenix `F6` and `PHOENIX_WAKE_ENTROPY`) remain keyed by their unforgeable kernel-minted `cap_token.object_id()`.

| Opcode | Name | Request Payload Layout | Reply (`status == 0`) |
| :---: | :--- | :--- | :--- |
| `0` | `CRYPTO_DERIVE_KEY` | `[0]` valid `KeyType` (`0..=6`), `[1..]` key material | `key_handle` (generation-tagged opaque handle) |
| `1` | `CRYPTO_RANDOM` | `[0]` byte count `n` (`1..=224`; `0` or `> 224` -> `ARGS`) | `n` CSPRNG bytes in `data` (`CRYPTO_FAULT` on RNG error) |
| `2` | `CRYPTO_ENCRYPT` | `[0..4]` `key_handle`, `[4..6]` `len`, `[6..6+len]` plaintext (`len <= 184`) | `nonce[24] \|\| ciphertext[len] \|\| tag[16]` |
| `3` | `CRYPTO_DECRYPT` | `[0..4]` `key_handle`, `[4..6]` `len`, `[6..6+len]` `nonce \|\| ct \|\| tag` | Plaintext (`0..=184` bytes; 0-byte plaintext returns `OK`, `data_len = 0`) |
| `4` | `CRYPTO_HASH` | Raw input bytes (`0..=200`) | 32-byte BLAKE3 digest |
| `5` | `CRYPTO_SIGN` | `[0..4]` `key_handle`, `[4..6]` `msg_len`, `[6..]` message | 64-byte Ed25519 signature |
| `6` | `CRYPTO_VERIFY` | `0=BEGIN` (`pk[32] \|\| sig[64] \|\| total_len[2]`), `1=UPDATE` (`ctx[4] \|\| len[2] \|\| chunk`), `2=FINAL` (`ctx[4]`), `3=ABORT` (`ctx[4]`) | `key_handle = ctx_handle` (`CRYPTO_ERR_AUTH` on invalid signature) |
| `7` | `CRYPTO_TLS_INIT` | Optional `[0..4]` `peer_pid` | `key_handle = session_handle`, `data = ClientHello[67]` |
| `8` | `CRYPTO_TLS_HANDSHAKE` | `0=RESPOND` (`peer[4] \|\| len[2] \|\| ClientHello[67]`), `1=COMPLETE_CLIENT` (`handle[4] \|\| len[2] \|\| ServerHello[67]`), or legacy raw `ClientHello[67]` | `RESPOND`: `session_handle` + `ServerHello[67]`; `COMPLETE_CLIENT`: `OK` |
| `9` | `CRYPTO_TLS_CLOSE` | `[0..4]` `session_handle` | `key_handle = session_handle` |
| `10` | `CRYPTO_KEY_REVOKE` | `[0..4]` `key_handle` | Atomic owner check + DoD shred, `OK` |
| `11` | `CRYPTO_KEY_ROTATE` | `[0..4]` `key_handle` | In-place CSPRNG+BLAKE3 rotation, preserves `key_handle` |
| `12` | `CRYPTO_KEY_REVOKE_OWNER` | Empty | `key_handle = revoked_count` |
| `13` | `CRYPTO_KEY_STATS` | Empty | `20` bytes LE: `active, expired, revoked, free, active_counter` |
| `14` | `CRYPTO_TLS_ENCRYPT` | `[0..4]` `session_handle`, `[4..6]` `len`, `[6..]` plaintext | `nonce[24] \|\| ct[len] \|\| tag[16]` (deterministic counter nonce + AAD) |
| `15` | `CRYPTO_TLS_DECRYPT` | `[0..4]` `session_handle`, `[4..6]` `len`, `[6..]` record | Decrypted plaintext (`CRYPTO_ERR_AUTH` on tamper or replay) |
| `16` | `CRYPTO_TLS_SERVER_PUBKEY` | Empty | `32` bytes: Ed25519 public key of the TLS server identity key, created on first call from hardware-seeded entropy and bound to the caller (`CRYPTO_ERR_CRYPTO_FAULT` without a hardware seed, `CRYPTO_ERR_KEY_INVALID` for another caller) |
| `17` | `CRYPTO_TLS_SERVER_SIGN` | TLS 1.3 server `CertificateVerify` input (`98 + 32` or `98 + 48` bytes) | `64`-byte Ed25519 signature; any other message is `CRYPTO_ERR_ARGS` |
| `255` | `PHOENIX_WAKE_ENTROPY` | Ring 0 only (`sender_pid == 0`, `IPC_SEND \| IPC_MANAGE`): `entropy[8] \|\| timestamp[8]` | Reseeds AEAD, revokes keys/sessions/verify contexts and the TLS server key, returns `epoch_id[8]` |

Status codes: `0 = CRYPTO_OK`, `1 = CRYPTO_ERR_ARGS`, `2 = CRYPTO_ERR_KEY_INVALID`, `3 = CRYPTO_ERR_AUTH`, `4 = CRYPTO_ERR_CAP`, `5 = CRYPTO_ERR_BUSY`, `6 = CRYPTO_ERR_CRYPTO_FAULT`.

---

## 3. Cross-Module Integration & Trust-Root Boundary Audit

To eliminate silent mismatches, stale hardcoded PIDs, and undocumented shadow cryptographic behavior, all consumers and Ring 0 boundaries were audited and aligned:

| Component | Integration Contract with `crypto_server` |
| :--- | :--- |
| **Ring 0 IPC Auth** (`kernel/src/syscall/table/ipc/channel.rs`) | `validate_ipc_envelope_auth` accepts canonical 240-byte `CryptoRequest` envelopes targeting `ServiceClass::CryptoServer` by validating the 20-byte `ExoCapTokenWire` at `[20..40]` through `CapToken::from_bytes` + `check_token_owner` + ExoKairos TTL enforcement (unblocking `exosh -> crypto_server` without relaxing policy). `is_reserved_kernel_ipc` continues blocking userspace `PHOENIX_WAKE_ENTROPY`. |
| **Ring 0 Live PID Discovery** (`kernel/src/syscall/table/ipc/security_ops.rs`, `libs/exo-srv-rt`) | `SYS_EXO_PLEDGE(0, 4, endpoint_id)` (restricted to PID 1 and kernel-attested system services; `EPERM` for Ring 3 `Unknown`) returns the live owner PID of a registered service endpoint (`exo_srv_rt::endpoint_owner_pid`). Replaces hardcoded legacy `CRYPTO_SERVER_PID = 5` across dynamic `init_server` spawns and ExoPhoenix cold respawns. |
| **Ring 0 ExoPhoenix Wake** (`kernel/src/exophoenix/handoff.rs`, `fault_inject.rs`) | `phoenix_wake_entropy()` mixes lock-free hardware `rdrand_fill` with TSC/APIC/SSR state conditioned via BLAKE3 (respecting invariant `S1`: zero spinlocks). Failed `crypto_server` wake ACKs log an explicit `ExoLedger` degraded event (`0x0504_0001`). `F6` (`phoenix_inject_crypto_aead_nonce_verify`) exercises live `CRYPTO_DERIVE_KEY`, `CRYPTO_ENCRYPT`, `PHOENIX_WAKE_ENTROPY`, and post-switch key revocation + nonce uniqueness. |
| **Ring 0 ExoVeil PKS** (`kernel/src/security/exoveil.rs`) | `PksDomain::Credentials` is strictly a Ring 0 hardware PKS domain scoped inside Ring 0 (`pks_with_domain`); Stratum 1 `crypto_server` runs in hardware DPL 3 and never touches `IA32_PKRS`. |
| **`exo_shield`** (`servers/exo_shield/src/signatures/update.rs`) | Uses canonical `exo-wire` `CryptoRequest`/`CryptoReply` (zero duplicate structs), resolves live `crypto_server` PID via `endpoint_owner_pid(4)`, revokes capability tokens via `exo_cap_revoke` after each verification, enforces `<= 4096` byte updates, aborts contexts via `VERIFY_OP_ABORT` on mid-stream error, and verifies `reply.sender_pid` strictly via `peer_service_class == SVC_CRYPTO_SERVER`. |
| **`exosh`** (`servers/exosh/src/builtins/bench.rs`) | Uses canonical `exo-wire` types, resolves live `crypto_server` PID via `endpoint_owner_pid(4)`, refreshes & revokes `ExoCapTokenWire` every `500 ms` (before 1 s ExoKairos TTL) and on exit/Ctrl-C, and verifies reply sender class and length. |
| **`exo-pkg`** (`libs/exo-pkg/src/verify.rs`) | Resolves live `crypto_server` PID via `SYS_EXO_PLEDGE(0, 4, 4)`, registers its reply endpoint, reuses a single `ExoCapTokenWire` across `BEGIN -> UPDATE -> FINAL` (with `ABORT` on failure), revokes the token on every exit path, and validates `reply.sender_pid == crypto_pid`. |
| **Bare `coreutils`** (`userspace/apps/coreutils/src/bare/cmds/system.rs`) | Removed false-positive `exo install` / `exo compat install` stubs that previously printed `Verifying signature via crypto_server (Ed25519) : OK` without contacting `crypto_server`; both commands now fail closed (exit code `1`). |

### Explicit Boundary: Non-Delegated Cryptographic Subsystems

The following subsystems intentionally do **not** route through Stratum 1 `crypto_server` because of privilege-level ordering, bootstrap dependency, or filesystem data-path latency. None operate as hidden shadow clones of `crypto_server`'s IPC API:

1. **`exo-boot` (`EXOSIG01`) & `loader`/`kernel` (`EXOSIG\0\0` / `EXOMOD`)**: Pre-userspace boot-chain Ed25519 verification runs before `init_server` or `crypto_server` exist. (`exo-boot` uses Ed25519-SHA512; `loader` and `kernel` module signing use Ed25519-BLAKE3 with build-time public keys.)
2. **Ring 0 `kernel/src/security/crypto/`, `exofs/crypto/`, and `libs/exo-fscrypt`**: In-kernel storage encryption and Ring 0 primitives use `XChaCha20-BLAKE3` AEAD (`nonce[24] || ct || blake3_mac[32]`), which is **wire-incompatible** with `crypto_server`'s `XChaCha20-Poly1305` (`nonce[24] || ct || poly1305_tag[16]`). They serve separate data planes (storage/Ring 0 vs Stratum 1 IPC service).
3. **`init_server` (`PHX-03` binary hashing)**: Computes local BLAKE3 hashes of Stratum 1 ELF binaries (including `crypto_server` itself) during boot and ExoPhoenix cold respawn, where `crypto_server` is either not yet running or being respawned.

---

## 4. Verification

All commands run in WSL from the repository root:

```bash
# Host unit & integration tests (crypto_server + exo_shield + all Stratum 1 crates)
cargo test -p exo-ring1-unit
cargo test -p exo-shield --lib

# Bare-metal Stratum 1 target compilation checks
cargo check -p exo-crypto-server -p exo-shield -p exosh \
  --target x86_64-exo-userspace.json \
  -Z json-target-spec -Z build-std=core,alloc,compiler_builtins \
  -Z build-std-features=compiler-builtins-mem

# Shared package verification crate & kernel compilation/tests
cargo check --manifest-path libs/exo-pkg/Cargo.toml
cargo check --manifest-path tests/exo-compliance/Cargo.toml --bins

# CI invariant, safety-contract, and static-analysis gates
python3 tools/check_phoenix_strata.py
python3 tools/check_ipc_policy_mirror.py
python3 tools/check_service_order.py
python3 tools/check_abi_sync.py
python3 tools/check_module_hygiene.py
python3 tools/audit_constants.py --fail-on-warn
python3 tools/scan_unsafe_contracts.py --dir servers --list | grep -i crypto_server
semgrep --config tools/semgrep-rules/exoos.yaml --error --no-git-ignore servers/crypto_server
```
