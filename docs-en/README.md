# Exo-OS Documentation

Welcome to the English technical documentation for **Exo-OS** (`v0.2.0 "Strata"`), a capability-based, dual-kernel fault-tolerant **hybrid Rust kernel** (`168,849` non-blank/non-comment lines across `741` non-test `.rs` files in `kernel/src/`; `174,022` across `764` total `.rs` files; `~29.5 MiB` release binary) for `x86_64`.

> [!NOTE]
> All documentation in `docs-en/` is verified against the actual source code (`Cargo.toml`, `libs/Cargo.toml`, `Makefile`, `kernel/`, `drivers/`, `servers/`, `libs/`, and `library/std/`). Verifiable evidence lives in [`../CLAIMS.md`](../CLAIMS.md), vulnerability reporting in [`../SECURITY.md`](../SECURITY.md), and the four canonical top-level guides in [`../docs/ARCHITECTURE.md`](../docs/ARCHITECTURE.md), [`../docs/SECURITY_MODEL.md`](../docs/SECURITY_MODEL.md), [`../docs/EXOPHOENIX_BENCHMARK.md`](../docs/EXOPHOENIX_BENCHMARK.md), and [`../docs/HARDWARE_COMPATIBILITY.md`](../docs/HARDWARE_COMPATIBILITY.md). Historical French design drafts are preserved in [`../docs/archive/`](../docs/archive/).

> [!IMPORTANT]
> **Positioning:** Exo-OS is a **reproducible research platform** centered on **ExoPhoenix** (Ring 0 fault survival + bounded service restart) and **hardware-enforced confinement**. It does not target general-purpose desktop replacement or sovereign/government certification; a confined network appliance is deferred to Phase 2. System servers live in **logical Stratum 1** and execute in hardware **DPL 3 / Ring 3** (`GDT_USER_CS64` / `GDT_USER_DS`).

---

## Documentation Index

### Architecture
- [System Overview](architecture/overview.md) — Privilege rings, layer hierarchy, lock ordering, Stratum 1 supervision, ExoPhoenix SSR, and architectural rules.
- [Repository Layout](architecture/repository-layout.md) — Verified 6-workspace topology (`Cargo.toml`, `exo-boot/`, `libs/`, `libs/wayland-rs/`, `userspace/`, `tests/exo-compliance/`), `library/std/`, and `tools/`.
- [Kernel Types & ABI](architecture/kernel-types-and-abi.md) — Canonical shared types (`libs/exo_types`), leaf ABI contracts (`libs/exo-abi`), wire protocols (`libs/exo-wire`), Stratum 1 micro-runtime (`libs/exo-srv-rt`), and syscall ranges (`0..=549`).
- [Driver Framework](architecture/driver-framework.md) — Ring 0 / Stratum 1 (DPL 3) driver boundary, `exo_os_drivers` traits, driver syscalls (`530..=549`), IRQ routing v10, IOMMU ownership, and DMA safety.

### Boot
- [exo-boot](boot/exo-boot.md) — UEFI bootloader, GPT layout, Ed25519 kernel verification, and `BootInfo`.
- [Boot Sequence](boot/boot-sequence.md) — Early x86_64 initialization, `kernel_init()` phases, and Stratum 1 wave startup.

### Kernel (`kernel/src/`)
- [Architecture (`arch/x86_64`)](kernel/arch.md) — BSP/AP boot, GDT/IDT, APIC/IOAPIC, TSS, TSC/HPET, and SMP initialization.
- [Memory (`memory/`)](kernel/memory.md) — Physical frame allocation, `EmergencyPool`, SLUB/hybrid heap, CoW, VMA, and KPTI.
- [Scheduler (`scheduler/`)](kernel/scheduler.md) — TCB layout, context switching, lazy FPU, CFS/RT/EDF policies, and SMP load balancing.
- [Process (`process/`)](kernel/process.md) — PCB lifecycle, `fork`/`exec`/`exit`, signals, `SignalTcb`, and ELF loading.
- [IPC (`ipc/`)](kernel/ipc.md) — `SpscRing`, endpoints, capabilities, zero-copy SHM, and mailboxes.
- [ExoFS (`fs/`)](kernel/exofs.md) — Native object filesystem: what is in use, on-disk format, write path, power-loss behavior, and known limits.

### Security
- [Security Overview](security/overview.md) — Capability model, Zero-Trust `pledge`/`unveil`, ExoSeal, ExoCage, and ExoKairos.
- [File tokens](security/file-tokens.md) — A program has the files that it was given, and asks a person for the others.
- [ExoShield](security/exoshield.md) — Kernel ExoShield v1.0 & logical Stratum 1 (DPL 3) the `exo_shield` server.
- [ExoPhoenix](security/exophoenix.md) — Dual-kernel fault tolerance, Stage0 IOMMU blocking, SSR layout, and resurrection flow.

### Stratum 1 Servers (`servers/`, Hardware DPL 3)
- [`ipc_router`](servers/ipc-router.md) — Endpoint `2`: ExoCordon 102-edge IPC policy broker, service registry, security gate, and load balancer.
- [`memory_server`](servers/memory-server.md) — Endpoint `5`: Per-PID memory quotas, strict W^X private regions, ACL-gated SHM, and dead-PID reclamation.
- [`init_server`](servers/init-server.md) — Endpoint `1`: Service supervision, dependency waves, 3-strike watchdog, PHX-03 BLAKE3 manifest, and ExoPhoenix cold respawn.
- [`exo_shield`](servers/exo-shield.md) — Endpoint `10`: confines the programs that look for a hole, and tells people, and Stratum 1 isolation broadcast.
- [`crypto_server`](servers/crypto-server.md) — Endpoint `4`: Entropy-seeded keystore, XChaCha20-Poly1305 AEAD, Ed25519, the key of the TLS server, and Phoenix wake.
- [`device_server`](servers/device-server.md) — Endpoint `6`: GI-03 PCI device registry, Ring 0-aligned 6-class claim validation, multi-device release, IOMMU fault ledger, hotplug queue, and capped power backoff.
- [`fb_server`](servers/fb-server.md) — Endpoint `20`: Framebuffer MMIO guardian, bounds-checked RAM shadow scanout, zero-leak `SurfaceGrant` lifecycle, reply-endpoint anti-spoofing, and emergency VT100 fallback.
- [`input_server`](servers/input-server.md) — Endpoint `11`: Input event broker, service-class device routing, anti-hijack keyboard seat focus with zero backpressure leakage, per-PID quotas, and quarantine eviction.
- [`tty_server`](servers/tty-server.md) — Endpoint `12`: TTY line discipline, bit-63 `RawCall` and reply anti-spoofing, class-protected `TIOCSPGRP` / `Ctrl+C` / `Ctrl+D`, dead-reader line preservation, and non-deadlocking I/O.
- [`scheduler_server`](servers/scheduler-server.md) — Endpoint `8`: Scheduling policy & RT admission server, cross-PID anti-hijack, nice/RT privilege enforcement, ceiling-rounded 95% RT budget with rollback and demotion, and full thread lifecycle reclamation.
- [`audio_server`](servers/audio-server.md) — Endpoint `16`: System audio server & Intel HDA driver, zero `&mut` aliasing UB, reply anti-spoofing, time-bounded `SECURITY_ALERT` protection, honest hardware error propagation, and sound-optional fallback.

### Networking
- [ExoNet](networking/exonet.md) — Logical Stratum 1 (DPL 3) V5 network stack (`network_server`), NetGrant ABI, VirtIO-Net, e1000, and loopback fallback.

### Userspace & Desktop
- [Rust `std` Integration](userspace/std-integration.md) — Native `library/std` port for `target_os = "exo"` (`x86_64-unknown-exo.json`).
- [Wayland Integration](userspace/wayland-integration.md) — Pure-Rust `wayland-rs` stack, `AF_UNIX`, `SCM_RIGHTS`, and `wl_shm` over `memfd`.
- [Desktop & Shell](userspace/desktop-and-shell.md) — Stratum 2 `exo_compositor`, `exo-ui`, `fb_server`, `exosh`, and coreutils.
- [Crates & Servers](userspace/crates-and-servers.md) — Summary of logical Stratum 1 servers, Ring 3 runtimes, and shared libraries.

### Guides
- [Build & Run](guides/build-and-run.md) — WSL2/Linux prerequisites, `make` targets, `EXO_PROFILE` (`pure`/`compat`), QEMU flags, and `debugcon` logs.
- [Storage Drivers](guides/storage-drivers.md) — `virtio_blk`, `nvme`, `ahci`, `common_hal`, and rootfs image setup.
- [AI Workflow](guides/ai-workflow.md) — Multi-agent orchestration rules (`AGENTS.md`, `tools/agents/`), quality gates, and verification scripts.

---

## Quick Facts

| Property | Value |
| :--- | :--- |
| **Claims Matrix** | [`../CLAIMS.md`](../CLAIMS.md) (bare-metal / QEMU-KVM / TLA+ / unimplemented) |
| **Security Policy** | [`../SECURITY.md`](../SECURITY.md) & [`../docs/SECURITY_MODEL.md`](../docs/SECURITY_MODEL.md) |
| **Version** | `v0.2.0 "Strata"` (unified across all 6 workspaces and `bootloader/grub.cfg`) |
| **Primary Target** | `x86_64-unknown-none` (Ring 0 / logical Stratum 1 `#![no_std]`), `x86_64-unknown-exo` (Ring 3 Rust `std`) |
| **Profiles** | `EXO_PROFILE=pure` (default, no libc/musl, enables `strict_exec_signatures`) or `EXO_PROFILE=compat` (separate, confined) |
| **TLA+ Models** | `12` core specification modules (`565,076,967` Monte Carlo states, `0` violations — not a binary proof; `0` Coq files) |
| **Syscall Table Size** | `551` entries (`0..=550`, defined in `libs/exo-abi/src/numbers.rs`) |
| **SBOM** | Deterministic CycloneDX 1.5 JSON + `SHA256SUMS` via `make sbom` |
| **License** | `GPL-3.0` |
| **Legacy Archive** | [`../docs/archive/`](../docs/archive/) (historical French specs, roadmaps, screenshots); TLA+ specs remain in [`../docs/Exo-OS-TLA+/`](../docs/Exo-OS-TLA+/) |
