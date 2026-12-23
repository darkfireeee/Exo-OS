# Security Policy — Exo-OS

> **Positioning:** Exo-OS (`v0.2.0 "Strata"`) is a **reproducible research platform** focused on **ExoPhoenix** (Ring 0 fault survival and bounded service restart) and **hardware-enforced confinement** on `x86_64`. It is **not** a certified sovereign/government OS and does **not** operate a production CVE program or signed A/B OTA update infrastructure.

---

## 1. Supported Versions

| Version / Branch | Status | Security Fixes |
| :--- | :--- | :--- |
| `main` (`v0.2.0 "Strata"` research track) | Active | Best-effort fixes on verified bugs within research scope |
| `< 0.2.0` (`v0.1.0`, historical tags) | Unsupported | None |

---

## 2. Reporting a Vulnerability

Please **do not** disclose security vulnerabilities in public GitHub issues before coordination.

1. Use **GitHub Private Security Advisories** on [`darkfireeee/Exo-OS`](https://github.com/darkfireeee/Exo-OS/security/advisories/new).
2. Include in your report:
   - Exact commit SHA (`git rev-parse HEAD`) and build profile (`EXO_PROFILE=pure` or `EXO_PROFILE=compat`).
   - Exact `file:line` references and affected boundary (e.g., Ring 0 syscall validation, logical Stratum 1 IPC gate, `exo-verity` boot check, IOMMU/DMA).
   - Minimal reproduction command or QEMU invocation and observed logs (`serial` / `0xE9` debugcon).
3. **Response expectations:** Exo-OS is maintained as a research platform. Reports are acknowledged on a best-effort basis (target: within 7 days) and tracked transparently against [`CLAIMS.md`](CLAIMS.md).

---

## 3. Security Boundaries in Scope

The following implemented mechanisms are explicitly in scope for security reports (see [`docs/SECURITY_MODEL.md`](docs/SECURITY_MODEL.md) and [`CLAIMS.md`](CLAIMS.md)):

- **Verified boot (`libs/exo-verity/`, `exo-boot/src/kernel_loader/verify.rs`):** fail-closed Ed25519 (`verify_strict`) + SHA-512 `EXOSIG01` footer verification; tampered images are refused even in dev mode.
- **Build profile confinement (`Makefile`, `kernel/Cargo.toml`):** `EXO_PROFILE=pure` (default) enables `strict_exec_signatures`, strips `libc`/`musl`/`ld-exo.so` from staging, and excludes `phoenix-fault-injection` hooks.
- **Hardware & logical privilege separation:** Ring 0 kernel (`kernel/src/`), logical Stratum 1 `#![no_std]` servers executing in hardware **DPL 3 / Ring 3** (`GDT_USER_CS64` / `GDT_USER_DS`), and Stratum 2 / Ring 3 applications.
- **Kernel & Stratum 1 access control:**
  - Dual capability tables (`pcb.cap_table`, `KERNEL_CAP_TABLE`, constant-time `verify_cap_token()`).
  - Compile-time **118-route** default-deny IPC allowlist (`kernel/src/security/ipc_policy.rs` mirrored by `servers/ipc_router/src/exocordon.rs`, audited by `tools/check_ipc_policy_mirror.py`).
  - Zero-Trust monotonic `pledge()` restrictions (`kernel/src/security/zero_trust/`) and Stratum 1 server IPC gates (`crypto_server`, `device_server`, `fb_server`, `input_server`, `init_server`, `memory_server`, `exo_shield`).
- **ExoPhoenix recovery invariants:** `PHOENIX_WAKE_ENTROPY` restricted to `sender_pid == 0` with `IPC_MANAGE`; immutable `ExoLedger` P0 zone (`kernel/src/security/exoledger.rs`); uncached full BLAKE3 verification of Kernel A `.text`/`.rodata` + 7 Stratum 1 ELFs.

---

## 4. Documented Limitations (Known Gaps — Not 0-Days)

To avoid wasted triage, the following gaps are **already known, documented in [`CLAIMS.md`](CLAIMS.md), and tracked in the roadmap**:

1. **No standard X.509 TLS 1.3 / mTLS stack yet:** `servers/crypto_server/` implements an internal X25519 + BLAKE3-KDF + XChaCha20-Poly1305 protocol (**`ExoIPC-KX`**), not RFC 8446 / X.509 TLS 1.3.
2. **Intel VT-d NIC confinement & ACPI RMRR (Phase 3):** `kernel/src/memory/dma/iommu/intel_vtd.rs` currently enforces hardware default-deny on unenumerated BDFs and QEMU `edu` (`0x1234:0x11e8`), but passes through enumerated boot PCI classes (including `0x02` Network and `0x1AF4` VirtIO) and parses ACPI `DRHD` entries only (no `RMRR` yet). Strict per-NIC `NetGrant` translation is tracked for Phase 3.
3. **ExoFS encryption-at-rest & catalog durability:** `libs/exo-fscrypt` is not wired into the active mount path (`unlock_encrypted_volume()` is uncalled) and has a documented keystream-reuse blocker; catalog updates are rewritten in place without power-loss checksums (see [`docs-en/kernel/exofs.md`](docs-en/kernel/exofs.md)).
4. **Boot attestation & module PKI:** `integrity_check::secure_boot::verify_boot_attestation()` is not yet wired to a signed `exo-boot` attestation structure, and module `code_signing` PKI provisioning is deployment-dependent.
5. **Bare-metal qualification (`F10`) pending:** all ExoPhoenix recovery measurements are currently QEMU/KVM results (see [`docs/EXOPHOENIX_BENCHMARK.md`](docs/EXOPHOENIX_BENCHMARK.md) and [`docs/HARDWARE_COMPATIBILITY.md`](docs/HARDWARE_COMPATIBILITY.md)).
6. **TLA+ models scope:** TLA+ specifications (`docs/Exo-OS-TLA+/`) verify abstract protocol models via TLC / Monte Carlo simulation; they are **not** formal proofs of the compiled Rust binary (`0` Coq `.v` files).
7. **Out-of-scope hardware threats:** Rowhammer on non-ECC DRAM, compromised UEFI firmware/SMM/CPU microcode, physical cold-boot attacks, and pre-deployment supply-chain compromise.

---

## 5. Local Security Verification & Supply-Chain Hygiene

Run from Linux / WSL2 at the repository root:

```bash
# Static security & architectural invariants
python3 tools/audit_constants.py --fail-on-warn
python3 tools/check_service_order.py
python3 tools/check_phoenix_strata.py
python3 tools/check_ipc_policy_mirror.py
python3 tools/check_abi_sync.py
python3 tools/check_crate_dag.py
python3 tools/check_arch_asm_border.py
python3 tools/check_module_hygiene.py
python3 tools/scan_unsafe_contracts.py --dir all

# Dependency, license, and advisory gate (cargo-deny >= 0.16 / CI uses 0.22.2)
cargo deny --manifest-path ./Cargo.toml --all-features check all

# Semgrep custom kernel/server rules
semgrep --config tools/semgrep-rules/exoos.yaml --error \
  exo-boot/src loader/src kernel/src servers userspace

# Deterministic CycloneDX 1.5 SBOM + SHA-256 manifest
make sbom

# Kernel Ed25519 signature verification (after make keygen-kernel && make release)
make verify-kernel
```
