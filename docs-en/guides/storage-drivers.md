# Storage Drivers & Partition Parsing

Exo-OS provides three real, `#![no_std]` block drivers exposing a uniform **4096-byte ExoFS block** interface (`read_block` / `write_block` / `flush` / `block_size` / `total_blocks`), a shared userspace HAL/IPC crate, and a zero-dependency GPT/MBR partition parser shared between the kernel and bootloaders.

---

## Crates & Daemon Endpoints

| Crate | Path | Binary / Service | IPC Endpoint | Spec / Backend | Unit Tests |
| :--- | :--- | :--- | :---: | :--- | :---: |
| `exo-storage-common-hal` | `drivers/storage/common_hal` | *(library)* | — | Userspace HAL (`ExoUserspaceStorageHal`), `BlockDeviceOps`, `run_block_server` | 0 |
| `exo-virtio-blk` | `drivers/storage/virtio_blk` | `virtio_blk_driver` | `32` | Legacy VirtIO-blk PCI (`virtio-drivers` `0.7.2`) | 6 |
| `exo-nvme` | `drivers/storage/nvme` | `nvme_driver` | `31` | NVM Express 1.4 | 29 |
| `exo-ahci` | `drivers/storage/ahci` | `ahci_driver` | `30` | Serial ATA AHCI 1.3.1 | 18 |
| `exo-partition` | `libs/exo-partition` | *(library)* | — | Pure-Rust GPT/MBR parser (`no_std`, optional `alloc`) | 17 |

> **Doc-vs-code corrections vs `docs/archive/DRIVERS-STOCKAGE.md`:**
> - `exo-storage-common-hal` (`drivers/storage/common_hal`) is omitted in the French doc; it is the shared Ring 3 HAL and IPC loop used by all three storage daemons.
> - `exo-partition` lives at `libs/exo-partition/`, **not** `drivers/storage/partition/`.
> - `drivers/pci_cfg.rs` (cited as the PCI selection point) does not exist at that path; the userspace storage daemons discover controllers directly via `SYS_PCI_FIND_DEVICE`.
> - In `virtio_blk_driver`, `_start` only queries legacy PCI ID `0x1AF4:0x1001` (with `0xC000` I/O port fallback), not modern `0x1042` despite the inline comment.

---

## Common Userspace Architecture (`exo-storage-common-hal`)

All three storage drivers are generic over a HAL trait so they can be unit-tested against in-memory mock controllers and wired to real hardware in Ring 3.

### `ExoUserspaceStorageHal` (`drivers/storage/common_hal/src/lib.rs`)

`ExoUserspaceStorageHal::claim_and_map_pci(bar_phys, bar_size, bdf)` enforces the TLA+ hardware ownership sequence:
1. Fetches the caller PID (`SYS_GETPID`).
2. Atomically claims the BDF/MMIO range (`SYS_PCI_CLAIM`, TLA+ S19/S20).
3. Maps the BAR into user virtual memory (`SYS_MMIO_MAP`).
4. Enables PCI Bus Mastering (`SYS_PCI_BUS_MASTER`).
5. Registers PCI topology before any IRQ setup (`SYS_PCI_SET_TOPOLOGY`, TLA+ S24).

DMA buffers are allocated contiguously via `SYS_DMA_ALLOC` / `SYS_DMA_FREE` (TLA+ S39/S40) and fail closed (returning `None`) rather than fabricating fake physical addresses. Bounds-checked volatile helpers provide `mmio_read32/64` and `mmio_write32/64`.

### `BlockDeviceOps` & IPC Server (`drivers/storage/common_hal/src/block_ipc.rs`)

Each driver implements `BlockDeviceOps` (`read_block`, `write_block`, `flush`, `total_blocks`, `block_size`). `run_block_server(endpoint_id, service_name, dev)`:
- Registers the service via `SYS_IPC_REGISTER` and blocks on `SYS_IPC_RECV`.
- Handles `BLOCK_OP_GET_INFO`, `BLOCK_OP_READ`, `BLOCK_OP_WRITE`, and `BLOCK_OP_FLUSH` using a 4096-byte scratch buffer (`BLOCK_DEFAULT_SIZE`).
- Validates caller transfer addresses against `USER_SPACE_MAX` (`0x0000_8000_0000_0000`) before copying (returns `EFAULT` on invalid pointers).
- Guarantees synchronous `dev.flush()` completion before replying to `BLOCK_OP_FLUSH` (TLA+ S31).

If no matching PCI hardware is found or initialization fails, each daemon (`nvme_driver`, `ahci_driver`, `virtio_blk_driver`) enters a `passive_loop()` that registers its endpoint and replies `ENODEV` to requests.

---

## Per-Driver Details

### VirtIO-blk (`exo-virtio-blk`)
- Wraps `virtio_drivers::device::blk::VirtIOBlk` (`0.7.2`) over `LegacyPciTransport`.
- Kernel/in-driver callback injection uses `hal::ExoHalOps { dma_alloc, dma_dealloc, mmio_phys_to_virt }` (installed by `kernel/src/fs/exofs_hal/virtio_adapter.rs`), with a 128-slot bounce table in `drivers/storage/virtio_blk/src/hal.rs`.
- Rejects read-only devices (`ExoVirtioBlkError::ReadOnly`), non-4096-byte buffers, and out-of-bounds block IDs.
- Converts 4096-byte ExoFS block IDs to 512-byte sectors (`SECTORS_PER_EXOFS_BLOCK = 8`).

### NVMe (`exo-nvme`)
- Pure-Rust NVM Express 1.4 driver split into `regs.rs`, `cmd.rs`, `queue.rs`, `lib.rs`, `main.rs`, and `tests.rs`.
- Daemon matches PCI **class `0x01` (Mass Storage), subclass `0x08` (NVM)** and claims **BAR0**.
- Synchronous one-command-at-a-time I/O over admin + I/O queue ID `1`; queue depth capped to `min(CAP.MQES + 1, 64)`.
- 1-page bounce buffer per transfer (single PRP, never builds a multi-page PRP list).
- Bounded hardware polls (`SPIN_LIMIT = 50_000_000`) checking `CSTS.CFS` (fatal) and `CSTS.RDY`, plus CQ phase tag and CID matching.
- Drops safely by clearing `CC.EN` before deallocating `asq`, `acq`, `iosq`, `iocq`, and `data`.

### AHCI / SATA (`exo-ahci`)
- Pure-Rust AHCI 1.3.1 driver split into `regs.rs`, `structures.rs`, `lib.rs`, `main.rs`, and `tests.rs`.
- Daemon matches PCI **class `0x01` (Mass Storage), subclass `0x06` (SATA)** and prefers **BAR5 (ABAR)**, falling back to BAR0 if BAR5 is unset.
- Enables `GHC.AE`, scans implemented ports (`HBA_PI`) for a ready SATA signature (`SIG_SATA`), rebases `CLB`/`FB`, and issues `IDENTIFY DEVICE` to read LBA48 capacity and logical sector size (supports 512 or 4096 bytes).
- Synchronous single-slot I/O with a single PRDT entry (≤ 4 MiB, 4 KiB used for ExoFS blocks) and zero PRDT entries for `FLUSH`.
- Bounded waits on `CR`/`FR` command-engine stop/start, `TFD.BSY`, and `CI`; checks `IS.TFES` for Task File errors.

---

## GPT / MBR Partition Parsing (`libs/exo-partition`)

`exo-partition` is a zero-dependency `#![no_std]` crate shared by the kernel and both bootloaders:

| Module | Purpose |
| :--- | :--- |
| `guid.rs` | Mixed-endian on-disk GUID parsing/formatting and ExoFS/ESP type-GUID constants |
| `crc32.rs` | IEEE CRC-32 (`0xEDB88320`) for GPT header and entry-array validation |
| `gpt.rs` | `GptHeader::parse` (`EFI PART` signature + header CRC), `validate_table_crc`, `GptPartitionEntry` |
| `mbr.rs` | `Mbr::parse` (signature `0xAA55`, 4 entries) and protective GPT MBR (`0xEE`) detection |
| `lib.rs` | `BlockReader` trait, `scan()` (primary GPT → backup GPT fallback → legacy MBR), `MAX_GPT_ENTRIES = 256` OOM guard |

### Feature `alloc`

- **With `alloc` (default):** Full `scan()`, `BlockReader`, and `PartitionTable` — used by the kernel (`kernel/src/fs/exofs/storage/partition_scan.rs`) and UEFI bootloader (`exo-boot/src/disk/gpt.rs`).
- **Without `alloc` (`--no-default-features`):** Allocation-free primitives (`crc32`, `guid`, `gpt`, `mbr`) — used by the heapless BIOS bootloader path (`exo-boot/src/bios/disk.rs`, `scan_partition_table_bios`).

### Kernel Integration

During `exofs_init`, `kernel/src/fs/exofs/storage/partition_scan.rs` runs `exo_partition::scan` on the global `BlockDevice` (`kernel/src/fs/exofs/recovery/boot_recovery.rs`). If a valid GPT contains an **ExoFS ROOT** partition, the disk is wrapped in a `PartitionOffsetDevice` that shifts all LBA I/O to the partition start and caps capacity. Raw images (no partition table), legacy MBR disks, GPT disks without ROOT, or corrupted headers fall back cleanly to LBA 0. A ROOT partition that extends past the end of the disk makes the mount fail with `InvalidSize`, and the disk is unregistered.

The kernel links only `exo-virtio-blk`. For the root volume it has its own small NVMe, SATA and IDE adapters in `kernel/src/fs/exofs_hal/`; it does not use the Ring 3 crates `exo-nvme` and `exo-ahci`. See [ExoFS](../kernel/exofs.md#mount-sequence-exofslifecyclers).

---

## Running Storage Tests (WSL)

Note that `make test-drivers` only runs `exo-virtio-blk` among the storage crates. Run all storage and partition unit tests explicitly in WSL:

```bash
cargo test --locked --manifest-path drivers/storage/virtio_blk/Cargo.toml
cargo test --locked --manifest-path drivers/storage/nvme/Cargo.toml
cargo test --locked --manifest-path drivers/storage/ahci/Cargo.toml
cargo test --locked --manifest-path libs/exo-partition/Cargo.toml
cargo check --locked --manifest-path libs/exo-partition/Cargo.toml --no-default-features
```
