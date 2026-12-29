# `exofs` — ExoFS File System Subsystem

`kernel/src/fs/` is **Layer 3** (the highest kernel layer) of Exo-OS. It depends on `memory/`, `scheduler/`, `process/`, and `security/`, and is initialized in Phase 7 of `kernel_init()`.

It contains three top-level modules:
- `elf_loader_impl/` — ELF executable loader implementation (`process::ElfLoader` backend).
- `exofs/` — Native object-oriented file system (Ring 0, `no_std`, **ISA-independent core**).
- `exofs_hal/` — Hardware and platform adapters (`VirtIO-Blk`, `ATA PIO`, `Multiboot2` ramdisk, x86 clock/RNG/trace) isolated outside `exofs/` behind `exofs::platform::ExofsPlatform`.

> **Scope of this page.** It describes the store of 2026-12-28 (`kernel/src/fs/exofs/store/`), that replaces the catalog of two copies, the epochs and the superblock counters of the first versions. A French summary lives in [`docs/archive/kernel/fs/readme.md`](../../docs/archive/kernel/fs/readme.md).

---

## Status at a Glance

| Area | State |
|---|---|
| Files, directories, links, permissions, POSIX calls | **In use** |
| Mount on raw images, GPT `ExoFS ROOT` partitions, ramdisk, disks under 512 MiB | **In use** |
| Files as large as the disk, and as many as it can hold | **In use** — read, written and kept in memory by pages of 4 KiB |
| Only what has changed is written | **In use** — new blocks, then one group of records in a log |
| A save is whole or absent after a power cut | **In use** |
| Checksum of each block of contents and of lists | **In use** — CRC32C, checked at each read from the disk |
| Refusal to mount a disk that cannot be read, or that belongs to another system | **In use** |
| Disks of the versions before | **Converted** at the first start: contents stay where they are. Older kernels then refuse the disk |
| Encryption of the whole disk | **In use** when the disk was made with a password (`exofs-mkroot --password-file`) and starts through `exo-boot` |
| Former versions of the files, that nobody can remove before their date (`/.versions`) | **In use** — see [below](#former-versions-versions) |
| Object relations, notifications (`inotify`) | **Do not exist** |
| Repair (`exo disk check`, `admin disk repair`) | **In use** — `recovery/check.rs`, `store/salvage.rs` |

---

## Module Map (`kernel/src/fs/`)

Everything here is reached by the running kernel: what was not has been removed.

| Path | Role |
|---|---|
| `mod.rs` | Layer 3 root exporting `elf_loader_impl`, `exofs`, and `exofs_hal` |
| `elf_loader_impl/` | Programs: `parser.rs`, `loader.rs`, `image.rs`, `stack.rs`, `cache.rs`, `registry.rs` |
| `exofs_hal/` | Disks: `virtio_adapter.rs` (and the registry of the root disk), `nvme.rs`, `ahci.rs`, `ata_pio.rs`, `ramdisk.rs`, `encrypted_disk.rs`, `root_disk.rs` |
| `exofs/lifecycle.rs` | Mount, background threads |
| `exofs/core/` | Types, errors, flags, identifiers, constants |
| `exofs/syscall/` | Table of open objects, saves (`saving.rs`), contents that have to be read first (`blob_load.rs`), rights and levels of files (`attributes.rs`), names (`blob_names.rs`). A file without a name leaves the disk with the next save |
| `exofs/posix_bridge/` | Locks of `fcntl` |
| `exofs/recovery/` | Start (`boot_recovery.rs`) and check of the disk (`check.rs`) |
| `exofs/cache/` | Contents in memory, page by page (`blob_cache/`) |
| `exofs/store/` | **What is on the disk**: format, log, checkpoints, free blocks, conversion, salvage |
| `exofs/path/` | Directories and links |
| `exofs/storage/` | Superblocks, partitions |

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
| `#C` | **Mount refused**: the disk is ours and cannot be read, or belongs to a newer system. Nothing is written on it |
| `#3` | Boot recovery finished |
| `#4` | POSIX bridge ready |
| `#6` | `exofs-writeback` thread step |

Device rules:
- **Raw image, MBR disk, damaged GPT, or GPT without `ExoFS ROOT`:** the volume starts at LBA 0.
- **GPT with `ExoFS ROOT`:** every access is shifted to the partition (`PartitionOffsetDevice`).
- **`ExoFS ROOT` larger than the disk:** the disk is not used, so nothing can overwrite its partition table.
- `exofs_hal/root_disk.rs` looks for the root in this order: VirtIO, NVMe, SATA (AHCI), IDE, then the image loaded in memory by the boot loader. A disk is taken only if it holds an ExoFS volume (superblock, marks of the store, catalog of an older version, or GPT partition); a disk with anything else is never registered, so nothing writes to it. Once chosen, no driver can claim it.
- These adapters (`nvme.rs`, `ahci.rs`, `ata_pio.rs`) are small, polled and part of the kernel. See [Storage Drivers](../guides/storage-drivers.md).

### Boot recovery (`recovery/boot_recovery.rs`)

1. **Which root counts.** The newest one that is whole, among sixteen places. A place that is not good is written again.
2. **Read its checkpoint**, from one copy or the other, block by block; then **the log** that follows it, up to the first save that is not whole: that one never happened.
3. **A disk of an older version** is converted (`store/convert.rs`): its lists are read and checked entirely, then a root is written. Contents stay where they are, except those that lie where the new format needs room. Nothing is written before all has been checked.
4. **An empty disk** gets its marks. A power cut during the very first save leaves a disk that starts as an empty one.

If no root is good, `store/salvage.rs` looks for a checkpoint, block after block: each one begins with a copy of its root. A secret number, drawn for each disk, keeps a file from passing for one.

---

## On-Disk Format

All in blocks of 4 KiB, whatever the disk calls a block. The smallest disk has 512 of them (2 MiB).

| Block | What is there |
|---|---|
| `0`, `3`, last | Superblock and its copies |
| `8..16`, `16..24` | **Roots**: eight turns, each written twice |
| `64`, `128`, `192` | **Marks**: where older kernels look for their catalog, a version that they refuse, then the secret of the disk |
| from `24` on | Contents, tables, checkpoints and the log, wherever there is room |

| Part | What it says |
|---|---|
| **Root** (`Root`, one block) | Generation, size of the disk, where the two copies of the log and of the checkpoint are, and from which save on the log counts |
| **Checkpoint** | All that the store knows: contents, rights, free blocks. In blocks that stand alone, each with its checksum, written twice, one copy at each end of the disk |
| **Log** | What each save has changed since then, in turn in the same room, written twice. One save is one group: it counts as a whole or not at all |
| **Table** | Where 256 blocks of a content are, with their checksums. A content of 8 blocks or less has no table |

In a checkpoint, a content with more than 252 tables needs several records. Each one starts with the last place of the one before: if both copies of one are lost, reading what it said fails, and never gives zeros.

- A content may be in any number of pieces, and has holes where it is only zeros.
- A record says how things are from now on, never how they differ: read twice, it says the same.
- Records keep the owner, mode, dates and label of each file, and how many names lead to it.
- There is no limit to the number of contents but the size of the disk.

### Superblock (`storage/superblock.rs`)

`512` bytes, ending with a BLAKE3 checksum, in three copies. `tools/exofs_mkroot` creates it, and the kernel never writes it. It says that the disk is an ExoFS volume and, on an encrypted one, holds the closed key of the disk. The store does not need it.

---

## Data Path

### Reading

Only the pages that are asked for are read, into `BLOB_CACHE`. The cache holds up to a quarter of the RAM. Pages that the disk has leave it when room is needed, those that nobody has used for the longest time first: a file can be larger than the memory. If all of it waits for the disk, whoever reads waits for a save.

### Writing

- **POSIX writes** (`syscall/fs_bridge/`) change the pages in memory. The `exofs-writeback` thread saves every 5 seconds, including what programs changed through shared mappings; `fsync`, `fdatasync`, `sync`, `msync(MS_SYNC)`, and a clean shutdown save at once and return only when the data is durable. If a save is already running, they wait for it and then run their own.
- **At most half of the cache waits for the disk**: whoever writes faster than that saves first.
- **A write is refused at once** (`ENOSPC`) if the disk cannot take it, with all that waits already.
- **Nothing is rewritten in place.** Only the pages that have changed are written, in new blocks. The former ones are free once the save that left them is durable.

### A save (`syscall/saving.rs`, `store/engine.rs`)

1. **Freeze** every changed page, files and folders, at one instant, with the rights that have changed. A page is clean afterwards only if nobody changed it meanwhile.
2. **Write** these pages, and the tables that lead to them, in free blocks; then flush.
3. **Write one group of records** at the end of the log, in its two copies; then flush. The save is real from then on, and not before.
4. When the log is more than half full, the thread that saves now and then writes a new **checkpoint**, flushes, and only then writes the root that leads to it. The log starts again.

A save of 4 KiB writes the page, perhaps a table, and one block of the log twice.

**Disk too full for all of it.** The lists of names and the removals are saved first, then each file that fits, alone or in smaller groups. A new file that does not fit is listed empty until its content can be saved; an existing one keeps its previous version. The save returns `NoSpace`, and what was not saved stays changed. Files cannot take the last blocks, that are kept for the lists of names, the checkpoints and the log.

### Removing a file (`syscall/blob_names.rs`)

The record of each file says how many names lead to it, and changes in the same step as the folder: `st_nlink` tells it. Once there is none, the next save gives its blocks back. The file is kept while it is open or registered as a running program. If a part of the disk was lost, the folders are searched instead, and nothing is freed if one of them cannot be read.

- A file without a name that was still in use when the machine stopped is found and removed at the next start.
- **The file of a started program never changes**, because its pages are read on demand. Opening it for writing gives its name a new blob (`fs_bridge::blob_to_change`), or fails with `ETXTBSY` if it has several names. A program not saved yet is saved before it starts.
- `eventfd`, `memfd`, and other blobs of that kind (`BlobId::is_volatile`) exist in RAM only and are never saved. Pipes and local sockets are not blobs: their bytes are in `syscall/fs_bridge/special/byte_queue.rs`, and no file operation reaches them.

### Former versions (`/.versions`)

Once an hour, if something has changed, the disk makes a **point**: all the files as they are saved at this instant. It stays two days; one of them each day stays thirty. Each point is a folder of `/.versions`, named after its date, where the files are read as anywhere else (`cp /.versions/2026-12-28_07-26-38/home/me/letter .`). The root does not list this folder: it has to be named.

- **Nobody can change or remove them**: every call that would answers `EROFS`, whoever asks, and there is no other way in the kernel. This includes the administrator, and a program that has taken all rights: a ransomware can spoil the files, not what they were. Attack: `VAR-58` (`scripts/qemu/run_versions_check.py`).
- **Their date does not depend on the clock that programs can set.** The store counts the time during which it was in use. A machine that was off keeps its points longer, never less.
- **Rights** are those of then *and* those of now: a file that has become private stays so in its former versions.
- **Cost**: a point is one record. What a save replaces, or a program removes, stays on the disk as long as a point sees it (`store/past.rs`): **a file that is removed may keep its room for thirty days**. Below 10 % of free room, no new point is made; those that are there stay.
- **Limits**: whoever has the machine in hand can still erase the whole disk, or start another system. A file made and spoilt between two points is only in the copies of ExoShield. Files that were never saved are in no point.

---

## What Survives a Power Cut

| Situation | Result |
|---|---|
| Cut while a root is written | Safe: the one before is still there, twice |
| Cut while a checkpoint is written | Safe: no root leads to it yet, and the log still has everything |
| Cut while the log is written | The save is not there at all, all the others are |
| Cut after `fsync` returned | The file, its names and its rights are there |
| Cut less than about 5 seconds after a write without `fsync` | The write may be lost |
| Cut while a file is rewritten | **Safe:** the new version goes to new blocks, so the file is either the complete old or the complete new one |
| Cut while a file is moved, replaced (`mv conf.tmp conf`), or removed | **Safe:** all directories and files of a commit appear together |
| Cut during a save that creates, moves, or deletes files, across folders or not | **Safe:** all of it, or nothing of it |
| Disk returns wrong data | **Detected** for every block, by its checksum: the read fails (`EIO`). The two copies of the log and of the checkpoint stand for each other. A damaged content is reported by `exo disk check`, and nothing else is lost: it can still be removed or written over |

This is checked on a simulated disk: random histories cut after every write, in order, in the middle of a block, and with the writes of the cache of the disk in any order (`store/tests.rs`, `tests/crash.rs`, `tests/test_save/`); disks of the older versions, whole, damaged and cut during their conversion (`tests/test_old_disks.rs`); and in QEMU, on every kind of disk (`scripts/qemu/run_storage_check.py`).

The remaining known defects are listed in [`docs/CORRECTIONS-EXOFS.md`](../../docs/CORRECTIONS-EXOFS.md).

The TLA+ model listed in [`CLAIMS.md`](../../CLAIMS.md) proves properties of a model of the former epoch protocol. It says nothing of this store.

---

## Freeing Blocks

There is no collector. A file whose last name is gone and that nobody has open is handed to `blob_names::request_removal()`; the next save checks the names and gives its blocks back.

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

## Native Syscalls

There is one door to files: the POSIX calls of `kernel/src/syscall/fs_bridge/`. Three native numbers remain and go through the same functions (same rights, file tokens, links, volumes and devices).

| Number | Name | What it is |
|---|---|---|
| `500` | `PATH_RESOLVE` | identifier, kind and size of what a path leads to |
| `506` | `OBJECT_STAT` | `stat`/`fstat` in the form of ExoFS |
| `519` | `OPEN_BY_PATH` | `open` |

The other numbers of `501..=520` are retired, return `ENOSYS`, and must not be reused.

---

## Rules for Contributors

- **Hardware isolation:** device and ISA-specific code stays in `fs/exofs_hal/`; `fs/exofs/` goes through `platform::ExofsPlatform`.
- **Lock ordering between layers:** Memory (1) → Scheduler (2) → Security (3) → IPC (4) → FS (5).
- **Lock ordering:** the cache (`BLOB_CACHE`), then the state of the store. No disk I/O with either of them.
- **`BLOB_CACHE.insert()` leaves the entry clean.** Use `insert_dirty()`, or the data never reaches the disk.
- **Never `insert()` what was just read from the disk.** Another task may have changed the blob meanwhile. Go through `syscall/blob_load.rs`, which never replaces a page that is newer.
- **`store::pause()` runs between two requests to the disk.** A system call runs with interrupts off; after 10 s without a clock tick, the ExoPhoenix stall watch halts the machine.
- **Only the entry of the parent says that something is a folder** (the root excepted). Never decide it from the content.
- **Changing names needs `blob_names::lock_names()`**, held from the lookup to the change. Tasks waiting for it sleep, so never take it with a spinlock held. A save does not need it.
- **Never free the blocks of a file directly.** Call `blob_names::request_removal()`; the save checks the names.
- **Several processors read and open files at the same time** (`syscall/together/`). What they call must have its own lock, and never wait: `fs_bridge::only_alone` and `ExofsError::PagesAbsent` send them back to do it alone.
- **Format changes** are made in `store/format.rs`, with a new version in the marks. `tools/exofs_mkroot/src/store.rs` writes a new disk in the same format: a test of the store opens what it makes, and checks every block.

Tests (WSL): `make test-exofs` runs the ExoFS suite and `make test` the kernel suite.
