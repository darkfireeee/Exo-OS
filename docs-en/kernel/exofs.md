# `exofs` — ExoFS File System Subsystem

`kernel/src/fs/` is **Layer 3** (the highest kernel layer) of Exo-OS. It depends on `memory/`, `scheduler/`, `process/`, and `security/`, and is initialized in Phase 7 of `kernel_init()`.

It contains three top-level modules:
- `elf_loader_impl/` — ELF executable loader implementation (`process::ElfLoader` backend).
- `exofs/` — Native object-oriented file system (Ring 0, `no_std`, **ISA-independent core**).
- `exofs_hal/` — Hardware and platform adapters (`VirtIO-Blk`, `ATA PIO`, `Multiboot2` ramdisk, x86 clock/RNG/trace) isolated outside `exofs/` behind `exofs::platform::ExofsPlatform`.

> **Scope of this page.** It describes the code of `main` at `1b92427e` (2026-12-22), read file by file. It separates what the running kernel uses from what exists in the tree but is not called. A French summary lives in [`docs/archive/kernel/fs/readme.md`](../../docs/archive/kernel/fs/readme.md).

---

## Status at a Glance

| Area | State |
|---|---|
| Files, directories, links, permissions, POSIX calls | **In use** |
| Mount on raw images, GPT `ExoFS ROOT` partitions, ramdisk, disks under 512 MiB | **In use** |
| Epoch counter restored at boot from the three slots and the superblock | **In use** |
| Refusal to mount when the catalog is unreadable | **In use** |
| Crash-safe zero-fill of the reserved end-of-disk zones | **In use** |
| Catalog update protected against power loss | **In use** — two alternating copies (v2), BLAKE3 checksum, monotonic generation counter |
| Checksums on file contents | **Missing** on the disk path |
| Encryption at rest | **Not reachable** — nothing calls `unlock_encrypted_volume` |
| Snapshots and object relations | **RAM only** — never written to disk |
| Compression, deduplication, extent trees | **Not wired** to the disk path |
| Repair tool (`fsck`) | **None** — the former modules were removed |

---

## Module Map (`kernel/src/fs/`)

The last column lists what the running kernel can reach by following real imports from outside `exofs/` and from `lifecycle.rs` (tests excluded).

| Path | Role | Used by the running kernel |
|---|---|---|
| `mod.rs` | Layer 3 root exporting `elf_loader_impl`, `exofs`, and `exofs_hal` | Yes |
| `elf_loader_impl/` | `parser.rs`, `loader.rs`, `image.rs`, `stack.rs`, `cache.rs`, `registry.rs`, `trace.rs`, `tests.rs` | Yes |
| `exofs_hal/` | `virtio_adapter.rs` (global disk registry), `ramdisk.rs`, `ata_pio.rs`, `x86_platform.rs` | Yes |
| `exofs/lifecycle.rs` | Mount, shutdown, volume unlock, background threads | Yes |
| `exofs/platform.rs` | `ExofsPlatform` hardware/platform abstraction trait | Yes |
| `exofs/core/` | Types, errors, flags, rights, identifiers, constants | Yes |
| `exofs/syscall/` | Native syscall handlers, open-object table, **disk store** (`object_store.rs`), **epoch commit** (`epoch_commit.rs`), **live garbage collector** (`gc_trigger.rs`) | Yes |
| `exofs/posix_bridge/` | Inodes, directories, locks, `mmap`, namespace persistence (`vfs_compat/persist.rs`) | Yes |
| `exofs/recovery/` | `boot_recovery.rs` only: `BlockDevice` trait and boot sequence | Yes |
| `exofs/cache/` | RAM caches | Partly: `blob_cache.rs` (`BLOB_CACHE`), `cache_eviction.rs`, `cache_stats.rs` |
| `exofs/path/` | Path index, components, symlinks | Partly: `path_index.rs`, `path_index_tree.rs`, `path_component.rs`, `symlink.rs` |
| `exofs/epoch/` | Epoch records, roots, slots, barriers, statistics | Partly: `epoch_commit`, `epoch_commit_lock`, `epoch_barriers`, `epoch_checksum`, `epoch_delta`, `epoch_record`, `epoch_root`, `epoch_root_chain`, `epoch_stats` |
| `exofs/crypto/` | Encryption at rest, key storage, secret blobs | Partly: `at_rest`, `volume_secret`, `key_storage`, `key_derivation`, `secret_reader`, `secret_writer`, `xchacha20`, `entropy` |
| `exofs/storage/` | Layout, superblock, partitions, and a complete I/O pipeline | Partly: `layout.rs`, `superblock.rs`, `superblock_backup.rs`, `partition_scan.rs`, `storage_stats.rs`. `ata_pio.rs`, `ramdisk.rs`, and `virtio_adapter.rs` are 3-line re-exports of `exofs_hal/` |
| `exofs/gc/` | Tri-color garbage collector | **No**: nothing outside the directory calls it |
| `exofs/objects/` | Logical objects, extents, inline data, physical blobs | **No**: nothing outside the directory calls it |
| `exofs/tests/` | Unit and integration tests, gated by `#[cfg(test)]` | Tests only |

The rest of `storage/` (`blob_writer.rs`, `blob_reader.rs`, `object_*`, `extent_*`, `checksum_*`, `compression_*`, `dedup_*`, `heap*`, `block_allocator.rs`, `block_cache.rs`, `io_batch.rs`) compiles and has unit tests, but no code outside `storage/` calls it. **A passing test in those files says nothing about the data path described below.**

`dedup/`, `compress/`, `snapshot/`, `quota/`, `numa/`, `relation/`, `observability/`, and the `fsck*`, `checkpoint`, `epoch_replay`, `slot_recovery`, `recovery_log`, `recovery_audit`, `ondisk`, and `block_io` files do not exist.

---

## Mount Sequence (`exofs/lifecycle.rs`)

`exofs_init()` writes a two-byte trace (`#` + tag) to port `0xE9` after each step. **Files being readable does not prove that the mount completed: only `#6` does.**

| Trace | Step |
|---|---|
| `#0` | `exofs_init()` entered |
| `#1` | VirtIO-Blk probe finished |
| `#M`, `#m` | No VirtIO disk: ramdisk attempted, then registered |
| `#I`, `#i` | No ramdisk either: ATA PIO attempted, then registered |
| `#g` | GPT `ExoFS ROOT` partition resolved, if there is one |
| `#2` | Flush barrier registered |
| `#R` | **Degraded catalog recovery**: one v2 catalog copy was damaged, mounted from the other valid v2 copy (not emitted on interrupted v1/virgin conversion) |
| `#C` | **Mount refused**: catalog unreadable (no valid copy, read error on either copy, unknown version with `"EXOI"` magic, or entry overlapping a catalog zone), or an interrupted zero-fill could not be resumed |
| `#3` | Boot recovery finished |
| `#4` | POSIX bridge ready |
| `#5`, `#6` | `exofs-gc` thread step, then `exofs-writeback` thread step |

Device rules:
- **Raw image, MBR disk, damaged GPT, or GPT without `ExoFS ROOT`:** the volume starts at LBA 0.
- **GPT with `ExoFS ROOT`:** every access is shifted to the partition (`PartitionOffsetDevice`).
- **`ExoFS ROOT` larger than the disk:** the mount fails with `InvalidSize`, and the disk is unregistered so nothing can overwrite its partition table.
- The NVMe and AHCI drivers are separate crates that the kernel does not link: ExoFS cannot mount through them yet. See [Storage Drivers](../guides/storage-drivers.md).

### Boot recovery (`recovery/boot_recovery.rs`)

1. **Load the catalog.** Both catalog copies (A and B) are read. If both are valid v2 copies, the higher generation wins; if one v2 copy is damaged and the other is valid, the valid copy is mounted (emitting `#R` unless Copy A is v1 or all-zero from an interrupted conversion). A legacy v1 catalog in Copy A is accepted when no v2 copy is valid and converted on the first catalog write. Two all-zero copies (or all-zero Copy A with an incomplete Copy B from an interrupted first write) mount as a virgin volume. Any read I/O error, unknown version with `"EXOI"` magic in either copy, damaged Copy A with all-zero Copy B, both copies damaged, or any mapping/free-extent overlapping a catalog zone refuses the mount with zero writes, and later catalog writes return `InvalidState`.
2. **Resume interrupted zero-fills** recorded in the catalog (see [Reserved zones](#reserved-zones-at-the-end-of-the-disk)).
3. **Restore the epoch counter:** the highest value among the valid slots and the superblock's `epoch_current`.
4. **Free stale epoch blobs** in RAM. Nothing is freed if a slot could not be read.

Recovery restores a **counter**. It does not replay a journal, and it does not roll file contents back to an earlier epoch.

---

## On-Disk Format

### Fixed layout (`storage/layout.rs`)

| Offset | Region | Size |
|---|---|---|
| `0` | Primary superblock | `4 KiB` reserved, `512 B` used |
| `4 KiB` | Epoch slot A | `4 KiB` reserved, `104 B` used |
| `8 KiB` | Epoch slot B | same |
| `12 KiB` | Superblock mirror | `4 KiB` reserved, `512 B` used |
| LBA `64` (`256 KiB`) | **Object catalog Copy A** | `128` blocks (`512 KiB`) on normal volumes; `64` blocks (`64..128`) on small volumes (`heap_end_lba <= 769`) |
| LBA `192` (`768 KiB`) | **Object catalog Copy B** | `128` blocks (`192..320`) on normal volumes; `64` blocks (`128..192`) on small volumes (`heap_end_lba <= 769`) |
| LBA `2048` (`8 MiB`) | First data block on ordinary disks | up to slot C |
| `disk_size - 8 KiB` | Epoch slot C (end of the data area) | `4 KiB` reserved, `104 B` used |
| `disk_size - 4 KiB` | Final superblock mirror | `4 KiB` reserved, `512 B` used |

LBAs are in device blocks; offsets in parentheses assume 4 KiB blocks. When the disk is too small for data to start at LBA `2048`, the store falls back to LBA `769`, then `192` (small volume). Volumes with `heap_end_lba <= 192` (below `MIN_DISK_SIZE`) have no room for Copy B and return `NoSpace` on catalog writes. `HEAP_START_OFFSET` (`1 MiB`) is the start of the heap in `layout.rs`; the disk store uses the LBAs above.

### Object catalog (`syscall/object_store.rs`)

The catalog maps each blob to its place on disk. It uses format **version 2** in two alternating copies (A and B) protected by a BLAKE3 checksum and a monotonic `u64` generation counter.

| Part | Size | Content |
|---|---|---|
| Header (v2) | `72 B` | magic `0x4558_4F49` (`"EXOI"`), version `2`, reserved (`2 B`), `u64` generation (`>= 1`), `u32` entry count, `u32` free-extent count, `u64` next free LBA, `u64` payload length (header included), `32 B` BLAKE3 checksum over `[0..40) \|\| [72..payload_length)` |
| Entry | `64 B` | `BlobId` (32), first LBA (8), allocated blocks (8), size in bytes (8), block size (4), padding (4) |
| Free extent | `16 B` | first LBA (8), block count (8) |

- Each file occupies **one contiguous extent**.
- With 4 KiB blocks, one copy holds at most **8,190 entries** on normal volumes (`128` blocks) or **4,094 entries** on small volumes (`64` blocks), shared by files, directories, the namespace, free extents, and epoch blobs. A full catalog returns `NoSpace`.
- **Legacy v1 compatibility:** existing version 1 disks (header `32 B`, single copy in A) still mount and are converted on the first catalog write (Copy B + flush, then Copy A + flush). Once converted, older kernels that only understand v1 will reject the disk. `tools/exofs_mkroot` writes v2 into both copies (generation 1 in B, generation 2 in A).

### Epoch slot (`epoch/epoch_record.rs`)

An `EpochRecord` is `104` bytes and ends with a BLAKE3 checksum. It is written to slots A, B, and C in turn. It holds the epoch number, flags, a timestamp, the offset of the epoch root blob, and the offset of the previous slot.

### Superblock (`storage/superblock.rs`)

`512` bytes, ending with a BLAKE3 checksum, in three copies. `tools/exofs_mkroot` creates it. The kernel updates `epoch_current` when a valid copy exists and never creates a missing superblock. On an encrypted volume it also stores the wrapped volume key.

### Constants to read with care

`core/constants.rs` still declares sizes and magic numbers that no code outside that file uses, so they describe no real on-disk structure: `EPOCH_SLOT_ONDISK_SIZE` (`64`) and `SUPERBLOCK_ONDISK_SIZE` (`128`) contradict the real sizes above, and `SNAPSHOT_RECORD_MAGIC`, `RELATION_RECORD_MAGIC`, `QUOTA_BLOCK_MAGIC`, `JOURNAL_PAGE_MAGIC`, `EPOCH_COMMIT_SUMMARY_MAGIC`, `RECOVERY_SUPERBLOCK_MAGIC`, `MAX_ACTIVE_EPOCHS`, `MAX_OBJECTS_PER_VOLUME`, `PATH_CACHE_CAPACITY`, `DEDUP_CHUNK_SIZE_FIXED`, `COMPRESS_MIN_SIZE`, `GC_FREE_THRESHOLD_PCT`, and `MAX_RELATIONS_PER_OBJECT` have no user. On-disk checksums are BLAKE3, not CRC32C.

---

## Data Path

### Reading

The whole file is loaded from disk into `BLOB_CACHE`, then reads are served from RAM. The cache holds up to `256 MiB`. Eviction skips entries that are not yet written; if nothing can be evicted, the call returns `NoSpace` rather than dropping data.

### Writing

- **POSIX writes** (`syscall/fs_bridge/`) change the cached copy and mark it dirty. The `exofs-writeback` thread commits every 5 seconds; `fsync`, `sync`, and a clean shutdown commit at once.
- **Native `SYS_EXOFS_OBJECT_WRITE`** also writes the file to disk immediately, without a final flush (`sync = false`), while still flushing data before writing the inactive catalog copy.
- **Creating, renaming, or deleting an entry** rewrites the whole namespace blob (all inodes and names) and persists the catalog.
- In every case the **entire file** is rewritten, even for a one-byte change.
- If the file still fits in its allocated blocks, it is rewritten **in place** (and active in-place writes prevent concurrent moves or deletes from reusing those blocks until the write finishes). Otherwise, new blocks are allocated without publishing, written to disk, and published only after the write completes; the catalog update flushes data before writing the inactive copy, and the old blocks enter `deferred_free` and are not reused until a catalog without them is durably flushed.

### Epoch commit (`syscall/epoch_commit.rs`)

1. Collect the dirty blobs, up to `1024`; the rest wait for the next commit.
2. Write their contents (allocating and publishing only after each file's blocks are written), then flush and write the inactive catalog copy.
3. Write the epoch journal blob, then the epoch root blob, each followed by a flush.
4. Run the two flush barriers, write the `EpochRecord` to the next slot, and flush again.
5. Update `epoch_current` in the superblock and mark the blobs of the overwritten epoch for deferred release.

`fdatasync` stops after the file's data and catalog. A commit fails with `NvmeFlushFailed` if a disk is present but no flush function was registered.

**Known limit:** an epoch root accepts `500` objects (`EPOCH_MAX_OBJECTS`) while step 1 collects up to `1024`. Reading the code, a commit with more than 500 dirty blobs returns `EpochFull` after their data was written; the epoch number then advances only at the next commit. This has not been reproduced by a test.

### Reserved zones at the end of the disk

Older volumes may hold file data where slot C and the final superblock mirror belong. New allocations stop before slot C. When such a file is moved, its old blocks must be zeroed, in three flushed phases:

- **A.** Write the catalog with a "zero pending" marker for each range.
- **B.** Zero the ranges.
- **C.** Write the catalog without the markers.

After a power cut, the next mount finds the markers, checks all of them, and finishes the work before anything else. Until then, slot C and the final mirror are treated as occupied and skipped.

---

## What Survives a Power Cut

| Situation | Result |
|---|---|
| Cut while writing an epoch slot | Safe: the bad slot is detected by its checksum and another slot is used |
| Cut while zeroing reserved zones | Safe: resumed at the next mount |
| Cut after `fsync` returned | The file, the catalog, and the epoch were flushed |
| Cut less than about 5 seconds after a write without `fsync` | The write may be lost |
| Cut while a file is rewritten in place | **Known limit (B6):** the file may mix old and new blocks, undetected |
| Cut while the catalog is written | **Safe:** alternating v2 copies with BLAKE3 checksum and monotonic generation guarantee that boot recovers either the complete old or complete new catalog (verified on simulated disk for in-order, 512 B mid-block, and reordered-cache cuts) |
| Cut during a commit that creates, moves, or deletes files | **Safe:** new data is written and flushed before the catalog points to it, and freed blocks are held in `deferred_free` until a catalog without them is durable (verified on simulated disk under all three cut models) |
| Disk returns wrong data | Detected for superblocks, epoch slots, and the v2 catalog (BLAKE3); **not detected** for file contents |

The catalog double-copy, data-before-catalog, deferred-free, and concurrent-write properties are verified on a simulated disk in `tests/test_catalog_v2_crash.rs` across in-order, 512 B mid-block, and reordered-cache models. In-place file rewrites (B6) and silent corruption of file payloads remain known limits.

The TLA+ model listed in [`CLAIMS.md`](../../CLAIMS.md) proves properties of a model of the epoch protocol. It does not cover the catalog or in-place rewrites.

---

## Garbage Collection

The live collector is `syscall/gc_trigger.rs` (`run_gc_two_phase`), run by the `exofs-gc` thread every 5 seconds and by `SYS_EXOFS_GC_TRIGGER`. It deletes only blobs that are explicitly marked as deleted (tombstones), are not open, cannot be reached from `/`, and are older than two epochs, at most `4096` per run. A dry run comes first. The tri-color engine in `exofs/gc/` is not used.

---

## Encryption at Rest

The mechanism is written: an Argon2id passphrase key unwraps a random volume key, which derives one XChaCha20 key per blob (`libs/exo-fscrypt`, shared with `exofs-mkroot --encrypt`). It is **not usable today**:

- **Nothing unlocks a volume.** `unlock_encrypted_volume()` has no caller, so files of an encrypted image are read as ciphertext.
- **The keystream repeats.** It depends only on the blob identifier and the offset. `at_rest.rs` assumes blobs never change, but the disk store rewrites blobs under the same identifier. Someone holding two versions of the disk could learn the difference between them. **Fix this before enabling encryption.**
- **File contents are not authenticated.** Only the wrapped volume key carries a MAC.
- TPM and Secure Boot key sources return `NotSupported`.

---

## Snapshots and Relations

- `SYS_EXOFS_SNAPSHOT_CREATE` copies the contents of **one open file** into a new cached blob. It is not a volume snapshot, and it is not copy-on-write.
- The copy is never marked dirty, so it is **not written to disk**: it disappears at reboot and may be evicted earlier. The source must already be in the cache.
- Object relations are stored the same way and have the same limit.
- `epoch/epoch_snapshot.rs` holds a separate in-memory registry that nothing outside `epoch/` uses.

---

## Native Syscalls (`500..=520`)

| Number | Name | Number | Name |
|---|---|---|---|
| `500` | `PATH_RESOLVE` | `509` | `SNAPSHOT_CREATE` |
| `501` | `OBJECT_OPEN` | `511` | `SNAPSHOT_MOUNT` |
| `502` | `OBJECT_READ` | `512` | `RELATION_CREATE` |
| `503` | `OBJECT_WRITE` | `513` | `RELATION_QUERY` |
| `504` | `OBJECT_CREATE` | `514` | `GC_TRIGGER` |
| `505` | `OBJECT_DELETE` | `518` | `EPOCH_COMMIT` |
| `506` | `OBJECT_STAT` | `519` | `OPEN_BY_PATH` |
| `507` | `OBJECT_SET_META` | `520` | `READDIR` |
| `508` | `GET_CONTENT_HASH` | | |

`510` (snapshot list), `515` (quota), `516` (export), and `517` (import) are retired, return `ENOSYS`, and must not be reused. Ordinary programs use the POSIX calls in `kernel/src/syscall/fs_bridge/`.

---

## Rules for Contributors

- **Hardware isolation:** device and ISA-specific code stays in `fs/exofs_hal/`; `fs/exofs/` goes through `platform::ExofsPlatform`.
- **Lock ordering between layers:** Memory (1) → Scheduler (2) → Security (3) → IPC (4) → FS (5).
- **Lock ordering in the disk store:** `OBJECT_LIFECYCLE_LOCK` → `PERSIST_LOCK` (`SpinLock<CatalogState>`) → `OBJECT_STORE.inner`. Never persist the catalog while holding `OBJECT_STORE.inner`; `PERSIST_LOCK` is not reentrant, and no disk I/O is performed while holding `OBJECT_STORE.inner`.
- **`BLOB_CACHE.insert()` leaves the entry clean.** Call `mark_dirty()` afterwards, or the data never reaches the disk.
- **Format changes** must be made in `syscall/object_store.rs` and `tools/exofs_mkroot/src/main.rs` together.

Tests (WSL): `make test-exofs` runs the ExoFS suite and `make test` the kernel suite. Power-loss and mount-refusal cases live in `tests/test_catalog_safety.rs`, `tests/test_catalog_v2_crash.rs`, `test_heap_bound.rs`, `test_epoch_restore.rs`, and `test_mount_size.rs`.
