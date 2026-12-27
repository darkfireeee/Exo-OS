# Driver Framework

Exo-OS implements the **GI-03 Driver Framework** with a strict split between Ring 0 resource arbitration (IOMMU, DMA, PCI claims, IRQ routing) and isolated logical Stratum 1 (hardware DPL 3) hardware driver processes.

---

## Architecture Boundary

| Layer | Location | Responsibility |
| :--- | :--- | :--- |
| **Layer 0 (IOMMU HW)** | `kernel/src/memory/dma/iommu/` | VT-d hardware registers (there is no AMD-Vi driver: on an AMD machine no device is confined), root/context tables, I/O page tables, and domain table storage. |
| **Ring 0 GI-03** | `kernel/src/drivers/` | PID ↔ `IommuDomainId` ownership leases (`iommu/pid_domain_registry.rs`), lock-free fault queue (`iommu/fault_queue.rs`), `dma`, `device_claims`, in-kernel diagnostic queue `device_server_ipc` (`DEVICE_SERVER_EVENTS`), `pci_cfg`, `pci_link`, `pci_topology`, and MSI lease tracking (`MAX_MSI_HANDLES = 256`). |
| **Stratum 1 Control Plane** | `servers/device_server/` | GI-03 PCI registry, delegated claim validator (aligned with Ring 0 6-class hardware driver allowlist), multi-device release/reclamation, IOMMU fault ledger, hotplug queue, and power policy table (endpoint `6`; see [device_server](../servers/device-server.md)). |
| **Ring 0 IRQ Routing** | `kernel/src/arch/x86_64/irq/` | `pic`, `routing`, `types`, and `watchdog` implementing the v10 IRQ state machine. |
| **Driver Trait Library** | `drivers/src/lib.rs` (`exo-os-drivers`) | Pure `#![no_std]` universal traits (`ExoDriver`, `BlockDevice`, `InputDevice`, `AudioDevice`, `NetDevice`) and safe MMIO/IRQ helpers (`MmioRegion`, `DeviceHandle`, `IrqHandle`). |
| **Stratum 1 Drivers (DPL 3)** | `drivers/*`, `servers/virtio_drivers/` | Concrete device drivers communicating over IPC and driver syscalls (`530..=549`). |

---

## Driver Syscalls (`530..=549`)

Verified against `libs/exo-abi/src/numbers.rs`:

| Syscall | Number | Purpose |
| :--- | :---: | :--- |
| `SYS_IRQ_REGISTER` | `530` | Register a handler endpoint for an IRQ line/vector (`Option<PciBdf>` optional for non-PCI IRQs). |
| `SYS_IRQ_ACK` | `531` | Acknowledge an IRQ delivery with `(irq, reg_id, 0, wave_gen, IrqAckResult)`. Must be called even for `NotMine`. |
| `SYS_MMIO_MAP` | `532` | Map claimed device MMIO physical memory into the driver's virtual address space. |
| `SYS_MMIO_UNMAP` | `533` | Unmap a previously mapped MMIO region. |
| `SYS_DMA_ALLOC` | `534` | Allocate DMA-safe memory backed by an IOMMU-mapped `IoVirtAddr`. |
| `SYS_DMA_FREE` | `535` | Free an allocated DMA region. |
| `SYS_DMA_SYNC` | `536` | Synchronize cache coherency for a DMA region. |
| `SYS_PCI_CFG_READ` | `537` | Read PCI configuration space (32-bit). |
| `SYS_PCI_CFG_WRITE` | `538` | Write PCI configuration space (32-bit). |
| `SYS_PCI_BUS_MASTER` | `539` | Enable or disable PCI Bus Mastering for the claimed device. |
| `SYS_PCI_CLAIM` | `540` | Atomically claim a PCI device / hardware region. Self-claims allowed for the 6 hardware driver classes (`VirtioDriver`, `NetworkServer`, `FbServer`, `AudioServer`, `UsbServer`, `Ps2Driver`); cross-PID delegation restricted to `InitServer` and `DeviceServer`, with Zero-Trust confinement checks. Stores `Option<PciBdf>` for polling driver teardown. |
| `SYS_DMA_MAP` | `541` | Map a buffer of the caller into its IOMMU domain, returning an `IoVirtAddr`. Only memory of the program itself (its own pages, not shared ones), of user mode, 64 MiB at most (the same bound holds for `SYS_DMA_ALLOC`). |
| `SYS_DMA_UNMAP` | `542` | Unmap an `IoVirtAddr` from an IOMMU domain (verified against the caller's owned domain for `pid != 0`). |
| `SYS_MSI_ALLOC` | `543` | Allocate MSI/MSI-X message handles. |
| `SYS_MSI_CONFIG` | `544` | Configure an allocated MSI vector. |
| `SYS_MSI_FREE` | `545` | Release an MSI lease handle. |
| `SYS_PCI_SET_TOPOLOGY` | `546` | Record PCI parent/child bridge topology (allowed for `InitServer`, `DeviceServer`, `ExoShield`, and all 6 hardware driver classes; rejects confined callers and `child == parent` self-loops) for link retraining on `do_exit()`. |
| `SYS_PCI_FIND_DEVICE` | `547` | Discover a PCI device by Vendor/Device/Class (trusted logical Stratum 1 classes, rejects confined callers). |
| `SYS_IOPORT_READ` | `548` | Read from an authorized x86 I/O port. |
| `SYS_IOPORT_WRITE` | `549` | Write to an authorized x86 I/O port. |

> [!NOTE]
> **Doc-vs-code note:** `docs/archive/recast/ExoOS_Driver_Framework_v10.md` documents driver syscalls `530..=546`. The actual codebase extends this block with `SYS_PCI_FIND_DEVICE (547)`, `SYS_IOPORT_READ (548)`, and `SYS_IOPORT_WRITE (549)`.

---

## IRQ Routing Invariants (`kernel/src/arch/x86_64/irq/`)

The Ring 0 IRQ subsystem enforces these v10 rules:

- **Source kinds (`IrqSourceKind`)**:
  - `IoApicLevel` — masks IOAPIC on dispatch, defers LAPIC EOI until the last handler ACKs (`pending_acks.store(n)`).
  - `IoApicEdge`, `Msi`, `MsiX` — sends LAPIC EOI immediately, tracks cumulative `pending_acks` via CAS loop bounded by `MAX_PENDING_ACKS`.
- **Always EOI on blacklisted IRQs**: If an IRQ has exceeded `MAX_OVERFLOWS`, `dispatch_irq()` still calls `lapic_send_eoi()` before returning so the LAPIC ISR bit cannot stay stuck.
- **No yielding in ISR context**: Contention in `dispatch_irq()` spins up to `SPIN_THRESHOLD` and drops the wave instead of calling `yield_current_thread()`.
- **No ghost, no stale ACK**: a `reg_id` is never used twice, and `wave_gen` names the interrupt that is acknowledged.
- **Where interrupts go**: `SYS_IRQ_REGISTER` takes a registered endpoint that the driver owns (such as `21`), or one of its private channels in the high half.
- **Re-registration hygiene**: When a restarted driver calls `SYS_IRQ_REGISTER` with `pending_acks == 0`, `overflow_count` and `handled_count` are reset and a blacklisted IOAPIC line can be unmasked.
- **What a device may touch**: with Intel VT-d, only the pages that its driver got from `SYS_DMA_ALLOC`, and only in the direction asked for (`DMA_TO_DEVICE`, `DMA_FROM_DEVICE`, `DMA_BOTH_WAYS`). A device that goes elsewhere is cut off and its driver is killed.
- **Reset first, DMA second**: claiming a device stops it. The driver resets it, and only then calls `SYS_PCI_BUS_MASTER` (`DeviceHandle::start_dma()`): the firmware may have left it at work on memory that it does not have any more.
- **Teardown**: On process exit, the kernel releases MMIO (`release_all_mmio_for_pid`), DMA (`release_all_dma_for_pid`), MSI leases (`release_all_msi_for_pid`), IRQs (`revoke_all_irq`), and the PID's IOMMU domain (`release_domain_for_pid`).

---

## `exo-os-drivers` Traits (`drivers/src/lib.rs`)

The shared driver crate provides `#![no_std]` traits for hardware drivers (with no floating-point or SIMD):

- **`ExoDriver`**: `supported_ids()`, `probe(&DeviceInfo) -> ProbeResult`, `attach(DeviceHandle)`, `handle_irq(u8) -> IrqResult`, `detach()`, plus default `suspend()` / `resume()`.
- **`BlockDevice`**: `read_blocks()`, `write_blocks()`, `block_count()`, `block_size()`, `flush()`.
- **`InputDevice`**: `poll_event() -> Option<InputEvent>`, `set_led(LedFlags)`.
- **`AudioDevice`**: `play_pcm(&[i16], rate, channels)`, `stop()`.
- **`NetDevice`**: `send(&[u8])`, `recv(&mut [u8]) -> Result<usize, NetError>`, `mac_addr() -> [u8; 6]`.

### Matching & Errors
- `DeviceMatch`: `Exact { vendor, device }`, `ClassSub { class, sub }`, or `Class { class }`.
- `DeviceClass`: `Storage`, `Network`, `Display`, `Input`, `Audio`, `Bridge`, `Serial`, `Other(u8)`.
- `DriverError`: `DeviceNotFound`, `ClaimFailed`, `MmioMapFailed`, `IrqRegisterFailed`, `DmaAllocFailed`, `BusMasterFailed`, `TopologyFailed`, `HardwareTimeout`, `InvalidConfiguration`, `IoError`.

---

## Concrete Driver Crates in Root Workspace

| Category | Workspace Crates |
| :--- | :--- |
| **Storage** | `drivers/storage/virtio_blk` (a library of the kernel, that has its own NVMe, SATA and IDE adapters) |
| **Network** | `drivers/network/common`, `drivers/network/loopback`, `drivers/network/e1000`, `drivers/network/virtio_net` |
| **Input** | `drivers/input/ps2`, `drivers/input/usb_hid` |
| **Display & GPU** | `drivers/gpu/virtio_gpu`, `servers/virtio_drivers` |
| **Audio & TTY** | `drivers/audio`, `drivers/tty` |
