# `device_server` — Stratum 1 GI-03 Device Control Plane (Endpoint `6`)

> **Source of truth:** `servers/device_server/src/{lib,main,protocol,registry,claim_validator,iommu_service,hotplug,power}.rs`, `kernel/src/syscall/table/drivers.rs`, `kernel/src/drivers/{mod,device_claims,pci_topology,device_server_ipc}.rs`, and `kernel/src/security/ipc_policy.rs`.

`device_server` (`exo-device-server`, `#![no_std]`, zero heap allocation) runs in hardware Ring 3 (DPL 3, logical Stratum 1, `critical: true`, ExoPhoenix Wave R1) on canonical endpoint `6` (`SERVER_ENDPOINT_ID = 6`) and provides the userspace GI-03 control plane for logical Stratum 1 hardware drivers:

1. **PCI Device Registry & Bridge Topology** (`registry.rs`): 128-slot `PciRegistry` (`MAX_PCI_DEVICES = 128`) validating BAR bounds (`phys_base != 0`, `size != 0`, overflow check), rejecting cross-BDF physical MMIO overlap (`EBUSY`), preventing self-loop parent topology (`parent_bdf_raw == bdf_raw`), blocking live BAR mutation on actively claimed devices (`EBUSY`), and pre-validating before issuing `SYS_PCI_SET_TOPOLOGY`.
2. **Aligned Claim Validation & Ring 0 Issuance** (`claim_validator.rs`, `kernel/src/syscall/table/drivers.rs`): enforces the exact 6-class hardware driver allowlist (`SVC_VIRTIO_DRIVER`, `SVC_NETWORK_SERVER`, `SVC_FB_SERVER`, `SVC_AUDIO_SERVER`, `SVC_USB_SERVER`, `SVC_PS2_DRIVER`) in **both** `device_server` and Ring 0 `sys_pci_claim`, rejecting infrastructure services (`InitServer`, `IpcBroker`, `DeviceServer`, `SchedulerServer`, `ExoShield`), Stratum 2 / Ring 3 peers (`Exosh`, `ExoCompositor`, `Unknown`), and confined targets (`EXO_RESTRICT_SANDBOX_FULL | EXO_RESTRICT_NO_RING1_CRITICAL_IPC`).
3. **Safe Multi-Device Driver Release & Dead-Driver Reclamation** (`lib.rs`, `registry.rs`): verifies protected PID guards (`pid <= 2`, `self_pid`, `SVC_INIT_SERVER`, `SVC_IPC_BROKER`, `SVC_DEVICE_SERVER`, `SVC_EXO_SHIELD`), strict signal allowlist (`SIGTERM = 15`, `SIGKILL = 9`), and active device ownership **before** issuing `SYS_KILL`; releases **all** PCI functions owned by the driver; tolerates `ESRCH` when a driver already exited so its devices and IOMMU ledger slot are never permanently leaked.
4. **IOMMU Ledger, Supervisor Hotplug Queue, and Capped Power Backoff** (`iommu_service.rs`, `hotplug.rs`, `power.rs`): 64-slot reference-counted `IommuLedger` (`device_count` per driver PID, global fault counter, `ENOSPC` instead of silent drop), 64-slot wraparound-safe `HotplugQueue` (`dropped_events` counter, supervisor-only destructive `EVENT_POLL`), and 64-slot `PowerPolicyTable` (capped exponential backoff `100 ms ..= 60_000 ms`, reset to `0` on `Active`, strict `ENOSPC` when all slots hold live drivers with stale `RestartPending` tombstone reclamation).
5. **Zero-Trust Confinement, Stale-Payload Scrubbing, and Lossless Queries** (`protocol.rs`, `lib.rs`): zeroes `DeviceRequest` before every `SYS_IPC_RECV`, slices strictly to kernel-reported `payload_len`, sends replies with bit-1-safe `ipc_send_timeout_flags(12)` (`12 ms`), exits with code `1` on fatal endpoint registration failure, and replaces lossy XOR query fields with 5 explicit lossless query modes (`0..=4`) plus `DEVICE_MSG_STATS (8)`.

---

## 1. Module Architecture

| File | Responsibility |
| :--- | :--- |
| `servers/device_server/src/lib.rs` | Public `#![no_std]` library crate exposing `DeviceOps` trait, `KernelDeviceOps`, `DeviceService`, `DispatchContext`, `DeviceStatsSnapshot`, `dispatch_request_with()`, and `dispatch_request()` (imported directly by `tests/ring1-unit`). |
| `servers/device_server/src/main.rs` | `#![no_std] #![no_main]` entry point (`_start`), endpoint `6` registration (exits with status `1` on failure so `init_server` respawns it), cached runtime PID, and main IPC dispatch loop. |
| `servers/device_server/src/protocol.rs` | Canonical wire opcodes (`0..=8`), flag masks, lossless query mode IDs (`0..=4`), 200-byte `DeviceRequest`, 64-byte `DeviceReply`, stale-payload-safe `recv_request()`, bit-1-safe bounded `send_reply()`, and overflow-checked little-endian payload readers. |
| `servers/device_server/src/registry.rs` | Fixed 128-slot `PciRegistry` (`DeviceRegistration`, `DeviceSnapshot`), `can_register_device()` pre-validation, physical BAR overlap checks, owned-device immutability, and multi-device `release_all_for_owner()`. |
| `servers/device_server/src/claim_validator.rs` | `DEVICE_CLAIM_ALLOWED_CLASSES` (6 hardware driver classes), `ClaimValidationInput`, `validate_claim_with()`, and `validate_claim()`. |
| `servers/device_server/src/iommu_service.rs` | Fixed 64-slot `IommuLedger` tracking `domain_hint`, `device_count`, `fault_count`, `last_fault_code`, `last_fault_value0/1`, and aggregate `total_faults`. |
| `servers/device_server/src/hotplug.rs` | Fixed 64-slot wraparound-safe `HotplugQueue` with `dropped_events` accounting and FIFO event delivery (`Registered`, `Claimed`, `Released`, `Faulted`, `PowerChanged`). |
| `servers/device_server/src/power.rs` | Fixed 64-slot `PowerPolicyTable` (`PowerState`: `Active`, `Suspended`, `Quiesced`, `RestartPending`), capped backoff (`100 ms ..= 60_000 ms`), backoff reset on `Active`, no slot-0 clobbering, and `reclaim_oldest_released()`. |

---

## 2. Ring 0 / Stratum 1 Boundary (Code Truth)

| Boundary | Exact Implementation in Code |
| :--- | :--- |
| **PCI Claims (`SYS_PCI_CLAIM`, syscall `540`)** | Ring 0 `kernel/src/syscall/table/drivers.rs::sys_pci_claim` enforces `is_pci_claim_authorized()`: hardware drivers (`VirtioDriver`, `NetworkServer`, `FbServer`, `AudioServer`, `UsbServer`, `Ps2Driver`) may self-claim (`owner_pid == caller_pid`); cross-PID delegation (`owner_pid != caller_pid`) is restricted to `InitServer` and `DeviceServer` targeting an authorized, unconfined hardware driver (`owner_pid > 2`). `kernel/src/drivers/device_claims.rs` enforces hardware BAR/MMIO allowlist, non-RAM check, and atomic TOCTOU lock. |
| **PCI Bridge Topology (`SYS_PCI_SET_TOPOLOGY`, syscall `546`)** | Ring 0 `sys_pci_set_topology` enforces `is_pci_topology_authorized()`: allowed for `InitServer`, `DeviceServer`, `ExoShield`, and all 6 hardware driver classes (fixing `audio_server` and `usb_server` calls via `DeviceHandle::claim_and_map()`), rejects confined callers (`EPERM`), and rejects self-loop parent links (`child == parent -> EINVAL`). |
| **Driver Self-Registration vs Control Plane** | Existing Stratum 1 drivers (`e1000_driver`, `virtio_net_driver`, `virtio_drivers`, `audio_server`, `usb_server`, `fb_server`) register their IPC endpoint first (acquiring their kernel-attested `ServiceClass`) and then invoke `SYS_PCI_FIND_DEVICE`, `SYS_PCI_CLAIM`, and `SYS_PCI_SET_TOPOLOGY` directly against Ring 0. `device_server` serves as the supervisor-driven GI-03 registry, delegated claim issuer, fault ledger, power policy tracker, and hotplug event hub. |
| **Kernel Diagnostic Event Queue (`kernel/src/drivers/device_server_ipc.rs`)** | Ring 0 IRQ routing/watchdog (`DriverStall`, `UnhandledIrq`, `IrqBlacklisted`) and the IOMMU fault worker (`IommuFaultKill`, `IommuLeak`) push notifications into the in-kernel lock-free ring `DEVICE_SERVER_EVENTS` (`256` slots). No syscall currently bridges `DEVICE_SERVER_EVENTS` directly into `device_server`'s userspace `HotplugQueue`; `device_server`'s queue is fed exclusively by Stratum 1 IPC operations (`REGISTER_DEVICE`, `CLAIM`, `RELEASE`, `FAULT`, `POWER_SET`). |

---

## 3. IPC Wire Protocol

Requests arrive inside the canonical 200-byte `DeviceRequest` (`[sender_pid: u32 LE, msg_type: u32 LE, payload: [u8; 192]]`) and are sliced strictly to the kernel-reported `payload_len`. Every reply uses the fixed 64-byte `DeviceReply` (`[status: i64, handle: u64, value0: u64, value1: u64, flags: u32, _pad: [u8; 28]]`).

| Opcode | Name | Request Payload Layout | Authorization & Reply (`status == 0`) |
| :---: | :--- | :--- | :--- |
| `0` | `DEVICE_MSG_HEARTBEAT` | Empty | Rejects `sender_pid == 0` (`EACCES`) and `SANDBOX_FULL` (`EPERM`). Reply: `handle = server_pid`, `value0 = 6`, `value1 = registered \| (claimed << 32)`, `flags = active_iommu_domains`. |
| `1` | `DEVICE_MSG_REGISTER_DEVICE` | `[0..8]` `phys_base`, `[8..16]` `size`, `[16..20]` `bdf_raw`, `[20..24]` `parent_bdf_raw`, `[24..28]` `vendor_device`, `[28..32]` `class_code`, `[32..36]` `flags` (`bit 0 = SET_TOPOLOGY`) | `init_server` (`PID 1`) only. Pre-validates BAR bounds, non-overlap, valid flags, non-self topology, owned immutability, and table capacity before invoking `SYS_PCI_SET_TOPOLOGY`. Reply: `handle = bdf_raw`, `value0 = phys_base`, `value1 = size`, `flags`. |
| `2` | `DEVICE_MSG_CLAIM` | `[0..8]` `phys_base`, `[8..16]` `size`, `[16..20]` `owner_pid`, `[20..24]` `bdf_raw`, `[24..28]` `flags` (`bit 0 = HAS_BDF`, required) | `init_server` (`PID 1`) only. Validates target class (6 hardware driver classes), target confinement, registry match, and `IommuLedger`/`PowerPolicyTable` capacity before calling `SYS_PCI_CLAIM`. Reply: `handle = bdf_raw`, `value0 = owner_pid`, `value1 = phys_base`, `flags`. |
| `3` | `DEVICE_MSG_RELEASE` | `[0..4]` `driver_pid`, `[4..8]` `signal` (`0 -> 15`, only `SIGTERM = 15` or `SIGKILL = 9`) | Supervisors (`PID 1` or `SVC_EXO_SHIELD`). Protects infrastructure PIDs and verifies device ownership **before** calling `SYS_KILL`. Tolerates `ESRCH` for already-dead drivers. Releases all devices owned by `driver_pid`, unbinds IOMMU, records `RestartPending`. Reply: `handle = first_bdf`, `value0 = driver_pid`, `value1 = signal`, `flags = (released_count << 16) \| (first_flags & 0xFFFF)`. |
| `4` | `DEVICE_MSG_FAULT` | `[0..4]` `driver_pid`, `[4..8]` `fault_code`, `[8..16]` `value0`, `[16..24]` `value1` | Supervisors (`PID 1` or `SVC_EXO_SHIELD`) or the owning `driver_pid` itself (checked before registry lookup). Increments IOMMU fault counters and pushes `Faulted` event. Reply: `handle = driver_pid`, `value0`, `value1`, `flags = fault_code`. |
| `5` | `DEVICE_MSG_EVENT_POLL` | Empty | Supervisors (`PID 1` or `SVC_EXO_SHIELD`) only. Pops oldest event from `HotplugQueue` (`EAGAIN` when empty). Reply: `handle = bdf_raw`, `value0 = pid`, `value1 = value`, `flags = event_kind`. |
| `6` | `DEVICE_MSG_POWER_SET` | `[0..4]` `driver_pid`, `[4..8]` `state` (`0..=3`), `[8..16]` `value` | Supervisors (`PID 1` or `SVC_EXO_SHIELD`) only. Rejects protected PIDs (`EPERM`) and unknown/unowned PIDs (`ENOENT`). Updates capped backoff (resetting on `Active`) and emits `PowerChanged`. Reply: `handle = driver_pid`, `value0 = state`, `value1 = restart_backoff_ms`, `flags = last_signal`. |
| `7` | `DEVICE_MSG_QUERY` | `[0..4]` `selector`, `[4..8]` `mode` (`0..=4`) | Allowed for supervisors and IPC-policy-authorized Stratum 1 driver/hardware peers (`EPERM` for `Unknown`, `Exosh`, `ExoCompositor`). Lossless modes: `0` Registry core (`bdf \| (parent << 32)`, `phys_base`, `size`, `owner_pid`), `1` IOMMU (`domain_hint \| (device_count << 32)`, `val0`, `val1`, `(fault_count << 16) \| (last_code & 0xFFFF)`), `2` Power policy, `3` Aggregate stats, `4` PCI metadata (`vendor_device \| (class_code << 32)`, `size`, `flags`). Unknown mode -> `EINVAL`. |
| `8` | `DEVICE_MSG_STATS` | Empty | Supervisors (`PID 1` or `SVC_EXO_SHIELD`) only. Reply: `handle = registered \| (claimed << 32)`, `value0 = active_domains \| (total_faults << 32)`, `value1 = queued_events \| (dropped_events << 32)`, `flags = denied_requests`. |

---

## 4. Security & Correctness Invariants

1. **Zero Stale Payload Bleed**: `protocol::recv_request()` resets `*request = DeviceRequest::zeroed()` before every `SYS_IPC_RECV`, rejects frames shorter than `IPC_HEADER_SIZE`, and slices `&request.payload[..payload_len]`.
2. **Non-Deadlocking Replies**: `protocol::send_reply()` uses `exo_syscall_abi::ipc_send_timeout_flags(12)` (`12 ms`, bit 1 clear), preventing a stalled peer from hanging `device_server` while preserving `DeviceReply.status`.
3. **No Blind `SYS_KILL` or Side-Effect Desync**: `handle_release_with()` validates protected PIDs, signal allowlist, and ownership before calling `SYS_KILL`; `handle_register_device_with()` and `handle_claim_with()` pre-validate all local invariants and table capacity before invoking Ring 0 `SYS_PCI_SET_TOPOLOGY` / `SYS_PCI_CLAIM`.
4. **Zero-Trust Confinement**: `dispatch_request_with()` enforces `sender_pid != 0` (`EACCES`), `EXO_RESTRICT_SANDBOX_FULL` on all opcodes (`EPERM`), and `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` on all non-heartbeat opcodes (`EPERM`).
5. **Ring 0 / Stratum 1 Alignment**: `kernel/src/syscall/table/drivers.rs` and `servers/device_server/src/claim_validator.rs` enforce the exact same 6 hardware driver classes, Zero-Trust restriction flags, and non-self topology rule.

---

## 5. Verification

All commands run in WSL from the repository root:

```bash
# Host unit tests (real exo-device-server crate with deterministic DeviceOps mock)
cargo test -p exo-ring1-unit

# Kernel GI-03 alignment unit tests
cargo test -p exo-os-kernel --lib gi03_alignment_tests --target x86_64-unknown-linux-gnu -Z panic-abort-tests

# Bare-metal Stratum 1 target compilation check
cargo check -p exo-device-server --target x86_64-exo-userspace.json --offline \
  -Z json-target-spec -Z build-std=core,alloc,compiler_builtins \
  -Z build-std-features=compiler-builtins-mem

# SAFETY contract audit & Semgrep rules
python3 tools/scan_unsafe_contracts.py --dir servers --list | grep -i device_server
semgrep --config tools/semgrep-rules/exoos.yaml --error --no-git-ignore servers/device_server kernel/src/syscall/table/drivers.rs
```
