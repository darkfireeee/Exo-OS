// kernel/src/fs/exofs/core/config.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Config — ExoFS boot-time parameters (cache sizes, GC thresholds, profiles)
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// This structure is initialized at mount time from mount options
// and default constants. It is immutable afterwards.

use crate::fs::exofs::core::error::ExofsError;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// ExoFS runtime configuration — set at mount time, immutable afterwards.
pub struct ExofsConfig {
    // ── Caches ───────────────────────────────────────────────────────────────
    /// Logical object cache size (in number of entries).
    pub object_cache_size: AtomicUsize,
    /// Physical blob cache size (in number of entries).
    pub blob_cache_size: AtomicUsize,
    /// Dentry path cache size (in number of entries).
    pub path_cache_size: AtomicUsize,
    /// Extent cache size (in number of entries).
    pub extent_cache_size: AtomicUsize,

    // ── GC ───────────────────────────────────────────────────────────────────
    /// GC free space threshold in % (triggers GC if free < threshold).
    pub gc_free_threshold_pct: AtomicU64,
    /// GC timer interval in seconds.
    pub gc_timer_secs: AtomicU64,
    /// Minimum delay between deduplication and GC in epochs.
    pub gc_min_epoch_delay: AtomicU64,
    /// Maximum number of GC objects per cycle (avoids latency spikes).
    pub gc_max_objects_per_cycle: AtomicU64,

    // ── Writeback ────────────────────────────────────────────────────────────
    /// Writeback interval in milliseconds.
    pub writeback_interval_ms: AtomicU64,
    /// Maximum number of dirty objects before forced writeback.
    pub writeback_dirty_max: AtomicUsize,

    // ── Compression ──────────────────────────────────────────────────────────
    /// Minimum size to enable compression (in bytes).
    pub compress_min_size: AtomicUsize,
    /// Compression level (1 = fast, 9 = best ratio).
    pub compress_level: AtomicUsize,

    // ── Deduplication ────────────────────────────────────────────────────────
    /// Minimum size for deduplication (in bytes).
    pub dedup_min_size: AtomicUsize,

    // ── I/O ──────────────────────────────────────────────────────────────────
    /// I/O request queue depth.
    pub io_queue_depth: AtomicUsize,
    /// Readahead buffer size (bytes, 0 = disabled).
    pub readahead_size: AtomicU64,

    // ── Security ─────────────────────────────────────────────────────────────
    /// True if checksums are systematically verified on read.
    pub verify_checksums_on_read: AtomicUsize, // 0 = false, 1 = true
    /// True if encryption is required for Secret blobs.
    pub require_encryption_for_secrets: AtomicUsize,
}

impl ExofsConfig {
    /// Creates a configuration with balanced default values.
    pub const fn default_config() -> Self {
        Self {
            object_cache_size: AtomicUsize::new(4096),
            blob_cache_size: AtomicUsize::new(8192),
            path_cache_size: AtomicUsize::new(10_000),
            extent_cache_size: AtomicUsize::new(4096),
            gc_free_threshold_pct: AtomicU64::new(20),
            gc_timer_secs: AtomicU64::new(60),
            gc_min_epoch_delay: AtomicU64::new(2),
            gc_max_objects_per_cycle: AtomicU64::new(1000),
            writeback_interval_ms: AtomicU64::new(1),
            writeback_dirty_max: AtomicUsize::new(500),
            compress_min_size: AtomicUsize::new(512),
            compress_level: AtomicUsize::new(3),
            dedup_min_size: AtomicUsize::new(4096),
            io_queue_depth: AtomicUsize::new(32),
            readahead_size: AtomicU64::new(131_072), // 128 KiB
            verify_checksums_on_read: AtomicUsize::new(1),
            require_encryption_for_secrets: AtomicUsize::new(1),
        }
    }

    // ── Accessors ─────────────────────────────────────────────────────────────

    #[inline]
    pub fn object_cache_size(&self) -> usize {
        self.object_cache_size.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn blob_cache_size(&self) -> usize {
        self.blob_cache_size.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn path_cache_size(&self) -> usize {
        self.path_cache_size.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn extent_cache_size(&self) -> usize {
        self.extent_cache_size.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn gc_free_threshold_pct(&self) -> u64 {
        self.gc_free_threshold_pct.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn gc_timer_secs(&self) -> u64 {
        self.gc_timer_secs.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn gc_min_epoch_delay(&self) -> u64 {
        self.gc_min_epoch_delay.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn gc_max_objects_per_cycle(&self) -> u64 {
        self.gc_max_objects_per_cycle.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn writeback_interval_ms(&self) -> u64 {
        self.writeback_interval_ms.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn writeback_dirty_max(&self) -> usize {
        self.writeback_dirty_max.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn compress_min_size(&self) -> usize {
        self.compress_min_size.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn compress_level(&self) -> usize {
        self.compress_level.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn dedup_min_size(&self) -> usize {
        self.dedup_min_size.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn io_queue_depth(&self) -> usize {
        self.io_queue_depth.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn readahead_size(&self) -> u64 {
        self.readahead_size.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn verify_checksums(&self) -> bool {
        self.verify_checksums_on_read.load(Ordering::Relaxed) != 0
    }
    #[inline]
    pub fn require_encryption_for_secrets(&self) -> bool {
        self.require_encryption_for_secrets.load(Ordering::Relaxed) != 0
    }

    // ── Setters ────────────────────────────────────────────────────────────────

    pub fn set_object_cache_size(&self, n: usize) {
        self.object_cache_size.store(n, Ordering::Relaxed);
    }
    pub fn set_blob_cache_size(&self, n: usize) {
        self.blob_cache_size.store(n, Ordering::Relaxed);
    }
    pub fn set_path_cache_size(&self, n: usize) {
        self.path_cache_size.store(n, Ordering::Relaxed);
    }
    pub fn set_gc_timer_secs(&self, n: u64) {
        self.gc_timer_secs.store(n, Ordering::Relaxed);
    }
    pub fn set_gc_free_threshold_pct(&self, n: u64) {
        self.gc_free_threshold_pct.store(n, Ordering::Relaxed);
    }
    pub fn set_writeback_interval_ms(&self, n: u64) {
        self.writeback_interval_ms.store(n, Ordering::Relaxed);
    }
    pub fn set_compress_level(&self, n: usize) {
        self.compress_level.store(n, Ordering::Relaxed);
    }
    pub fn set_readahead_size(&self, n: u64) {
        self.readahead_size.store(n, Ordering::Relaxed);
    }

    /// Validates the configuration — returns an error if any parameter is out of bounds.
    pub fn validate(&self) -> Result<(), ExofsError> {
        let gc_pct = self.gc_free_threshold_pct();
        if gc_pct == 0 || gc_pct >= 100 {
            return Err(ExofsError::InvalidArgument);
        }
        let compress_lvl = self.compress_level();
        if compress_lvl < 1 || compress_lvl > 9 {
            return Err(ExofsError::InvalidArgument);
        }
        let io_depth = self.io_queue_depth();
        if io_depth == 0 || io_depth > 1024 {
            return Err(ExofsError::InvalidArgument);
        }
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Configuration profiles
// ─────────────────────────────────────────────────────────────────────────────

/// ExoFS configuration profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigProfile {
    /// Balanced profile — default.
    Balanced,
    /// Performance profile — large caches, less frequent GC, no checksum verification.
    Performance,
    /// Safety profile — systematic checksums, encryption required, aggressive GC.
    Safety,
    /// Dev/test profile — GC disabled, small caches.
    Development,
}

impl ConfigProfile {
    /// Applies the profile to the configuration.
    pub fn apply(&self, cfg: &ExofsConfig) {
        match self {
            ConfigProfile::Balanced => {
                // Already uses default values.
            }
            ConfigProfile::Performance => {
                cfg.set_object_cache_size(16_384);
                cfg.set_blob_cache_size(32_768);
                cfg.set_path_cache_size(50_000);
                cfg.set_gc_timer_secs(300);
                cfg.set_gc_free_threshold_pct(10);
                cfg.set_writeback_interval_ms(5);
                cfg.set_readahead_size(1_048_576); // 1 MiB
                cfg.verify_checksums_on_read.store(0, Ordering::Relaxed);
            }
            ConfigProfile::Safety => {
                cfg.set_object_cache_size(2048);
                cfg.set_blob_cache_size(4096);
                cfg.set_gc_timer_secs(30);
                cfg.set_gc_free_threshold_pct(30);
                cfg.set_writeback_interval_ms(1);
                cfg.verify_checksums_on_read.store(1, Ordering::Relaxed);
                cfg.require_encryption_for_secrets
                    .store(1, Ordering::Relaxed);
                cfg.set_compress_level(6);
            }
            ConfigProfile::Development => {
                cfg.set_object_cache_size(256);
                cfg.set_blob_cache_size(512);
                cfg.set_path_cache_size(1000);
                cfg.set_gc_timer_secs(3600);
                cfg.set_gc_free_threshold_pct(5);
                cfg.set_readahead_size(0); // no readahead
                cfg.verify_checksums_on_read.store(1, Ordering::Relaxed);
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// MountOptions — parsed mount options
// ─────────────────────────────────────────────────────────────────────────────

/// ExoFS mount options (parsed from kernel command line).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MountOptions {
    /// Read-only mount.
    pub read_only: bool,
    /// Degraded mode (mount despite minor corruption).
    pub degraded: bool,
    /// Configuration profile to apply.
    pub profile: Option<ConfigProfile>,
    /// Disables automatic GC.
    pub no_gc: bool,
    /// Disables deduplication.
    pub no_dedup: bool,
    /// Disables compression.
    pub no_compress: bool,
    /// Enables debug mode.
    pub debug: bool,
    /// Object cache size override (0 = use profile).
    pub object_cache_override: usize,
    /// Readahead size override in bytes (0 = profile).
    pub readahead_override: u64,
}

impl MountOptions {
    /// Default mount options (read-write, balanced profile).
    pub const DEFAULT: Self = Self {
        read_only: false,
        degraded: false,
        profile: None,
        no_gc: false,
        no_dedup: false,
        no_compress: false,
        debug: false,
        object_cache_override: 0,
        readahead_override: 0,
    };

    /// Read-only mount options.
    pub const READ_ONLY: Self = Self {
        read_only: true,
        ..Self::DEFAULT
    };

    /// Applies these options to the global configuration.
    pub fn apply(&self, cfg: &ExofsConfig) {
        // Profile first (sets base values).
        if let Some(profile) = self.profile {
            profile.apply(cfg);
        }
        // Specific overrides.
        if self.object_cache_override > 0 {
            cfg.set_object_cache_size(self.object_cache_override);
        }
        if self.readahead_override > 0 {
            cfg.set_readahead_size(self.readahead_override);
        }
        if self.no_gc {
            cfg.set_gc_timer_secs(u64::MAX);
        }
    }

    /// Returns an error if options are inconsistent.
    pub fn validate(&self) -> Result<(), ExofsError> {
        // In read-only mode, write options are irrelevant
        // but not invalid — ignore them silently.
        Ok(())
    }
}

/// Global ExoFS configuration — initialized at mount time.
pub static EXOFS_CONFIG: ExofsConfig = ExofsConfig::default_config();

// ─────────────────────────────────────────────────────────────────────────────
// ConfigUpdate — configuration delta for hot-reload
// ─────────────────────────────────────────────────────────────────────────────

/// Fields modifiable via hot-reload (without unmounting).
///
/// Each variant corresponds to an `ExofsConfig` parameter that can be
/// updated live without impacting the integrity of the mounted volume.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ConfigUpdate {
    ObjectCacheSize(usize),
    BlobCacheSize(usize),
    PathCacheSize(usize),
    GcFreeThresholdPct(u64),
    GcTimerSecs(u64),
    GcMinEpochDelay(u64),
    WritebackIntervalMs(u64),
    CompressMinSize(usize),
    DedupMinSize(usize),
}

impl ExofsConfig {
    /// Applies a `ConfigUpdate` live (atomic store Relaxed -> Release for visibility).
    ///
    /// Updates are atomic: no inconsistency window between
    /// reader and writer.
    pub fn apply_update(&self, update: ConfigUpdate) {
        match update {
            ConfigUpdate::ObjectCacheSize(v) => self.object_cache_size.store(v, Ordering::Release),
            ConfigUpdate::BlobCacheSize(v) => self.blob_cache_size.store(v, Ordering::Release),
            ConfigUpdate::PathCacheSize(v) => self.path_cache_size.store(v, Ordering::Release),
            ConfigUpdate::GcFreeThresholdPct(v) => {
                self.gc_free_threshold_pct.store(v, Ordering::Release)
            }
            ConfigUpdate::GcTimerSecs(v) => self.gc_timer_secs.store(v, Ordering::Release),
            ConfigUpdate::GcMinEpochDelay(v) => self.gc_min_epoch_delay.store(v, Ordering::Release),
            ConfigUpdate::WritebackIntervalMs(v) => {
                self.writeback_interval_ms.store(v, Ordering::Release)
            }
            ConfigUpdate::CompressMinSize(v) => self.compress_min_size.store(v, Ordering::Release),
            ConfigUpdate::DedupMinSize(v) => self.dedup_min_size.store(v, Ordering::Release),
        }
    }

    /// Applies a batch of updates.
    ///
    /// All updates are applied sequentially.
    /// If validation of an entry fails, already-applied entries
    /// are kept (no rollback) — caller must validate beforehand.
    pub fn apply_updates(&self, updates: &[ConfigUpdate]) {
        for &u in updates {
            self.apply_update(u);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ConfigBuilder — fluent construction of a mount configuration
// ─────────────────────────────────────────────────────────────────────────────

/// Intermediate state to build a configuration before mounting.
///
/// Unlike `ExofsConfig` (atomic, static), `ConfigBuilder` is
/// entirely stack-allocated and lock-free. It is used before mounting,
/// then applied to `EXOFS_CONFIG` via `ConfigBuilder::apply_to()`.
#[derive(Copy, Clone, Debug)]
pub struct ConfigBuilder {
    object_cache_size: usize,
    blob_cache_size: usize,
    path_cache_size: usize,
    gc_free_threshold_pct: u64,
    gc_timer_secs: u64,
    gc_min_epoch_delay: u64,
    writeback_interval_ms: u64,
    compress_min_size: usize,
    dedup_min_size: usize,
}

impl ConfigBuilder {
    /// Starts from the default configuration.
    pub const fn new() -> Self {
        Self {
            object_cache_size: 4096,
            blob_cache_size: 8192,
            path_cache_size: 2048,
            gc_free_threshold_pct: 20,
            gc_timer_secs: 30,
            gc_min_epoch_delay: 2,
            writeback_interval_ms: 500,
            compress_min_size: 4096,
            dedup_min_size: 4096,
        }
    }

    pub const fn object_cache_size(mut self, v: usize) -> Self {
        self.object_cache_size = v;
        self
    }
    pub const fn blob_cache_size(mut self, v: usize) -> Self {
        self.blob_cache_size = v;
        self
    }
    pub const fn path_cache_size(mut self, v: usize) -> Self {
        self.path_cache_size = v;
        self
    }
    pub const fn gc_free_threshold_pct(mut self, v: u64) -> Self {
        self.gc_free_threshold_pct = v;
        self
    }
    pub const fn gc_timer_secs(mut self, v: u64) -> Self {
        self.gc_timer_secs = v;
        self
    }
    pub const fn gc_min_epoch_delay(mut self, v: u64) -> Self {
        self.gc_min_epoch_delay = v;
        self
    }
    pub const fn writeback_interval_ms(mut self, v: u64) -> Self {
        self.writeback_interval_ms = v;
        self
    }
    pub const fn compress_min_size(mut self, v: usize) -> Self {
        self.compress_min_size = v;
        self
    }
    pub const fn dedup_min_size(mut self, v: usize) -> Self {
        self.dedup_min_size = v;
        self
    }

    /// Validates internal consistency.
    ///
    /// Returns `Ok(())` if all parameters are within acceptable ranges,
    /// or an error description if there is an issue.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.object_cache_size == 0 {
            return Err("object_cache_size ne peut pas être nul");
        }
        if self.blob_cache_size == 0 {
            return Err("blob_cache_size ne peut pas être nul");
        }
        if self.gc_free_threshold_pct > 95 {
            return Err("gc_free_threshold_pct doit être ≤ 95");
        }
        if self.gc_timer_secs == 0 {
            return Err("gc_timer_secs ne peut pas être nul");
        }
        if self.writeback_interval_ms == 0 {
            return Err("writeback_interval_ms ne peut pas être nul");
        }
        Ok(())
    }

    /// Applies the configuration to an existing `ExofsConfig`.
    pub fn apply_to(&self, cfg: &ExofsConfig) {
        cfg.apply_updates(&[
            ConfigUpdate::ObjectCacheSize(self.object_cache_size),
            ConfigUpdate::BlobCacheSize(self.blob_cache_size),
            ConfigUpdate::PathCacheSize(self.path_cache_size),
            ConfigUpdate::GcFreeThresholdPct(self.gc_free_threshold_pct),
            ConfigUpdate::GcTimerSecs(self.gc_timer_secs),
            ConfigUpdate::GcMinEpochDelay(self.gc_min_epoch_delay),
            ConfigUpdate::WritebackIntervalMs(self.writeback_interval_ms),
            ConfigUpdate::CompressMinSize(self.compress_min_size),
            ConfigUpdate::DedupMinSize(self.dedup_min_size),
        ]);
    }
}

impl Default for ConfigBuilder {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ConfigSnapshot — non-atomic snapshot of the configuration
// ─────────────────────────────────────────────────────────────────────────────

/// Point-in-time snapshot of all `ExofsConfig` parameters.
///
/// The snapshot is taken with `Ordering::Acquire` to ensure that
/// all prior updates using `Ordering::Release` are visible.
/// Useful for passing configuration to code that operates on a consistent
/// view (e.g., during a mount or configuration export).
#[derive(Copy, Clone, Debug)]
pub struct ConfigSnapshot {
    pub object_cache_size: usize,
    pub blob_cache_size: usize,
    pub path_cache_size: usize,
    pub gc_free_threshold_pct: u64,
    pub gc_timer_secs: u64,
    pub gc_min_epoch_delay: u64,
    pub writeback_interval_ms: u64,
    pub compress_min_size: usize,
    pub dedup_min_size: usize,
}

impl ExofsConfig {
    /// Takes a consistent snapshot of the configuration with `Ordering::Acquire`.
    pub fn snapshot(&self) -> ConfigSnapshot {
        use core::sync::atomic::Ordering::Acquire;
        ConfigSnapshot {
            object_cache_size: self.object_cache_size.load(Acquire),
            blob_cache_size: self.blob_cache_size.load(Acquire),
            path_cache_size: self.path_cache_size.load(Acquire),
            gc_free_threshold_pct: self.gc_free_threshold_pct.load(Acquire),
            gc_timer_secs: self.gc_timer_secs.load(Acquire),
            gc_min_epoch_delay: self.gc_min_epoch_delay.load(Acquire),
            writeback_interval_ms: self.writeback_interval_ms.load(Acquire),
            compress_min_size: self.compress_min_size.load(Acquire),
            dedup_min_size: self.dedup_min_size.load(Acquire),
        }
    }
}

impl ConfigSnapshot {
    /// Returns a `ConfigBuilder` initialized from this snapshot.
    ///
    /// Allows slightly modifying the config and reapplying:
    /// ```rust
    /// let snap = EXOFS_CONFIG.snapshot();
    /// snap.to_builder().gc_timer_secs(60).apply_to(&EXOFS_CONFIG);
    /// ```
    pub fn to_builder(self) -> ConfigBuilder {
        ConfigBuilder {
            object_cache_size: self.object_cache_size,
            blob_cache_size: self.blob_cache_size,
            path_cache_size: self.path_cache_size,
            gc_free_threshold_pct: self.gc_free_threshold_pct,
            gc_timer_secs: self.gc_timer_secs,
            gc_min_epoch_delay: self.gc_min_epoch_delay,
            writeback_interval_ms: self.writeback_interval_ms,
            compress_min_size: self.compress_min_size,
            dedup_min_size: self.dedup_min_size,
        }
    }
}
