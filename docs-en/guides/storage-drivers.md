# Storage Drivers & Partition Parsing

Disks are driven by the kernel: they hold the drivers, the last lines of the log before a fault, and what ExoPhoenix needs while the servers are down. The adapters are in `kernel/src/fs/exofs_hal/`; they all give **4096-byte blocks** through the `BlockDevice` trait (`read_blocks`, `write_blocks`, `flush`, `block_size`, `total_blocks`), up to 64 in one request.

| Adapter | Disks | Notes |
| :--- | :--- | :--- |
| `virtio_adapter.rs` | VirtIO | on the crate `drivers/storage/virtio_blk`; also the registry of the root disk |
| `nvme.rs` | NVMe | one queue, no interrupt |
| `ahci.rs` | SATA | one command at a time |
| `ata_pio.rs` | IDE | older machines |
| `ramdisk.rs` | memory | root volume of a USB stick, that `exo-boot` has read |
| `encrypted_disk.rs` | any of them | between ExoFS and the disk, if it is encrypted: see [Encryption](../kernel/exofs.md#encryption) |

What a controller or a disk says is never trusted: sizes, indexes and answers are checked. The drivers for NVMe and SATA that used to be programs (`drivers/storage/nvme`, `ahci`, `common_hal`) were never started, and are gone.

USB sticks that hold files go through `usb_server`, outside of the kernel.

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

---

## Running the Tests

```bash
cargo test --locked -p exo-virtio-blk
cargo test --locked --manifest-path libs/exo-partition/Cargo.toml
cargo check --locked --manifest-path libs/exo-partition/Cargo.toml --no-default-features
cd kernel && cargo test --lib -Z panic-abort-tests --target x86_64-unknown-linux-gnu exofs_hal
```

`scripts/qemu/run_storage_check.py` does the same on a machine, with each kind of disk, power cuts included.
