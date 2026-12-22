# `exofs` — ExoFS File System Subsystem

`kernel/src/fs/` is **Layer 3** (the highest kernel layer) of Exo-OS. It depends on `memory/`, `scheduler/`, `process/`, and `security/`, and is initialized in Phase 7 of `kernel_init()`.

It contains three top-level modules:
- `elf_loader_impl/` — ELF executable loader implementation (`process::ElfLoader` backend).
- `exofs/` — Native, epoch-journaled, object-oriented file system (Ring 0, `no_std`, **ISA-independent core**).
- `exofs_hal/` — Hardware and platform adapters (`VirtIO-Blk`, `ATA PIO`, `Multiboot2` ramdisk, x86 clock/RNG/trace) isolated outside `exofs/` behind `exofs::platform::ExofsPlatform`.

---

## Module Map (`kernel/src/fs/`)

| Path | Role |
|---|---|
| `mod.rs` | Layer 3 root exporting `elf_loader_impl`, `exofs`, and `exofs_hal` |
| `elf_loader_impl/` | `parser.rs`, `loader.rs`, `image.rs`, `stack.rs`, `cache.rs`, `registry.rs`, `trace.rs`, `tests.rs` |
| `exofs_hal/` | `ata_pio.rs`, `ramdisk.rs`, `virtio_adapter.rs`, `x86_platform.rs` |
| `exofs/mod.rs` | Public façade re-exporting `exofs_init`, `exofs_register_fs`, `exofs_shutdown`, `unlock_encrypted_volume` |
| `exofs/lifecycle.rs` | Mount/init/shutdown/unlock lifecycle orchestration |
| `exofs/platform.rs` | `ExofsPlatform` hardware/platform abstraction trait |
| `exofs/core/` | `constants.rs`, `types.rs`, `error.rs`, `flags.rs`, `rights.rs`, `object_id.rs`, `blob_id.rs`, `epoch_id.rs`, `object_kind.rs`, `object_class.rs`, `clock.rs`, `config.rs`, `stats.rs`, `version.rs` |
| `exofs/objects/` | `logical_object.rs`, `object_builder.rs`, `object_loader.rs`, `object_meta.rs`, `object_cache.rs`, `physical_blob.rs`, `physical_ref.rs`, `extent.rs`, `extent_tree.rs`, `inline_data.rs`, `object_kind/` (`blob`, `code`, `config`, `path_index`, `relation`, `secret`) |
| `exofs/path/` | Namespace & path resolution: `namespace.rs`, `mount_point.rs`, `path_index.rs`, `path_index_tree.rs`, `path_index_split.rs`, `path_index_merge.rs`, `path_component.rs`, `path_walker.rs`, `resolver.rs`, `canonicalize.rs`, `path_cache.rs`, `symlink.rs`, `lifecycle.rs` |
| `exofs/epoch/` | Transactional epoch journaling & snapshots: `epoch_id.rs`, `epoch_root.rs`, `epoch_root_chain.rs`, `epoch_record.rs`, `epoch_delta.rs`, `epoch_slots.rs`, `epoch_commit.rs`, `epoch_commit_lock.rs`, `epoch_barriers.rs`, `epoch_checksum.rs`, `epoch_pin.rs`, `epoch_writeback.rs`, `epoch_snapshot.rs`, `epoch_recovery.rs`, `epoch_gc.rs`, `epoch_stats.rs` |
| `exofs/storage/` | On-disk I/O pipeline (including dedup & compression): `layout.rs`, `superblock.rs`, `superblock_backup.rs`, `heap.rs`, `heap_allocator.rs`, `heap_coalesce.rs`, `heap_free_map.rs`, `block_allocator.rs`, `block_cache.rs`, `io_batch.rs`, `object_reader.rs`, `object_writer.rs`, `blob_reader.rs`, `blob_writer.rs`, `extent_reader.rs`, `extent_writer.rs`, `checksum_reader.rs`, `checksum_writer.rs`, `compression_choice.rs`, `compression_reader.rs`, `compression_writer.rs`, `dedup_reader.rs`, `dedup_writer.rs`, `partition_scan.rs`, `storage_stats.rs`, `ata_pio.rs`, `ramdisk.rs`, `virtio_adapter.rs`, `lifecycle.rs` |
| `exofs/cache/` | RAM caches & eviction: `orchestrator.rs`, `blob_cache.rs`, `object_cache.rs`, `extent_cache.rs`, `metadata_cache.rs`, `path_cache.rs`, `cache_eviction.rs`, `cache_policy.rs`, `cache_pressure.rs`, `cache_shrinker.rs`, `cache_stats.rs` |
| `exofs/gc/` | Tri-color epoch-aware garbage collector: `gc_thread.rs`, `gc_scheduler.rs`, `gc_state.rs`, `gc_tuning.rs`, `gc_metrics.rs`, `blob_gc.rs`, `blob_refcount.rs`, `inline_gc.rs`, `epoch_scanner.rs`, `marker.rs`, `sweeper.rs`, `tricolor.rs`, `cycle_detector.rs`, `orphan_collector.rs`, `reference_tracker.rs`, `relation_walker.rs`, `lifecycle.rs` |
| `exofs/crypto/` | Encryption at rest & key lifecycle: `at_rest.rs`, `xchacha20.rs`, `facade.rs`, `master_key.rs`, `volume_key.rs`, `volume_secret.rs`, `object_key.rs`, `key_derivation.rs`, `key_rotation.rs`, `key_storage.rs`, `crypto_shredding.rs`, `secret_reader.rs`, `secret_writer.rs`, `entropy.rs`, `crypto_audit.rs` |
| `exofs/recovery/` | Crash recovery & 4-phase fsck: `boot_recovery.rs`, `checkpoint.rs`, `epoch_replay.rs`, `slot_recovery.rs`, `recovery_log.rs`, `recovery_audit.rs`, `ondisk.rs`, `block_io.rs`, `fsck.rs`, `fsck_phase1.rs`..`fsck_phase4.rs`, `fsck_repair.rs`, `lifecycle.rs` |
| `exofs/posix_bridge/` | POSIX/VFS translation layer: `bridge.rs`, `inode_emulation.rs`, `fcntl_lock.rs`, `mmap.rs`, `vfs_compat/` (`directory`, `fd_table`, `helpers`, `ops`, `persist`, `types`, `tests`) |
| `exofs/syscall/` | Native ExoFS syscall handlers & capability table: `dispatcher.rs`, `captable.rs`, `validation.rs`, `object_fd/` (`entry`, `flags`, `table`, `table_inner`, `tests`), `object_{create,open,read,write,delete,stat,store,set_meta}.rs`, `open_by_path.rs`, `path_resolve.rs`, `readdir.rs`, `relation_{create,query}.rs`, `snapshot_{create,mount}.rs`, `epoch_commit.rs`, `gc_trigger.rs`, `get_content_hash.rs` |
| `exofs/tests/` | Host/integration tests (`unit/`, `integration/tier_1..tier_6`, `test_bootstrap.rs`, `test_standard.rs`, `test_stress.rs`) gated by `#[cfg(test)]` |

> **Layout note vs. legacy `docs/kernel/fs/readme.md`:** There are **no** standalone `dedup/`, `compress/`, `snapshot/`, or `quota/` subdirectories under `kernel/src/fs/exofs/`. Deduplication and compression live in `exofs/storage/`; snapshots live in `exofs/epoch/epoch_snapshot.rs` and `exofs/syscall/snapshot_*.rs`; quota constants exist in `exofs/core/constants.rs` but there is no `exofs/quota/` module.

---

## Fixed On-Disk Layout (`exofs/core/constants.rs`)

| Offset | Region | Size |
|---|---|---|
| `0` | Primary SuperBlock (`SB_PRIMARY_OFFSET`) | `4 KiB` |
| `4 KiB` | Epoch Slot A (`EPOCH_SLOT_A_OFFSET`) | `4 KiB` |
| `8 KiB` | Epoch Slot B (`EPOCH_SLOT_B_OFFSET`) | `4 KiB` |
| `12 KiB` | Mirror SuperBlock (`SB_MIRROR_12K_OFFSET`) | `4 KiB` |
| `1 MiB` | General Heap (`HEAP_START_OFFSET`) — objects & blobs | remainder |
| `disk_size - 8 KiB` | Epoch Slot C (`EPOCH_SLOT_C_FROM_END`) | `4 KiB` |
| `disk_size - 4 KiB` | Final Mirror SuperBlock (`SB_MIRROR_END_FROM_END`) | `4 KiB` |

### Canonical On-Disk Magic Numbers

| Constant | Value | Meaning |
|---|---|---|
| `EXOFS_MAGIC` | `0x4558_4F46` | `"EXOF"` (SuperBlock) |
| `EPOCH_ROOT_MAGIC` | `0x4550_4F43` | `"EPOC"` (EpochRoot) |
| `OBJECT_HEADER_MAGIC` | `0x4558_4F42` | `"EXOB"` (aligned with `storage/object_writer.rs`) |
| `BLOB_HEADER_MAGIC` | `0x4558_424C` | `"EXBL"` (aligned with `storage/blob_writer.rs`) |
| `SNAPSHOT_RECORD_MAGIC` | `0x534E_4150` | `"SNAP"` |
| `RELATION_RECORD_MAGIC` | `0x5245_4C41` | `"RELA"` |
| `QUOTA_BLOCK_MAGIC` | `0x5155_4F54` | `"QUOT"` |
| `PATH_INDEX_MAGIC` | `0x5049_4458` | `"PIDX"` |
| `JOURNAL_PAGE_MAGIC` | `0x4A52_4E41` | `"JRNA"` |
| `EPOCH_COMMIT_SUMMARY_MAGIC` | `0x4543_4D53` | `"ECMS"` |
| `RECOVERY_SUPERBLOCK_MAGIC` | `0x4578_6F46_5300_CAFE` | Backup SuperBlock verification |

### Core On-Disk Sizes & Format

- Format version: `1.0` (`FORMAT_VERSION_MAJOR = 1`, `FORMAT_VERSION_MINOR = 0`).
- Block size: `4 KiB` (`BLOCK_SIZE = 4096`); blob alignment: `512 B`; critical struct alignment: `64 B`.
- On-disk headers: SuperBlock `128 B`, EpochSlot `64 B`, ObjectHeader `128 B`, BlobHeader `64 B`, SnapshotRecord `96 B`, EpochCommitSummary `32 B`.
- Checksums: CRC32C Castagnoli (`0x82F6_3B78`).

---

## Key Operational Limits & Object Classes

| Constant | Value | Description |
|---|---|---|
| `EPOCH_MAX_OBJECTS` | `500` | Max objects modified per epoch |
| `MAX_ACTIVE_EPOCHS` | `8` | Simultaneously active epoch ring slots |
| `MAX_OBJECTS_PER_VOLUME` | `1 << 48` | Max logical objects |
| `NAME_MAX` / `PATH_MAX` | `255` / `4096` | Path component / full path byte limits |
| `SYMLINK_MAX_DEPTH` | `40` | Loop protection |
| `PATH_INDEX_SPLIT_THRESHOLD` / `MERGE` | `8192` / `4096` | B-tree-like PathIndex split/merge thresholds |
| `PATH_CACHE_CAPACITY` | `10_000` | LRU dentry cache capacity |
| `DEDUP_CHUNK_SIZE_FIXED` / `STRIPE` | `4 KiB` / `64 KiB` | Deduplication chunk and CDC stripe sizes |
| `INLINE_DATA_MAX` | `512 B` | Max inline payload in `LogicalObject` (promotion threshold `128 B`) |
| `COMPRESS_MIN_SIZE` | `512 B` | Compression threshold (LZ4 / Zstd) |
| `GC_MIN_EPOCH_DELAY` | `2` epochs | Delay before physical blob deletion |
| `GC_MAX_GREY_QUEUE` | `1_000_000` | Max tri-color GC grey queue |
| `GC_FREE_THRESHOLD_PCT` | `20%` | Free-space threshold triggering GC |
| `MAX_RELATIONS_PER_OBJECT` | `256` | Object graph relation cap |
| `MAX_BLOB_BYTES` / `CODE` / `CONFIG` / `SECRET` / `PATHINDEX` / `RELATION` | `256 GiB` / `256 MiB` / `4 MiB` / `64 KiB` / `64 MiB` / `4 KiB` | Per-`ObjectKind` max sizes |

---

## Public Entrypoints & Invariants

- **Lifecycle (`exofs/mod.rs`):** `exofs_init`, `exofs_register_fs`, `exofs_shutdown`, `unlock_encrypted_volume`.
- **Hardware isolation:** All device/ISA-specific logic (VirtIO-Blk, ATA PIO, ramdisk, x86 clock/RNG/trace) stays in `fs/exofs_hal/`; `fs/exofs/` remains ISA-independent and interacts through `platform::ExofsPlatform`.
- **Crash safety & GC:** Updates commit atomically through rotating Epoch slots (`A`, `B`, `C`); physical blobs are only reclaimed by GC after at least `GC_MIN_EPOCH_DELAY` (`2`) epochs.
- **Lock ordering:** **Memory (1) → Scheduler (2) → Security (3) → IPC (4) → FS (5)** (`FS` is the highest lock level).
