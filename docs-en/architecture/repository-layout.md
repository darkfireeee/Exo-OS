# Repository Layout

Exo-OS uses **six separate lockfile-pinned Cargo workspaces** (root `Cargo.toml`, `exo-boot/`, `libs/`, `libs/wayland-rs/`, `userspace/`, and `tests/exo-compliance/`), plus the forked Rust standard library in `library/std/`.

> [!NOTE]
> The workspace members listed below are verified directly from root [`Cargo.toml`](../../Cargo.toml) and [`libs/Cargo.toml`](../../libs/Cargo.toml). Older specs in `docs/archive/recast/` (such as `ExoOS_Architecture_v7.md` and `ExoOS_Arborescence_V4`) list outdated crate names (`exo-ipc`, `ipc_broker`, `virtio-block`) that do not exist in the current repository.

---

## Top-Level Directories

| Path | Purpose |
| :--- | :--- |
| `bootloader/` | GRUB 2 and Multiboot2 configuration for ISO boot. |
| `exo-boot/` | UEFI bootloader standalone workspace (`exo-boot/Cargo.toml` + `Cargo.lock`). |
| `loader/` | Early loader crate (in root workspace). |
| `kernel/` | Ring 0 `#![no_std]` hybrid Rust kernel (`exo-os-kernel`). |
| `drivers/` | Universal driver framework crate (`exo-os-drivers`) and logical Stratum 1 (DPL 3) hardware drivers. |
| `servers/` | Logical Stratum 1 (DPL 3) supervised system servers, Stratum 2 compositor, `exosh`, and `syscall_abi`. |
| `libs/` | Separate Cargo workspace for ABI, wire protocols, logical Stratum 1 / Ring 3 runtimes, UI, and `wayland-rs/`. |
| `library/std/` | Native port of `rust-lang/rust`'s `library/std` for `target_os = "exo"` (built via `-Z build-std`). |
| `userspace/` | Userspace workspace containing `apps/` (including `exo-coreutils`) and `p3-probe`. |
| `tests/` | `ring1-unit` (in root workspace) and `exo-compliance` (standalone workspace). |
| `tools/` | `exofs_mkroot`, `kernel_signer`, `generate_sbom.py`, semgrep rules, AI agent orchestrator (`tools/agents/`), and audit scripts (`check_*.py`, `audit_constants.py`, `scan_unsafe_contracts.py`). |
| `verification/` | Verification artifacts and helper configs. |
| `targets/` | Additional target JSON specs (e.g., `targets/x86_64-unknown-exo-pie.json`). |
| `docs/` | 4 canonical showcase guides (`ARCHITECTURE.md`, `SECURITY_MODEL.md`, `EXOPHOENIX_BENCHMARK.md`, `HARDWARE_COMPATIBILITY.md`), TLA+ models (`Exo-OS-TLA+/`), `EQUIPE-IA.md`, and `docs/archive/` for legacy French docs. |
| `docs-en/` | Deep code-verified English per-subsystem technical documentation. |

Key root target specs: `x86_64-unknown-none.json`, `x86_64-exo-userspace.json`, `x86_64-exo-loader.json`, `x86_64-unknown-exo.json`, and `x86_64-exo-os.json`.

---

## Root Workspace (`Cargo.toml`)

`default-members = ["kernel"]`. Excluded paths: `libs`, `libs/wayland-rs`, `library`, `library/std`, `tests/exo-compliance`.

### Kernel & Loader
- `kernel`
- `loader`

### Drivers (`drivers/`)
- `drivers` (`exo-os-drivers` — shared driver framework traits & helpers)
- `drivers/audio`
- `drivers/display/vga`
- `drivers/gpu/virtio_gpu`
- `drivers/input/ps2`
- `drivers/input/usb_hid`
- `drivers/network/common`
- `drivers/network/e1000`
- `drivers/network/loopback`
- `drivers/network/virtio_net`
- `drivers/storage/ahci`
- `drivers/storage/common_hal`
- `drivers/storage/nvme`
- `drivers/storage/virtio_blk`
- `drivers/tty`

### Servers (`servers/`)
- `servers/audio_server`
- `servers/crypto_server`
- `servers/device_server`
- `servers/exo_compositor`
- `servers/exo_shield`
- `servers/exosh`
- `servers/ext_server`
- `servers/fat_server`
- `servers/fb_server`
- `servers/init_server`
- `servers/input_server`
- `servers/ipc_router`
- `servers/memory_server`
- `servers/net_policy_server`
- `servers/network_server`
- `servers/scheduler_server`
- `servers/syscall_abi` (compatibility facade re-exporting `exo-abi`, `exo-wire`, `exo-srv-rt`)
- `servers/tty_server`
- `servers/usb_server`
- `servers/vfs_server`
- `servers/virtio_drivers`

### Tests & Build Tools
- `tests/ring1-unit`
- `tools/exofs_mkroot`
- `tools/kernel_signer`
- `tools/net_pacts`
- `tools/tls_roots`

### Notable Cryptography & Profile Notes in Root `Cargo.toml`
- `blake3` is configured with `features = ["pure", "no_avx2", "no_avx512"]` because the kernel runs with `CR4.OSXSAVE = 0` (AVX/YMM disabled, SSE enabled).
- `chacha20poly1305` is reserved for Ring 3 userspace servers; `x86_64-unknown-none` uses stream-only `chacha20`.
- `hashbrown` is pinned to `0.13` to avoid `rustc-std-workspace-alloc` conflicts with `-Z build-std`.
- Interactive graphics/compositor/input packages (`exo-ui`, `exo-compositor`, `exo-fb-server`, `exo-virtio-gpu`, `exo-virtio-drivers`, `exo-input-server`, `exo-ps2-input`) are compiled at `opt-level = 3` with `debug-assertions = false` and `overflow-checks = false` even in the `dev` profile.
- `libc` is patched globally via `[patch.crates-io]` to `libs/vendors/libc`, and `smoltcp` 0.14 to `libs/vendors/smoltcp` (what was changed: its `EXO-OS.md`).

---

## `libs/` Workspace (`libs/Cargo.toml`)

Excluded from `libs/Cargo.toml`: `musl-exo` (C project), `vendors`, `wayland-rs`.

| Group | Crates |
| :--- | :--- |
| **Leaf ABI, Wire & Stratum 1 Runtime** | `exo-abi`, `exo-wire`, `exo-srv-rt` |
| **Fonts, UI & Formats** | `exo-font`, `exo-ui`, `exo-verity`, `exo-shell`, `exo-wifi`, `exo-partition`, `exo-fscrypt`, `exo-fs-formats`, `exo-fat` |
| **Shared Kernel-Space Libraries** | `exo_types`, `exo_allocator`, `exo_text`, `exo-observability`, `exo-service-catalog` |
| **ExoPhoenix SSR** | `exo-phoenix-ssr` |
| **Network policy & TLS 1.3** | `exo-netpolicy`, `exo-nts`, `exo-tls`, `exo-tls-provider`, `exo-tls-client` |
| **Held-lock accounting** | `exo-spin` (kernel `spin` replacement) |
| **Ring 3 Userspace Runtime** | `exo-alloc`, `exo-syscall`, `exo-rt`, `exo-libc`, `generic-rt`, `exo-pkg` |

Non-workspace directories present under `libs/`:
- `libs/musl-exo/` — C library project
- `libs/vendors/` — vendored crates (`libc` and `smoltcp`, both patch targets)
- `libs/wayland-rs/` — pure-Rust Wayland ecosystem crates

---

## `kernel/src/` Layout

```text
kernel/src/
├── lib.rs              # Module root & public re-exports
├── main.rs             # _start -> kernel_main
├── boot_seq.rs         # Layered kernel_init(), panic_handler, alloc_error_handler
├── userspace_boot.rs   # Handoff to init_server (PID 1)
├── arch/               # x86_64 BSP/AP boot, GDT/IDT, APIC/IOAPIC, IRQ routing, TSS, SMP, time
├── drivers/            # GI-03 Ring 0 driver infra: IOMMU, DMA, PCI cfg/link/topology, device_claims, MSI
├── exophoenix/         # Dual-kernel Stage0, SSR, forge
├── fs/                 # ExoFS, block cache, ELF64 loader, VFS compat
├── ipc/                # SpscRing, endpoints, SHM, mailboxes
├── memory/             # EmergencyPool, physical, virtual, heap (SLUB/hybrid), CoW, DMA/IOMMU tables
├── process/            # PCB, lifecycle (fork/exec/exit), signals, cgroup
├── scheduler/          # TCB, context switch, runqueues, policies, SMP
├── security/           # ExoSeal, ExoCage, Zero-Trust, CapTokens, crypto/RNG, integrity monitor
└── syscall/            # Dispatch table (0..=551), fs_bridge, net_bridge, ipc_bridge
```

---

## Key Audit & Verification Tools (`tools/`)

- `tools/audit_constants.py` — Audits shared constants across layers.
- `tools/check_abi_sync.py` — Checks ABI synchronization between Ring 0, logical Stratum 1, and Ring 3.
- `tools/check_arch_asm_border.py` — Enforces architecture/assembly boundaries.
- `tools/check_crate_dag.py` — Verifies crate dependency DAG.
- `tools/check_ipc_policy_mirror.py` — Verifies `ServiceClass` mirror consistency (`122` routes).
- `tools/check_module_hygiene.py` — Checks module size and structure hygiene.
- `tools/check_phoenix_strata.py` — Validates ExoPhoenix Strata invariants.
- `tools/check_service_order.py` — Verifies logical Stratum 1 DAG startup order.
- `tools/generate_sbom.py` — Generates deterministic CycloneDX 1.5 SBOM + `SHA256SUMS` across all 6 workspaces (`make sbom`).
- `tools/scan_unsafe_contracts.py` — Enforces `// SAFETY:` comments before `unsafe` blocks.
- `tools/semgrep-rules/` — Custom Semgrep rules (e.g., `exoos.yaml`).
