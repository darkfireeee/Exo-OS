//! The regions: their numbers, given and found again.

use exo_syscall_abi as syscall;

use crate::allocator::{QuotaSnapshot, QuotaTable};
use crate::ipc_bridge::MemoryReply;
use super::ops::{ALLOWED_PROT_MASK, MemoryOps, PAGE_SIZE};
use super::regions::{
    MAX_SHM_ATTACHMENTS, MemoryStats, RegionEntry, RegionKind, RegionSnapshot, SharedAttachment,
};

pub const MAX_REGIONS: usize = 128;

const HANDLE_MIX_KEY: u64 = 0x9E37_79B9_7F4A_7C15;

pub struct MemoryService {
    pub(super) quotas: QuotaTable,
    next_handle: u64,
    handle_seed: u64,
    pub(super) regions: [RegionEntry; MAX_REGIONS],
    pub(super) total_allocs: u64,
    pub(super) total_frees: u64,
    pub(super) denied_requests: u64,
}

impl MemoryService {
    pub const fn new() -> Self {
        Self {
            quotas: QuotaTable::new(),
            next_handle: 1,
            handle_seed: HANDLE_MIX_KEY,
            regions: [RegionEntry::empty(); MAX_REGIONS],
            total_allocs: 0,
            total_frees: 0,
            denied_requests: 0,
        }
    }

    /// Mixes boot-time kernel entropy into opaque handle generation.
    pub fn seed_entropy(&mut self, entropy: u64) {
        if entropy != 0 {
            self.handle_seed ^= entropy.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }

    pub fn record_denied(&mut self) {
        self.denied_requests = self.denied_requests.saturating_add(1);
    }

    pub fn stats_snapshot(&self) -> MemoryStats {
        let mut active_regions = 0u16;
        let mut shared_regions = 0u16;
        for r in self.regions.iter() {
            if r.active {
                active_regions = active_regions.saturating_add(1);
                if r.kind == RegionKind::Shared {
                    shared_regions = shared_regions.saturating_add(1);
                }
            }
        }
        MemoryStats {
            active_regions,
            shared_regions,
            tracked_pids: self.quotas.active_entries() as u16,
            total_allocated_bytes: self.quotas.total_used_bytes(),
            total_allocs: self.total_allocs,
            total_frees: self.total_frees,
            denied_requests: self.denied_requests,
        }
    }

    /// Validates requested memory protection flags.
    ///
    /// Anonymous and SHM regions managed by `memory_server` are strictly non-executable
    /// (W^X invariant matching kernel `do_mmap_in_as` / `do_mprotect_in_as`).
    pub fn validate_prot(prot: u32) -> Result<(), i64> {
        if (prot as u64 & syscall::PROT_EXEC) != 0 {
            return Err(syscall::EPERM);
        }
        if (prot & !ALLOWED_PROT_MASK) != 0 {
            return Err(syscall::EINVAL);
        }
        Ok(())
    }

    /// Validates client-supplied extra mapping flags.
    ///
    /// Rejects `MAP_FIXED`, conflicting `MAP_SHARED`/`MAP_PRIVATE` smuggling, and any
    /// unknown flag bits. Only `0` or redundant `MAP_ANONYMOUS` is accepted.
    pub fn validate_extra_flags(extra_flags: u32) -> Result<u32, i64> {
        if (extra_flags & !(syscall::MAP_ANONYMOUS as u32)) != 0 {
            return Err(syscall::EINVAL);
        }
        Ok(0)
    }

    fn align_len(length: u64) -> Result<u64, i64> {
        if length == 0 {
            return Err(syscall::EINVAL);
        }
        length
            .checked_add(PAGE_SIZE - 1)
            .map(|value| value & !(PAGE_SIZE - 1))
            .ok_or(syscall::ENOMEM)
    }

    pub(super) fn is_dead_or_unmapped_err(rc: i64) -> bool {
        rc == syscall::ENOENT || rc == syscall::ESRCH
    }

    pub(super) fn region_index(&self, handle: u64) -> Option<usize> {
        if handle == 0 {
            return None;
        }
        self.regions
            .iter()
            .position(|region| region.active && region.handle == handle)
    }

    fn make_handle(&mut self, owner_pid: u32, slot_idx: usize) -> u64 {
        loop {
            let seq = self.next_handle;
            self.next_handle = self.next_handle.wrapping_add(1).max(1);
            let mut x =
                seq ^ ((owner_pid as u64) << 32) ^ ((slot_idx as u64) << 48) ^ self.handle_seed;
            x ^= x >> 30;
            x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x ^= x >> 27;
            x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
            x ^= x >> 31;
            if x != 0 && self.region_index(x).is_none() {
                return x;
            }
        }
    }

    pub(super) fn allocate_region<O: MemoryOps>(
        &mut self,
        ops: &mut O,
        owner_pid: u32,
        kind: RegionKind,
        requested_len: u64,
        prot: u32,
        extra_flags: u32,
        allowed_pid: u32,
    ) -> Result<(RegionSnapshot, QuotaSnapshot), i64> {
        if owner_pid == 0 {
            return Err(syscall::EACCES);
        }
        Self::validate_prot(prot)?;
        let sanitized_flags = Self::validate_extra_flags(extra_flags)?;
        let length = Self::align_len(requested_len)?;

        let quota = self.quotas.reserve(owner_pid, length)?;
        let Some(idx) = self.regions.iter().position(|region| !region.active) else {
            let _ = self.quotas.release(owner_pid, length);
            return Err(syscall::ENOSPC);
        };

        let map_flags = match kind {
            RegionKind::Private => syscall::MAP_PRIVATE | syscall::MAP_ANONYMOUS,
            RegionKind::Shared => syscall::MAP_SHARED | syscall::MAP_ANONYMOUS,
        };

        let base = ops.map_pid(owner_pid, 0, length, prot, map_flags);
        if base < 0 {
            let _ = self.quotas.release(owner_pid, length);
            return Err(base);
        }

        let handle = self.make_handle(owner_pid, idx);
        let initial_shares = if kind == RegionKind::Shared { 1 } else { 0 };
        let mut attachments = [SharedAttachment::empty(); MAX_SHM_ATTACHMENTS];
        if kind == RegionKind::Shared {
            attachments[0] = SharedAttachment {
                active: true,
                pid: owner_pid,
                mapped_addr: base as u64,
            };
        }

        self.regions[idx] = RegionEntry {
            active: true,
            owner_exited: false,
            kind,
            handle,
            owner_pid,
            allowed_pid,
            base_addr: base as u64,
            length,
            prot,
            flags: sanitized_flags,
            share_count: initial_shares,
            attachments,
        };
        self.total_allocs = self.total_allocs.saturating_add(1);

        Ok((
            RegionSnapshot {
                handle,
                base_addr: base as u64,
                length,
                prot,
                flags: sanitized_flags,
                share_count: initial_shares,
            },
            quota,
        ))
    }

    pub(super) fn region_snapshot(&self, idx: usize) -> RegionSnapshot {
        let region = self.regions[idx];
        RegionSnapshot {
            handle: region.handle,
            base_addr: region.base_addr,
            length: region.length,
            prot: region.prot,
            flags: region.flags,
            share_count: region.share_count,
        }
    }

    pub(super) fn reply_with_region(snapshot: RegionSnapshot, _quota: QuotaSnapshot) -> MemoryReply {
        let flags = ((snapshot.prot as u64) & 0xFFFF)
            | (((snapshot.flags as u64) & 0xFFFF) << 16)
            | ((snapshot.share_count as u64) << 32);
        MemoryReply::ok(
            snapshot.handle,
            snapshot.base_addr,
            snapshot.length,
            flags,
        )
    }
}

impl Default for MemoryService {
    fn default() -> Self {
        Self::new()
    }
}
