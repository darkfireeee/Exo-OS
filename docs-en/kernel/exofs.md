# `exofs` — ExoFS File System Subsystem

`kernel/src/fs/` is **Layer 3** (the highest kernel layer) of Exo-OS. It depends on `memory/`, `scheduler/`, `process/`, and `security/`, and is initialized in Phase 7 of `kernel_init()`.

It contains three top-level modules:
- `elf_loader_impl/` — ELF executable loader implementation (`process::ElfLoader` backend).
- `exofs/` — Native object-oriented file system (Ring 0, `no_std`, **ISA-independent core**).
- `exofs_hal/` — Hardware and platform adapters (`VirtIO-Blk`, `ATA PIO`, `Multiboot2` ramdisk, x86 clock/RNG/trace) isolated outside `exofs/` behind `exofs::platform::ExofsPlatform`.

> **Scope of this page.** It describes the code of `main` at `1b92427e` (2026-12-22), read file by file, updated for the atomic saves and the single tree of names of `979d1875` (2026-12-23). It separates what the running kernel uses from what exists in the tree but is not called. A French summary lives in [`docs/archive/kernel/fs/readme.md`](../../docs/archive/kernel/fs/readme.md).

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
| Checksums on file contents | **In use** — CRC32C of each file, in the catalog |
| Encryption of the whole disk | **In use** when the disk was made with a password (`exofs-mkroot --password-file`) and starts through `exo-boot` |
| Snapshots and object relations | **RAM only** — never written to disk |
| Repair (`exo disk check`, `admin disk repair`) | **In use** — `recovery/check.rs`, `syscall/catalog_salvage.rs` |

---

## Module Map (`kernel/src/fs/`)

Everything here is reached by the running kernel: what was not has been removed.

| Path | Role |
|---|---|
| `mod.rs` | Layer 3 root exporting `elf_loader_impl`, `exofs`, and `exofs_hal` |
| `elf_loader_impl/` | Programs: `parser.rs`, `loader.rs`, `image.rs`, `stack.rs`, `cache.rs`, `registry.rs` |
| `exofs_hal/` | Disks: `virtio_adapter.rs` (and the registry of the root disk), `nvme.rs`, `ahci.rs`, `ata_pio.rs`, `ramdisk.rs`, `encrypted_disk.rs`, `root_disk.rs` |
| `exofs/lifecycle.rs` | Mount, background threads |
| `exofs/core/` | Types, errors, flags, rights, identifiers, constants |
| `exofs/syscall/` | Native calls, table of open objects, **disk store** (`object_store.rs`), **epoch commit** (`epoch_commit.rs`), rights and levels of files (`attributes.rs`), names (`blob_names.rs`), garbage collector (`gc_trigger.rs`) |
| `exofs/posix_bridge/` | Locks of `fcntl` |
| `exofs/recovery/` | Start (`boot_recovery.rs`) and check of the disk (`check.rs`) |
| `exofs/cache/` | Contents in memory (`blob_cache.rs`) |
| `exofs/path/` | Directories and links |
| `exofs/epoch/` | Records and roots of the epochs |
| `exofs/storage/` | Layout, superblocks, partitions |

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
- **`ExoFS ROOT` larger than the disk:** the disk is not used, so nothing can overwrite its partition table.
- `exofs_hal/root_disk.rs` looks for the root in this order: VirtIO, NVMe, SATA (AHCI), IDE, then the image loaded in memory by the boot loader. A disk is taken only if it holds an ExoFS volume (superblock, catalog, or GPT partition); a disk with anything else is never registered, so nothing writes to it. Once chosen, no driver can claim it.
- These adapters (`nvme.rs`, `ahci.rs`, `ata_pio.rs`) are small, polled and part of the kernel. See [Storage Drivers](../guides/storage-drivers.md).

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

The whole file is loaded from disk into `BLOB_CACHE`, page by page (no single allocation can exceed `16 MiB`), then reads are served from RAM. The cache holds up to `256 MiB`, or a quarter of the RAM if that is less; a larger file cannot be opened. Eviction skips entries that are not yet written; if nothing can be evicted, the call returns `NoSpace` rather than dropping data.

### Writing

- **POSIX writes** (`syscall/fs_bridge/`) change the cached copy and mark it dirty. The `exofs-writeback` thread commits every 5 seconds, including what programs changed through shared mappings; `fsync`, `fdatasync`, `sync`, `msync(MS_SYNC)`, and a clean shutdown commit at once and return only when the data is durable. If a commit is already running, they wait for it and then run their own.
- **Native `SYS_EXOFS_OBJECT_WRITE`** also writes the file to disk immediately, without a final flush (`sync = false`), while still flushing data before writing the inactive catalog copy.
- **Creating, renaming, or deleting an entry** rewrites the list of names of its directory.
- In every case the **entire file** is rewritten, even for a one-byte change.
- **Nothing is rewritten in place.** Each save goes to new blocks, published only once they are written; the catalog update flushes data before writing the inactive copy, and the old blocks enter `deferred_free` and are not reused until a catalog without them is durably flushed. A rewritten file therefore needs free space for both versions during the save.

### Epoch commit (`syscall/epoch_commit.rs`)

1. **Freeze** every dirty blob, files and directories, at one instant. Later changes keep waiting for the next commit: a blob is marked clean only if its version did not change meanwhile.
2. **Write** all of them to new blocks, then **publish** them, with the removals, under one lock, and write the inactive catalog copy once. After a power cut the disk holds either all of this commit or none of it.
3. Write the epoch journal blob, then the epoch root blob, each followed by a flush. A root accepts `500` objects (`EPOCH_MAX_OBJECTS`); a larger commit is recorded as several epochs.
4. Run the two flush barriers, write the `EpochRecord` to the next slot, and flush again.
5. Update `epoch_current` in the superblock and mark the blobs of the overwritten epoch for deferred release.

A commit fails with `NvmeFlushFailed` if a disk is present but no flush function was registered.

**Disk too full for step 2.** The lists of names and the removals are saved first, then each file that fits, alone or in smaller groups. A new file that does not fit is listed empty until its content can be saved; an existing one keeps its previous version. The commit returns `NoSpace` and what was not saved stays dirty. Files cannot take the last `32` blocks (less on small disks), which are kept for the lists of names and the epoch records.

### Removing a file (`syscall/blob_names.rs`)

Removing the last name of a file frees its blocks at the next commit. The commit first walks every directory, as it will be on disk, and keeps the file if any name still leads to it. It is also kept while it is open or registered as a running program, and if any directory cannot be read.

- Removals that must wait for a file to be closed, or for a program to end with the next restart, are recorded on disk (`waiting_list_blob`) and resumed at boot.
- **The file of a started program never changes**, because its pages are read on demand. Opening it for writing gives its name a new blob (`fs_bridge::blob_to_change`), or fails with `ETXTBSY` if it has several names. A program not saved yet is saved before it starts.
- `eventfd`, `memfd`, and other blobs of that kind (`BlobId::is_volatile`) exist in RAM only and are never saved. Pipes and local sockets are not blobs: their bytes are in `syscall/fs_bridge/special/byte_queue.rs`, and no file operation reaches them.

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
| Cut while a file is rewritten | **Safe:** the new version goes to new blocks, so the file is either the complete old or the complete new one |
| Cut while a file is moved, replaced (`mv conf.tmp conf`), or removed | **Safe:** all directories and files of a commit appear together |
| Cut while the catalog is written | **Safe:** alternating v2 copies with BLAKE3 checksum and monotonic generation guarantee that boot recovers either the complete old or complete new catalog (verified on simulated disk for in-order, 512 B mid-block, and reordered-cache cuts) |
| Cut during a commit that creates, moves, or deletes files | **Safe:** new data is written and flushed before the catalog points to it, and freed blocks are held in `deferred_free` until a catalog without them is durable (verified on simulated disk under all three cut models) |
| Disk returns wrong data | Detected for superblocks, epoch slots, and the v2 catalog (BLAKE3); **not detected** for file contents |

The catalog double-copy, data-before-catalog, deferred-free, and concurrent-write properties are verified on a simulated disk in `tests/test_catalog_v2_crash.rs` across in-order, 512 B mid-block, and reordered-cache models. `tests/test_save.rs` checks whole commits through the POSIX calls, including random histories cut after every write. Silent corruption of file payloads remains a known limit.

**Exception:** on a disk with no free block at all, removed files are freed before the lists of names are saved. A cut between these two steps leaves a name whose content is gone.

The remaining known defects are listed in [`docs/CORRECTIONS-EXOFS.md`](../../docs/CORRECTIONS-EXOFS.md).

The TLA+ model listed in [`CLAIMS.md`](../../CLAIMS.md) proves properties of a model of the epoch protocol. It does not cover the catalog or the file contents.

---

## Garbage Collection

The live collector is `syscall/gc_trigger.rs` (`run_gc_two_phase`), run by the `exofs-gc` thread every 5 seconds and by `SYS_EXOFS_GC_TRIGGER`. It deletes only blobs that are explicitly marked as deleted (tombstones), are not open, have no name left, and are older than two epochs, at most `4096` per run. The mark is the first four bytes of the content, so any user file may have it: every directory is therefore searched, on disk if needed, and nothing is deleted if one cannot be read. Nothing in the kernel writes this mark today; removed files are freed by the commit (see above). A dry run comes first.

---

## Encryption

A disk is encrypted as a whole, below ExoFS: `exofs_hal/encrypted_disk.rs` stands between the file system and the disk, and `libs/exo-fscrypt` does the work. Names, contents, sizes, lists and free blocks are the same noise. Only the superblock stays readable, at its three places: it holds the closed key.

**Blocks.** Each block of 4096 bytes is encrypted as one piece, with its place (LIONESS: ChaCha20 and keyed BLAKE3). One bit changed, or a block put elsewhere, makes noise of the whole block, that the checksums of ExoFS refuse. They are inside of the encryption: nobody can make them right again. No keystream ever serves twice: it depends on the whole block.

**Password.** It never encrypts the disk: Argon2id (64 MiB, three passes) makes from it the key that opens the key of the disk, that is random. `exo-boot` asks for it, once the kernel is known to be the right one, with the keyboard of the firmware; it gives the key of the disk to the kernel in `BootInfo`, that erases it once taken. The kernel never sees the password.

**Without the key**, the kernel leaves the disk alone, and says so: it would look like an empty one, and be written over. GRUB cannot ask for a password: an encrypted disk needs `exo-boot`.

**What it does not do.** Nothing on a disk proves how recent it is: somebody who had it in hand may put back an older copy of the whole disk, or of one block at its own place. The key is in the memory of the kernel while the machine runs.

```bash
exofs-mkroot --image disk.img --size 512M --root DIR --password-file FILE
python3 scripts/qemu/run_verified_boot.py --case encrypted --case enc-no-key --case enc-changed --case enc-flag --case enc-usb
```

---

## Snapshots and Relations

- `SYS_EXOFS_SNAPSHOT_CREATE` copies the contents of **one open file** into a new cached blob. It is not a volume snapshot, and it is not copy-on-write.
- The copy is never marked dirty, so it is **not written to disk**: it disappears at reboot and may be evicted earlier. The source must already be in the cache.
- Object relations are stored the same way and have the same limit.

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
- **`BLOB_CACHE.insert()` leaves the entry clean.** Use `insert_dirty()`, or the data never reaches the disk.
- **Never `insert()` what was just read from the disk.** Another task may have changed the blob meanwhile. Go through `syscall/blob_load.rs`, which never replaces content already in the cache.
- **Call `maybe_yield_io()` between two blocks of every transfer.** A system call runs with interrupts off; after 10 s without a clock tick, the ExoPhoenix stall watch halts the machine.
- **Native and POSIX calls share one tree of names.** The native calls look paths up through `syscall/named_path.rs`; hashing a path is only valid before the POSIX layer starts.
- **Changing names needs `blob_names::lock_names()`**, taken before `OBJECT_LIFECYCLE_LOCK` and held from the lookup to the change. Tasks waiting for it sleep, so never take it with a spinlock held. A commit does not need it.
- **Never free the blocks of a file directly.** Call `blob_names::request_removal()`; the commit checks the names.
- **Format changes** must be made in `syscall/object_store.rs` and `tools/exofs_mkroot/src/main.rs` together.

Tests (WSL): `make test-exofs` runs the ExoFS suite and `make test` the kernel suite. Power-loss and mount-refusal cases live in `tests/test_catalog_safety.rs`, `tests/test_catalog_v2_crash.rs`, `test_save.rs`, `test_heap_bound.rs`, `test_epoch_restore.rs`, and `test_mount_size.rs`.
