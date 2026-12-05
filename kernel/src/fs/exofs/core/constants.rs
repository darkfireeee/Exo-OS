// kernel/src/fs/exofs/core/constants.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ExoFS constants — Magic numbers, fixed disk offsets, operational limits
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════

// ─────────────────────────────────────────────────────────────────────────────
// Magic numbers
// ─────────────────────────────────────────────────────────────────────────────

/// On-disk ExoFS magic: "EXOF" in little-endian u32.
pub const EXOFS_MAGIC: u32 = 0x45584F46;

/// On-disk EpochRoot magic: "EPOC" in little-endian u32.
pub const EPOCH_ROOT_MAGIC: u32 = 0x45504F43;

/// On-disk ObjectHeader magic.
///
/// FIX-AUDIT-V020-P2-1: this constant diverged from the actual writer/reader
/// (`storage/object_writer.rs:32` = `0x4558_4F42`), which are the source of truth
/// for the on-disk format — `object_reader.rs` imports `OBJECT_HEADER_MAGIC` FROM
/// `object_writer`, never from this module (this value was not consumed by
/// any reader, only re-exported). Old stale value `0x4F424A45`
/// aligned with the writer's canonical value to eliminate the footgun.
pub const OBJECT_HEADER_MAGIC: u32 = 0x4558_4F42;

// ─────────────────────────────────────────────────────────────────────────────
// Disk layout — FIXED offsets (immutable for compatibility)
// ─────────────────────────────────────────────────────────────────────────────

/// Primary SuperBlock offset (byte 0, size 4 KB).
pub const SB_PRIMARY_OFFSET: u64 = 0;

/// Epoch Slot A offset (byte 4 KB).
pub const EPOCH_SLOT_A_OFFSET: u64 = 4 * 1024;

/// Epoch Slot B offset (byte 8 KB).
pub const EPOCH_SLOT_B_OFFSET: u64 = 8 * 1024;

/// Mirror SuperBlock offset (byte 12 KB).
pub const SB_MIRROR_12K_OFFSET: u64 = 12 * 1024;

/// Start of general heap (blobs, objects): 1 MB.
pub const HEAP_START_OFFSET: u64 = 1 * 1024 * 1024;

/// Epoch Slot C: disk_size - 8 KB (computed dynamically from disk size).
pub const EPOCH_SLOT_C_FROM_END: u64 = 8 * 1024;

/// Final mirror SuperBlock: disk_size - 4 KB.
pub const SB_MIRROR_END_FROM_END: u64 = 4 * 1024;

/// EpochSlot region size in bytes (4 KB).
pub const EPOCH_SLOT_SIZE: u64 = 4 * 1024;

/// On-disk SuperBlock size in bytes (4 KB, page-aligned).
pub const SUPERBLOCK_SIZE: u64 = 4 * 1024;

// ─────────────────────────────────────────────────────────────────────────────
// Operational limits
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of objects modifiable in a single Epoch (rule EPOCH-05).
pub const EPOCH_MAX_OBJECTS: usize = 500;

/// Maximum symlink resolution depth (rule RECUR-01 / symlink.rs).
pub const SYMLINK_MAX_DEPTH: usize = 40;

/// Maximum length of a path component in bytes.
pub const NAME_MAX: usize = 255;

/// Maximum length of a full path in bytes.
pub const PATH_MAX: usize = 4096;

/// Number of PathIndex entries before automatic split (rule PATH-04).
pub const PATH_INDEX_SPLIT_THRESHOLD: usize = 8192;

/// Minimum number of PathIndex entries after merge.
pub const PATH_INDEX_MERGE_THRESHOLD: usize = 4096;

/// Fixed chunk size for deduplication.
pub const DEDUP_CHUNK_SIZE_FIXED: usize = 4 * 1024;

/// Maximum inline data size in a LogicalObject.
pub const INLINE_DATA_MAX: usize = 512;

/// Minimum GC delay in epochs before actual P-Blob deletion.
pub const GC_MIN_EPOCH_DELAY: u64 = 2;

/// Maximum size of the GC grey queue (rule GC-03).
pub const GC_MAX_GREY_QUEUE: usize = 1_000_000;

/// GC free space threshold for automatic trigger (20%).
pub const GC_FREE_THRESHOLD_PCT: u64 = 20;

/// GC timer interval (seconds).
pub const GC_TIMER_INTERVAL_SECS: u64 = 60;

/// Writeback timer interval (milliseconds).
pub const WRITEBACK_INTERVAL_MS: u64 = 1;

/// LRU path cache capacity (dentries).
pub const PATH_CACHE_CAPACITY: usize = 10_000;

/// Minimum size for compression (rule compress_threshold.rs).
pub const COMPRESS_MIN_SIZE: usize = 512;

/// On-disk structure alignment.
pub const DISK_STRUCT_ALIGN: u64 = 64;

/// Storage block size (4 KB).
pub const BLOCK_SIZE: u64 = 4 * 1024;

/// ExoFS format major version.
pub const FORMAT_VERSION_MAJOR: u16 = 1;

/// ExoFS format minor version.
pub const FORMAT_VERSION_MINOR: u16 = 0;

// ─────────────────────────────────────────────────────────────────────────────
// Additional magic numbers
// ─────────────────────────────────────────────────────────────────────────────

/// On-disk SnapshotRecord magic: "SNAP".
pub const SNAPSHOT_RECORD_MAGIC: u32 = 0x534E4150;

/// On-disk BlobHeader magic.
///
/// FIX-AUDIT-V020-P2-1: same as OBJECT_HEADER_MAGIC — the actual format value
/// is the writer's (`storage/blob_writer.rs:32` = `0x4558_424C`), imported
/// by `blob_reader.rs` FROM `blob_writer`. This definition was not consumed
/// by any reader. Old stale value `0x424C4F42` aligned with the canonical one.
/// Note: `recovery/fsck_phase2.rs` uses a distinct u64 magic ("EXOBLHDR") for
/// a different on-disk structure — this is not a divergence of the same field.
pub const BLOB_HEADER_MAGIC: u32 = 0x4558_424C;

/// On-disk RelationRecord magic: "RELA".
pub const RELATION_RECORD_MAGIC: u32 = 0x52454C41;

/// On-disk QuotaBlock magic: "QUOT".
pub const QUOTA_BLOCK_MAGIC: u32 = 0x51554F54;

/// On-disk PathIndexNode magic: "PIDX".
pub const PATH_INDEX_MAGIC: u32 = 0x50494458;

/// On-disk journal page magic: "JRNA".
pub const JOURNAL_PAGE_MAGIC: u32 = 0x4A524E41;

/// On-disk EpochCommitSummary magic: "ECMS".
pub const EPOCH_COMMIT_SUMMARY_MAGIC: u32 = 0x45434D53;

// ─────────────────────────────────────────────────────────────────────────────
// On-disk structure sizes (rule ONDISK-01)
// ─────────────────────────────────────────────────────────────────────────────

/// On-disk SuperBlock size in bytes.
pub const SUPERBLOCK_ONDISK_SIZE: usize = 128;

/// On-disk EpochSlot size in bytes.
pub const EPOCH_SLOT_ONDISK_SIZE: usize = 64;

/// On-disk ObjectHeader size in bytes.
pub const OBJECT_HEADER_ONDISK_SIZE: usize = 128;

/// On-disk BlobHeader size in bytes.
pub const BLOB_HEADER_ONDISK_SIZE: usize = 64;

/// On-disk SnapshotRecord size in bytes.
pub const SNAPSHOT_RECORD_ONDISK_SIZE: usize = 96;

/// On-disk EpochCommitSummary size in bytes.
pub const EPOCH_COMMIT_SUMMARY_ONDISK_SIZE: usize = 32;

// ─────────────────────────────────────────────────────────────────────────────
// ExoFS capacity limits
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of objects per ExoFS volume (2^48 ≈ 281 trillion).
pub const MAX_OBJECTS_PER_VOLUME: u64 = 1u64 << 48;

/// Maximum number of snapshots per volume.
pub const MAX_SNAPSHOTS: u64 = 65_536;

/// Maximum number of simultaneously active epochs (ring buffer).
pub const MAX_ACTIVE_EPOCHS: u64 = 8;

/// Maximum number of relations per object (rule REL-05).
pub const MAX_RELATIONS_PER_OBJECT: usize = 256;

/// Maximum length of a snapshot name (UTF-8).
pub const SNAPSHOT_NAME_MAX: usize = 128;

/// Maximum size of a quota attribute (value).
pub const QUOTA_VALUE_MAX: u64 = u64::MAX / 2;

/// Maximum number of extents per object before compaction.
pub const MAX_EXTENTS_PER_OBJECT: usize = 4096;

// ─────────────────────────────────────────────────────────────────────────────
// Alignment and granularity constants
// ─────────────────────────────────────────────────────────────────────────────

/// Blob alignment on disk (512 bytes for NVMe/SSD).
pub const BLOB_DISK_ALIGN: u64 = 512;

/// Critical on-disk structure alignment (cache line = 64 bytes).
pub const CRITICAL_STRUCT_ALIGN: u64 = 64;

/// CPU cache line size (for hot-path struct padding).
pub const CACHE_LINE_SIZE: usize = 64;

/// Kernel memory page size (4 KiB).
pub const PAGE_SIZE: usize = 4096;

/// Minimum disk allocation granularity (1 block = 4 KiB).
pub const MIN_ALLOC_GRANULARITY: u64 = BLOCK_SIZE;

/// Deduplication stripe size (64 KiB for CDC).
pub const DEDUP_STRIPE_SIZE: usize = 64 * 1024;

// ─────────────────────────────────────────────────────────────────────────────
// Timeouts and operational delays
// ─────────────────────────────────────────────────────────────────────────────

/// Epoch commit timeout in milliseconds before marking it ABORTED.
pub const EPOCH_COMMIT_TIMEOUT_MS: u64 = 5_000;

/// Maximum delay before forced writeback of a dirty object (in ms).
pub const DIRTY_EXPIRE_MS: u64 = 30_000;

/// Snapshot retention delay before GC eligibility (in epochs).
pub const SNAPSHOT_MIN_RETENTION_EPOCHS: u64 = 10;

/// Online integrity verification interval (in seconds).
pub const ONLINE_VERIFY_INTERVAL_SECS: u64 = 3600;

// ─────────────────────────────────────────────────────────────────────────────
// CRC32C and checksum constants
// ─────────────────────────────────────────────────────────────────────────────

/// CRC32C Castagnoli polynomial (re-exported for documentation).
pub const CRC32C_POLY: u32 = 0x82F63B78;

/// CRC32C value of an empty buffer (utility: testing).
pub const CRC32C_EMPTY: u32 = 0x0000_0000;

// ─────────────────────────────────────────────────────────────────────────────
// Compression constants
// ─────────────────────────────────────────────────────────────────────────────

/// Header magic for an ExoFS LZ4 compressed block.
pub const COMPRESS_MAGIC_LZ4: u32 = 0x4C5A3400; // "LZ4\0"

/// Header magic for an ExoFS Zstd compressed block.
pub const COMPRESS_MAGIC_ZSTD: u32 = 0x5A535444; // "ZSTD"

/// Minimum compression ratio to store the compressed block (%).
/// Below this: store raw data.
pub const COMPRESS_MIN_RATIO_PCT: u64 = 10;

// ─────────────────────────────────────────────────────────────────────────────
// Security constants
// ─────────────────────────────────────────────────────────────────────────────

/// AES-256 encryption key length in bytes.
pub const ENCRYPTION_KEY_SIZE: usize = 32;

/// AES-GCM nonce length in bytes.
pub const ENCRYPTION_NONCE_SIZE: usize = 12;

/// AES-GCM authentication tag length in bytes.
pub const ENCRYPTION_TAG_SIZE: usize = 16;

/// Key derivation salt length (HKDF) in bytes.
pub const KDF_SALT_SIZE: usize = 32;

// ─────────────────────────────────────────────────────────────────────────────
// Class1 / Class2 ObjectId constants
// ─────────────────────────────────────────────────────────────────────────────

/// Class 2 ObjectId marker: leading 2 bytes = 0xFFFF.
pub const CLASS2_MARKER: u16 = 0xFFFF;

/// Offset within ObjectId[32] where the Class2 u64 counter is stored (bytes 2..10).
pub const CLASS2_COUNTER_OFFSET: usize = 2;

/// Length of the Class2 counter inside the ObjectId.
pub const CLASS2_COUNTER_LEN: usize = 8;

// ─────────────────────────────────────────────────────────────────────────────
// Storage tiers
// ─────────────────────────────────────────────────────────────────────────────

/// Identifier for the "hot" tier — NVMe SSD, frequent access.
pub const TIER_HOT: u8 = 0;
/// Identifier for the "warm" tier — SATA SSD / fast HDD, moderate access.
pub const TIER_WARM: u8 = 1;
/// Identifier for the "cold" tier — HDD / object storage, rare access.
pub const TIER_COLD: u8 = 2;

/// Maximum allowed latency for the HOT tier (microseconds).
pub const TIER_HOT_MAX_LATENCY_US: u64 = 100;
/// Maximum allowed latency for the WARM tier (microseconds).
pub const TIER_WARM_MAX_LATENCY_US: u64 = 1_000;
/// Maximum allowed latency for the COLD tier (microseconds).
pub const TIER_COLD_MAX_LATENCY_US: u64 = 10_000;

/// Number of storage tiers in the system.
pub const TIER_COUNT: usize = 3;

// ─────────────────────────────────────────────────────────────────────────────
// Compression
// ─────────────────────────────────────────────────────────────────────────────

/// Minimum acceptable compression ratio expressed in percent ×10.
///
/// Below this threshold (e.g., 950 = compression < 5%), compression
/// is not applied (unnecessary CPU overhead).
pub const COMPRESS_MIN_GAIN_PCT10: u64 = 950;

/// Minimum block size to trigger compression (bytes).
pub const COMPRESS_MIN_BLOCK_BYTES: u64 = 4096;

/// Default LZ4 compression level (1 = fastest, 16 = best compression).
pub const COMPRESS_LZ4_LEVEL_DEFAULT: u8 = 3;

/// Default Zstd compression level (1..22).
pub const COMPRESS_ZSTD_LEVEL_DEFAULT: u8 = 3;

// ─────────────────────────────────────────────────────────────────────────────
// GC pressure thresholds
// ─────────────────────────────────────────────────────────────────────────────

/// GC "medium" pressure threshold: number of pending blobs.
pub const GC_PRESSURE_MEDIUM_BLOBS: u64 = 25;
/// GC "high" pressure threshold.
pub const GC_PRESSURE_HIGH_BLOBS: u64 = 100;
/// GC "critical" pressure threshold — immediate GC mandatory.
pub const GC_PRESSURE_CRITICAL_BLOBS: u64 = 500;

/// Minimum delay between two GC passes (seconds).
/// Alias of `GC_MIN_EPOCH_DELAY` — use the canonical constant.
#[deprecated(note = "Utiliser GC_MIN_EPOCH_DELAY — doublon supprimé (RÈGLE CONST-01)")]
pub const GC_MIN_EPOCH_DELAY_SECS: u64 = GC_MIN_EPOCH_DELAY;

// ─────────────────────────────────────────────────────────────────────────────
// Size limits per ObjectKind
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum size for a BLOB object (256 GiB).
pub const MAX_BLOB_BYTES: u64 = 256 * 1024 * 1024 * 1024;

/// Maximum size for a CODE object (256 MiB).
pub const MAX_CODE_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum size for a CONFIG object (4 MiB).
pub const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum size for a SECRET object (64 KiB).
pub const MAX_SECRET_BYTES: u64 = 64 * 1024;

/// Maximum size for a PATHINDEX object (64 MiB).
pub const MAX_PATHINDEX_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum size for a RELATION object (4 KiB).
pub const MAX_RELATION_BYTES: u64 = 4096;

// ─────────────────────────────────────────────────────────────────────────────
// Extent limits per ObjectKind
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of extents for a BLOB object.
pub const MAX_BLOB_EXTENTS: u32 = 65536;
/// Maximum number of extents for a CODE object.
pub const MAX_CODE_EXTENTS: u32 = 8192;
/// Maximum number of extents for a CONFIG object.
pub const MAX_CONFIG_EXTENTS: u32 = 256;
/// Maximum number of extents for a SECRET object.
pub const MAX_SECRET_EXTENTS: u32 = 16;
/// Maximum number of extents for a PATHINDEX object.
pub const MAX_PATHINDEX_EXTENTS: u32 = 4096;
/// Maximum number of extents for a RELATION object.
pub const MAX_RELATION_EXTENTS: u32 = 1;

// ─────────────────────────────────────────────────────────────────────────────
// NUMA
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of supported NUMA nodes.
pub const NUMA_NODE_MAX: u32 = 8;

/// Local NUMA affinity policy (allocate on the caller's current node).
pub const NUMA_AFFINITY_LOCAL: u8 = 0;

/// Remote/any NUMA affinity policy (allocate on any node).
pub const NUMA_AFFINITY_ANY: u8 = 1;

/// Interleaved NUMA affinity policy (distribute across all nodes).
pub const NUMA_AFFINITY_INTERLEAVED: u8 = 2;

/// Estimated overhead (pct ×10) due to cross-node NUMA traffic.
pub const NUMA_REMOTE_OVERHEAD_PCT10: u64 = 300; // 30 %

// ─────────────────────────────────────────────────────────────────────────────
// Audit log
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of entries in the in-RAM audit ring buffer.
pub const AUDIT_RING_SIZE: usize = 1024;

/// Size in bytes of an audit entry (must match RightsAuditEntry).
pub const AUDIT_ENTRY_SIZE: usize = 24;

/// On-disk ExoFS audit log identification magic.
pub const AUDIT_LOG_MAGIC: u64 = 0x4558_4F41_5544_0001;

// ─────────────────────────────────────────────────────────────────────────────
// Network export / ExoAR archive
// ─────────────────────────────────────────────────────────────────────────────

/// Magic number of an ExoAR archive ("EXOAR\x00\x00\x01").
pub const EXOAR_MAGIC: u64 = 0x4558_4F41_5200_0001;

/// Maximum size of a chunk in an ExoAR archive (4 MiB).
pub const EXOAR_MAX_CHUNK_BYTES: u64 = 4 * 1024 * 1024;

/// Current ExoAR archive format version.
pub const EXOAR_FORMAT_VERSION: u32 = 1;

/// ExoAR header size (fixed, uncompressed).
pub const EXOAR_HEADER_SIZE: u32 = 128;

// ─────────────────────────────────────────────────────────────────────────────
// Recovery / fsck
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of automatic recovery attempts for a corrupted block.
pub const RECOVERY_MAX_RETRIES: u32 = 3;

/// Maximum number of checksum errors tolerated before switching FS to read-only.
pub const RECOVERY_CHECKSUM_LIMIT: u32 = 16;

/// Magic value verified in backup superblocks.
pub const RECOVERY_SUPERBLOCK_MAGIC: u64 = 0x4578_6F46_5300_CAFE;

/// Delay between two automatic recovery attempts (milliseconds).
pub const RECOVERY_RETRY_DELAY_MS: u64 = 100;

// ─────────────────────────────────────────────────────────────────────────────
// Snapshots and CoW
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of simultaneously active snapshots on a single volume.
pub const SNAPSHOT_MAX_COUNT: u32 = 256;

/// Maximum number of retained epochs for snapshots.
pub const SNAPSHOT_MAX_RETAINED_EPOCHS: u64 = 64;

/// Minimum object size to qualify for partial-extent CoW (4 KiB).
pub const COW_PARTIAL_EXTENT_MIN_BYTES: u64 = 4096;

/// Maximum estimated overhead (pct ×10) accepted for inline CoW.
/// Beyond this, fall back to FullCopy or Deferred.
pub const COW_INLINE_MAX_OVERHEAD_PCT10: u64 = 150; // 15 %

// ─────────────────────────────────────────────────────────────────────────────
// RefCount / internal GC
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum refcount value before saturation (further creations are refused).
pub const REF_COUNT_MAX: u64 = u64::MAX - 1;

/// Sentinel value indicating an object is being deleted.
pub const REF_COUNT_DYING: u64 = u64::MAX;

/// Maximum number of blobs waiting for GC in the queue.
pub const GC_QUEUE_MAX_BLOBS: u32 = 65536;

// ─────────────────────────────────────────────────────────────────────────────
// Inline data limits
// ─────────────────────────────────────────────────────────────────────────────

/// Alias of `INLINE_DATA_MAX` for object metadata compatibility.
/// RULE CONST-01: a single canonical value — always use `INLINE_DATA_MAX`.
#[deprecated(note = "Utiliser INLINE_DATA_MAX (= 512) — cette constante était incohérente")]
pub const INLINE_DATA_MAX_BYTES: usize = INLINE_DATA_MAX;

/// Inline-to-extent promotion threshold: if data exceeds this threshold,
/// it is moved to a dedicated extent.
pub const INLINE_PROMOTION_THRESHOLD: usize = 128;

// ─────────────────────────────────────────────────────────────────────────────
// Internal component identifiers
// ─────────────────────────────────────────────────────────────────────────────

/// ExoFS layer identifier in kernel traces.
pub const EXOFS_COMPONENT_ID: u32 = 0xE307_0001;

/// IPC protocol version between userspace and the FS.
pub const EXOFS_IPC_VERSION: u32 = 1;

/// ASCII prefix of ExoFS log entries (4 bytes -> u32 LE).
pub const EXOFS_LOG_PREFIX: u32 = 0x4578_4F46; // "ExOF"

// ─────────────────────────────────────────────────────────────────────────────
// Writeback watermarks
// ─────────────────────────────────────────────────────────────────────────────

/// Writeback low watermark: if the number of dirty pages drops below this,
/// writeback can stop.
pub const WRITEBACK_LOW_WATERMARK_PAGES: u64 = 64;

/// Writeback high watermark: above this, a forced pass is triggered.
pub const WRITEBACK_HIGH_WATERMARK_PAGES: u64 = 512;

/// Default periodic writeback interval (milliseconds).
pub const WRITEBACK_DEFAULT_INTERVAL_MS: u64 = 500;
