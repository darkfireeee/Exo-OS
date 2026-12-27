//! test_heap_bound — ExoFS heap upper-bound and reserved-zone protection tests.
//!
//! Covers all 7 kernel test families (10 test functions) required by the plan:
//! - 1a/1b: Fill disk to NoSpace in 4 KiB and 512 B blocks, exact boundary accepted
//! - 2: Fill, free space in the middle, 3 commits, reboot -> data & all metadata intact
//! - 3: Existing slot C and final superblock survive filling the disk
//! - 4: Commit on a full disk fails cleanly with NoSpace and recovers after delete
//! - 5: Free extent overflowing past heap_end_lba is clamped to valid portion
//! - 6: Legacy blob in reserved zone stays intact across commits/reboot, relocates on rewrite
//! - 7a/7b/7c: Forged EpochRecord / ExoSuperblockDisk (epoch u64::MAX) inside a reserved
//!   blob (including legacy epoch root cleanup) never poisons recovery or commits

mod full;
mod old;
mod support;

