<div align="center">

```text
               ███████╗██╗  ██╗ ██████╗       ██████╗ ███████╗
               ██╔════╝╚██╗██╔╝██╔═══██╗     ██╔═══██╗██╔════╝
               █████╗   ╚███╔╝ ██║   ██║     ██║   ██║███████╗
               ██╔══╝   ██╔██╗ ██║   ██║     ██║   ██║╚════██║
               ███████╗██╔╝ ██╗╚██████╔╝     ╚██████╔╝███████║
               ╚══════╝╚═╝  ╚═╝ ╚═════╝       ╚═════╝ ╚══════╝
```

### Reproducible Research Platform for ExoPhoenix Fault Survival & Hardware Confinement

[![Version](https://img.shields.io/badge/version-v0.2.0%20Strata-22c55e?style=flat-square)](CLAIMS.md)
[![Profile](https://img.shields.io/badge/profile-pure%20Rust%20%2B%20asm%20%7C%20compat-orange?style=flat-square&logo=rust)](CLAIMS.md)
[![Target](https://img.shields.io/badge/target-x86__64--unknown--exo-blue?style=flat-square)](docs/ARCHITECTURE.md)
[![Models](https://img.shields.io/badge/TLA%2B-Monte%20Carlo%20(565M%20states)-8b5cf6?style=flat-square)](CLAIMS.md)
[![Crypto](https://img.shields.io/badge/crypto-XChaCha20--Poly1305%20%C2%B7%20ExoIPC--KX-22c55e?style=flat-square)](docs/SECURITY_MODEL.md)
[![License](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)

</div>

**Principle: Proof before Product · Code = Only Truth.**

Exo-OS (`v0.2.0 "Strata"`) is a **reproducible `x86_64` research platform** centered on **ExoPhoenix** (survival of Ring 0 faults, repair of the kernel code and bounded service restart, by **one** kernel: a second one that would take over is planned, and does not run today) and **hardware-enforced confinement**. It does **not** position itself as a general-purpose desktop replacement for Windows/Linux or a certified sovereign/government OS; a confined network appliance is deferred until external demo reproducibility (Phase 2) and first bare-metal boot qualification `F10` (Phase 3) are completed.

---

## Verified Architecture Facts (Code Truth)

| Property | Verified State (`v0.2.0 "Strata"`) | Source / Evidence |
| :--- | :--- | :--- |
| **Kernel Model & Size** | **Hybrid Rust `#![no_std]` kernel** — `168,849` non-blank/non-comment lines across `741` non-test `.rs` files (`174,022` across `764` total `.rs` files in `kernel/src/`; release ELF `~29.5 MiB`) | [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) |
| **Privilege Model** | System servers live in **logical Stratum 1** and execute in hardware **DPL 3 / Ring 3** (`GDT_USER_CS64` / `GDT_USER_DS`), isolated by capabilities and a **100-route** default-deny IPC allowlist | [`docs/SECURITY_MODEL.md`](docs/SECURITY_MODEL.md) |
| **ExoPhoenix Timings (QEMU/KVM)** | Nominal switch **`~10–12 ms`** (asked for by a command: the kernel stops its processors, checks and repairs its own code, and goes on), post-fault `COLD_RESPAWN` **`74–169 ms`**, loopback TCP reconvergence **`~354 ms`**; uncached `4.10 MiB` BLAKE3 check has **bounded** cost (not `O(1)`). Bare-metal `F10` is **pending** | [`docs/EXOPHOENIX_BENCHMARK.md`](docs/EXOPHOENIX_BENCHMARK.md) |
| **Network Recovery** | Documented fast reconvergence (stateless UDP + client TCP reconnect); in-SSR TCP survival rejected (`TcpStateStore` `386 KiB` > `64 KiB` SSR) | [`docs/EXOPHOENIX_BENCHMARK.md`](docs/EXOPHOENIX_BENCHMARK.md) |
| **Cryptography** | Verified boot of the kernel via Ed25519 (`verify_strict`) + SHA-512 (`exo-verity`), on the UEFI image only; X.509 **TLS 1.3** client and server in applications (`exo-tls-client`, rustls on RustCrypto), measured under QEMU only, without mTLS nor a production certificate path | [`docs/SECURITY_MODEL.md`](docs/SECURITY_MODEL.md), [`docs-en/networking/tls.md`](docs-en/networking/tls.md) |
| **Abstract Models** | **12 core TLA+ modules** (+ composition/stress variants, `565,076,967` Monte Carlo states, `0` violations) — **not** a formal proof of the Rust binary (`0` Coq `.v` files) | [`CLAIMS.md`](CLAIMS.md) · [`docs/Exo-OS-TLA+/`](docs/Exo-OS-TLA+/) |
| **Build Profiles & `std`** | **`pure`** (default: Rust + required hardware asm, no `libc`/`musl`, `strict_exec_signatures`) · **`compat`** (separate, confined); native `library/std` port (`target_os = "exo"`) with `33` coreutils binaries | [`docs-en/userspace/std-integration.md`](docs-en/userspace/std-integration.md) |

---

## Quick Start (Linux / WSL2)

```bash
# Prerequisites (Ubuntu / Debian / WSL2)
sudo apt update && sudo apt install -y build-essential qemu-system-x86 xorriso grub-pc-bin grub-common mtools llvm rsync
rustup toolchain install nightly-2026-03-19
rustup component add rust-src rustfmt clippy llvm-tools --toolchain nightly-2026-03-19
rustup target add x86_64-unknown-none x86_64-unknown-uefi --toolchain nightly-2026-03-19

# Build & run
make qemu-nographic                  # Headless serial boot (Ctrl+A then X to exit)
make qemu                            # Graphical boot (VirtIO-GPU / VGA framebuffer)

# Verification, static audits & deterministic supply-chain SBOM
make test                            # Constant/service/strata audits + kernel host unit tests
make test-exofs                      # ExoFS unit tests
make sbom                            # Deterministic CycloneDX 1.5 SBOM + SHA256SUMS (target/sbom/)
python3 tools/audit_constants.py --fail-on-warn
cargo deny --manifest-path ./Cargo.toml --all-features check all
```

---

## Documentation

### Core Showcase
- **[`CLAIMS.md`](CLAIMS.md)** — Four-column evidence matrix (`Proven Bare-Metal` · `Measured QEMU/KVM` · `TLA+ Abstract Model` · `Not Implemented`) with reproduction commands.
- **[`SECURITY.md`](SECURITY.md)** — Vulnerability reporting policy, security boundaries, and known Phase 2/3 gaps.
- **[`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)** — Hybrid kernel layout, logical Stratum 1 (DPL 3) model, 6 Cargo workspaces, ExoPhoenix & ExoFS placement.
- **[`docs/SECURITY_MODEL.md`](docs/SECURITY_MODEL.md)** — Verified boot, Kernel ExoShield v1.0, levels and tokens, and honest VT-d / ExoFS limitations.
- **[`docs/EXOPHOENIX_BENCHMARK.md`](docs/EXOPHOENIX_BENCHMARK.md)** — QEMU/TCG & QEMU/KVM `F0`–`F9` measurements and bounded BLAKE3 analysis.
- **[`docs/HARDWARE_COMPATIBILITY.md`](docs/HARDWARE_COMPATIBILITY.md)** — Verified QEMU devices, bare-metal blockers, and `F10` certification checklist.

### Deep Reference & Archives
- **[`docs-en/README.md`](docs-en/README.md)** — Code-verified per-subsystem technical documentation (`kernel/`, `servers/`, `drivers/`, `libs/`, `library/std/`).
- **[`docs/Exo-OS-TLA+/`](docs/Exo-OS-TLA+/)** — TLA+ abstract specifications and TLC / Monte Carlo configurations.
- **[`docs/archive/`](docs/archive/)** — Read-only historical French drafts, audit reports, and desktop screenshots.

---

*Exo-OS `v0.2.0 "Strata"` · Licensed under [`GPL-3.0`](LICENSE)*
