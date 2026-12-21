use exo_syscall_abi as syscall;

use crate::allocator::{QuotaSnapshot, QuotaTable};
use crate::ipc_bridge::{payload_u32, payload_u64, MemoryReply};

pub const PAGE_SIZE: u64 = 4_096;
pub const MAX_REGIONS: usize = 128;
pub const MAX_SHM_ATTACHMENTS: usize = 8;

const HANDLE_MIX_KEY: u64 = 0x9E37_79B9_7F4A_7C15;
const ALLOWED_PROT_MASK: u32 =
    (syscall::PROT_READ | syscall::PROT_WRITE | syscall::PROT_PHOENIX_SAFE) as u32;

/// Kernel memory-management transport abstraction.
///
/// Production bare-metal execution uses `KernelMemoryOps`; host unit tests supply
/// a deterministic mock to verify every allocation, protection, sharing, error,
/// and rollback path against the real `MemoryService` state machine.
pub trait MemoryOps {
    fn map_pid(&mut self, target_pid: u32, hint: u64, len: u64, prot: u32, flags: u64) -> i64;
    fn munmap_pid(&mut self, target_pid: u32, addr: u64, len: u64) -> i64;
    fn mprotect_pid(&mut self, target_pid: u32, addr: u64, len: u64, prot: u32) -> i64;
    fn share_range(
        &mut self,
        src_pid: u32,
        src_addr: u64,
        dst_pid: u32,
        len: u64,
        prot: u32,
        dst_hint: u64,
    ) -> i64;
}

/// Real Ring 0 syscall implementation of `MemoryOps` reserved for `memory_server`.
pub struct KernelMemoryOps;

impl MemoryOps for KernelMemoryOps {
    fn map_pid(&mut self, target_pid: u32, hint: u64, len: u64, prot: u32, flags: u64) -> i64 {
        // SAFETY: syscall reserved for `memory_server`; kernel validates target PID and maps VMA.
        unsafe {
            syscall::syscall5(
                syscall::SYS_EXO_MEM_MAP_PID,
                target_pid as u64,
                hint,
                len,
                prot as u64,
                flags,
            )
        }
    }

    fn munmap_pid(&mut self, target_pid: u32, addr: u64, len: u64) -> i64 {
        // SAFETY: syscall reserved for `memory_server`; kernel validates range and unmaps VMA.
        unsafe {
            syscall::syscall3(
                syscall::SYS_EXO_MEM_MUNMAP_PID,
                target_pid as u64,
                addr,
                len,
            )
        }
    }

    fn mprotect_pid(&mut self, target_pid: u32, addr: u64, len: u64, prot: u32) -> i64 {
        // SAFETY: syscall reserved for `memory_server`; kernel validates VMA and updates page flags.
        unsafe {
            syscall::syscall4(
                syscall::SYS_EXO_MEM_MPROTECT_PID,
                target_pid as u64,
                addr,
                len,
                prot as u64,
            )
        }
    }

    fn share_range(
        &mut self,
        src_pid: u32,
        src_addr: u64,
        dst_pid: u32,
        len: u64,
        prot: u32,
        dst_hint: u64,
    ) -> i64 {
        // SAFETY: syscall reserved for `memory_server`; kernel validates source VMA and shares frames.
        unsafe {
            syscall::syscall6(
                syscall::SYS_EXO_MEM_SHARE,
                src_pid as u64,
                src_addr,
                dst_pid as u64,
                len,
                prot as u64,
                dst_hint,
            )
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionKind {
    Private,
    Shared,
}

#[derive(Clone, Copy)]
struct SharedAttachment {
    active: bool,
    pid: u32,
    mapped_addr: u64,
}

impl SharedAttachment {
    const fn empty() -> Self {
        Self {
            active: false,
            pid: 0,
            mapped_addr: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct RegionEntry {
    active: bool,
    owner_exited: bool,
    kind: RegionKind,
    handle: u64,
    owner_pid: u32,
    allowed_pid: u32,
    base_addr: u64,
    length: u64,
    prot: u32,
    flags: u32,
    share_count: u16,
    attachments: [SharedAttachment; MAX_SHM_ATTACHMENTS],
}

impl RegionEntry {
    const fn empty() -> Self {
        Self {
            active: false,
            owner_exited: false,
            kind: RegionKind::Private,
            handle: 0,
            owner_pid: 0,
            allowed_pid: 0,
            base_addr: 0,
            length: 0,
            prot: 0,
            flags: 0,
            share_count: 0,
            attachments: [SharedAttachment::empty(); MAX_SHM_ATTACHMENTS],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionSnapshot {
    pub handle: u64,
    pub base_addr: u64,
    pub length: u64,
    pub prot: u32,
    pub flags: u32,
    pub share_count: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryStats {
    pub active_regions: u16,
    pub shared_regions: u16,
    pub tracked_pids: u16,
    pub total_allocated_bytes: u64,
    pub total_allocs: u64,
    pub total_frees: u64,
    pub denied_requests: u64,
}

pub struct MemoryService {
    quotas: QuotaTable,
    next_handle: u64,
    handle_seed: u64,
    regions: [RegionEntry; MAX_REGIONS],
    total_allocs: u64,
    total_frees: u64,
    denied_requests: u64,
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

    fn is_dead_or_unmapped_err(rc: i64) -> bool {
        rc == syscall::ENOENT || rc == syscall::ESRCH
    }

    fn region_index(&self, handle: u64) -> Option<usize> {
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

    fn allocate_region<O: MemoryOps>(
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

    fn region_snapshot(&self, idx: usize) -> RegionSnapshot {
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

    fn reply_with_region(snapshot: RegionSnapshot, _quota: QuotaSnapshot) -> MemoryReply {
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

    /// Unmaps all active attachments of a shared region one by one, updating `attachments`
    /// and `share_count` immediately after each successful unmap to avoid state drift on
    /// partial errors.
    fn unmap_all_shared_attachments<O: MemoryOps>(
        &mut self,
        ops: &mut O,
        idx: usize,
    ) -> Result<(), i64> {
        let length = self.regions[idx].length;
        for att_i in 0..MAX_SHM_ATTACHMENTS {
            let att = self.regions[idx].attachments[att_i];
            if !att.active {
                continue;
            }
            let rc = ops.munmap_pid(att.pid, att.mapped_addr, length);
            if rc < 0 && !Self::is_dead_or_unmapped_err(rc) {
                return Err(rc);
            }
            self.regions[idx].attachments[att_i] = SharedAttachment::empty();
            self.regions[idx].share_count = self.regions[idx].share_count.saturating_sub(1);
        }
        Ok(())
    }

    pub fn handle_alloc_with<O: MemoryOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        payload: &[u8],
    ) -> MemoryReply {
        let size = match payload_u64(payload, 0) {
            Ok(value) => value,
            Err(err) => return MemoryReply::error(err),
        };
        let prot = match payload_u32(payload, 8) {
            Ok(value) => value,
            Err(err) => return MemoryReply::error(err),
        };
        let flags = match payload_u32(payload, 12) {
            Ok(value) => value,
            Err(err) => return MemoryReply::error(err),
        };

        match self.allocate_region(ops, sender_pid, RegionKind::Private, size, prot, flags, 0) {
            Ok((snapshot, quota)) => Self::reply_with_region(snapshot, quota),
            Err(err) => {
                if err == syscall::EPERM || err == syscall::EACCES {
                    self.record_denied();
                }
                MemoryReply::error(err)
            }
        }
    }

    pub fn handle_alloc(&mut self, sender_pid: u32, payload: &[u8]) -> MemoryReply {
        let mut ops = KernelMemoryOps;
        self.handle_alloc_with(&mut ops, sender_pid, payload)
    }

    pub fn handle_free_with<O: MemoryOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        payload: &[u8],
    ) -> MemoryReply {
        if sender_pid == 0 {
            self.record_denied();
            return MemoryReply::error(syscall::EACCES);
        }
        let handle = match payload_u64(payload, 0) {
            Ok(value) => value,
            Err(err) => return MemoryReply::error(err),
        };

        let Some(idx) = self.region_index(handle) else {
            return MemoryReply::error(syscall::ENOENT);
        };
        let region = self.regions[idx];

        if region.owner_pid != sender_pid && sender_pid != 1 {
            self.record_denied();
            return MemoryReply::error(syscall::EACCES);
        }
        // Only non-init callers are blocked by EBUSY when peers remain attached.
        if region.kind == RegionKind::Shared
            && sender_pid != 1
            && (region.share_count > 1
                || region
                    .attachments
                    .iter()
                    .any(|att| att.active && att.pid != region.owner_pid))
        {
            return MemoryReply::error(syscall::EBUSY);
        }

        if region.kind == RegionKind::Shared {
            if let Err(rc) = self.unmap_all_shared_attachments(ops, idx) {
                return MemoryReply::error(rc);
            }
        } else {
            let rc = ops.munmap_pid(region.owner_pid, region.base_addr, region.length);
            if rc < 0 && !Self::is_dead_or_unmapped_err(rc) {
                return MemoryReply::error(rc);
            }
        }

        self.regions[idx] = RegionEntry::empty();
        self.total_frees = self.total_frees.saturating_add(1);
        let used_bytes = match self.quotas.release(region.owner_pid, region.length) {
            Ok(quota) => quota.used_bytes,
            Err(syscall::ENOENT) => 0,
            Err(err) => return MemoryReply::error(err),
        };
        if region.owner_exited {
            let _ = self.quotas.remove_pid(region.owner_pid);
        }
        MemoryReply::ok(0, 0, used_bytes, 0)
    }

    pub fn handle_free(&mut self, sender_pid: u32, payload: &[u8]) -> MemoryReply {
        let mut ops = KernelMemoryOps;
        self.handle_free_with(&mut ops, sender_pid, payload)
    }

    pub fn handle_protect_with<O: MemoryOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        payload: &[u8],
    ) -> MemoryReply {
        if sender_pid == 0 {
            self.record_denied();
            return MemoryReply::error(syscall::EACCES);
        }
        let handle = match payload_u64(payload, 0) {
            Ok(value) => value,
            Err(err) => return MemoryReply::error(err),
        };
        let prot = match payload_u32(payload, 8) {
            Ok(value) => value,
            Err(err) => return MemoryReply::error(err),
        };
        if let Err(err) = Self::validate_prot(prot) {
            if err == syscall::EPERM {
                self.record_denied();
            }
            return MemoryReply::error(err);
        }

        let Some(idx) = self.region_index(handle) else {
            return MemoryReply::error(syscall::ENOENT);
        };
        let region = self.regions[idx];
        if region.owner_pid != sender_pid && sender_pid != 1 {
            self.record_denied();
            return MemoryReply::error(syscall::EACCES);
        }

        if region.kind == RegionKind::Shared {
            let mut applied = [false; MAX_SHM_ATTACHMENTS];
            let mut updated_any = false;
            for (att_i, att) in region.attachments.iter().enumerate() {
                if !att.active {
                    continue;
                }
                let rc = ops.mprotect_pid(att.pid, att.mapped_addr, region.length, prot);
                if rc < 0 && !Self::is_dead_or_unmapped_err(rc) {
                    // Best-effort rollback of already-updated attachments to preserve consistency.
                    for (rb_i, rb_att) in region.attachments.iter().enumerate() {
                        if applied[rb_i] && rb_att.active {
                            let _ = ops.mprotect_pid(
                                rb_att.pid,
                                rb_att.mapped_addr,
                                region.length,
                                region.prot,
                            );
                        }
                    }
                    return MemoryReply::error(rc);
                }
                if rc >= 0 {
                    applied[att_i] = true;
                    updated_any = true;
                }
            }
            if !updated_any {
                return MemoryReply::error(syscall::ENOENT);
            }
        } else {
            let rc = ops.mprotect_pid(region.owner_pid, region.base_addr, region.length, prot);
            if rc < 0 {
                return MemoryReply::error(rc);
            }
        }

        self.regions[idx].prot = prot;
        match self.quotas.snapshot(region.owner_pid) {
            Ok(quota) => Self::reply_with_region(self.region_snapshot(idx), quota),
            Err(err) => MemoryReply::error(err),
        }
    }

    pub fn handle_protect(&mut self, sender_pid: u32, payload: &[u8]) -> MemoryReply {
        let mut ops = KernelMemoryOps;
        self.handle_protect_with(&mut ops, sender_pid, payload)
    }

    pub fn handle_query(&mut self, sender_pid: u32, payload: &[u8]) -> MemoryReply {
        if sender_pid == 0 {
            self.record_denied();
            return MemoryReply::error(syscall::EACCES);
        }
        let handle = match payload_u64(payload, 0) {
            Ok(value) => value,
            Err(err) => return MemoryReply::error(err),
        };

        let Some(idx) = self.region_index(handle) else {
            return MemoryReply::error(syscall::ENOENT);
        };
        let region = self.regions[idx];
        let peer_att = if region.kind == RegionKind::Shared {
            region
                .attachments
                .iter()
                .find(|att| att.active && att.pid == sender_pid)
                .copied()
        } else {
            None
        };

        if region.owner_pid != sender_pid && sender_pid != 1 && peer_att.is_none() {
            self.record_denied();
            return MemoryReply::error(syscall::EACCES);
        }

        let mut snap = self.region_snapshot(idx);
        if let Some(att) = peer_att {
            snap.base_addr = att.mapped_addr;
        }
        match self.quotas.snapshot(region.owner_pid) {
            Ok(quota) => Self::reply_with_region(snap, quota),
            Err(err) => MemoryReply::error(err),
        }
    }

    pub fn handle_quota_set(&mut self, sender_pid: u32, payload: &[u8]) -> MemoryReply {
        if sender_pid != 1 {
            self.record_denied();
            return MemoryReply::error(syscall::EPERM);
        }

        let pid = match payload_u32(payload, 0) {
            Ok(value) => value,
            Err(err) => return MemoryReply::error(err),
        };
        let limit = match payload_u64(payload, 8) {
            Ok(value) => value,
            Err(err) => return MemoryReply::error(err),
        };

        match self.quotas.set_limit(pid, limit) {
            Ok(snapshot) => {
                MemoryReply::ok(pid as u64, snapshot.used_bytes, snapshot.limit_bytes, 0)
            }
            Err(err) => MemoryReply::error(err),
        }
    }

    pub fn handle_quota_query(&mut self, sender_pid: u32, payload: &[u8]) -> MemoryReply {
        if sender_pid == 0 {
            self.record_denied();
            return MemoryReply::error(syscall::EACCES);
        }
        let requested_pid = match payload_u32(payload, 0) {
            Ok(value) if value != 0 => value,
            Ok(_) => sender_pid,
            Err(err) => return MemoryReply::error(err),
        };

        if requested_pid != sender_pid && sender_pid != 1 {
            self.record_denied();
            return MemoryReply::error(syscall::EPERM);
        }

        match self.quotas.snapshot(requested_pid) {
            Ok(snapshot) => MemoryReply::ok(
                requested_pid as u64,
                snapshot.used_bytes,
                snapshot.limit_bytes,
                snapshot.peak_bytes,
            ),
            Err(err) => MemoryReply::error(err),
        }
    }

    pub fn create_shared_region_with<O: MemoryOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        payload: &[u8],
    ) -> MemoryReply {
        let size = match payload_u64(payload, 0) {
            Ok(value) => value,
            Err(err) => return MemoryReply::error(err),
        };
        let prot = match payload_u32(payload, 8) {
            Ok(value) => value,
            Err(err) => return MemoryReply::error(err),
        };
        let flags = match payload_u32(payload, 12) {
            Ok(value) => value,
            Err(err) => return MemoryReply::error(err),
        };
        let allowed_pid = payload_u32(payload, 16).unwrap_or(0);

        match self.allocate_region(
            ops,
            sender_pid,
            RegionKind::Shared,
            size,
            prot,
            flags,
            allowed_pid,
        ) {
            Ok((snapshot, quota)) => Self::reply_with_region(snapshot, quota),
            Err(err) => {
                if err == syscall::EPERM || err == syscall::EACCES {
                    self.record_denied();
                }
                MemoryReply::error(err)
            }
        }
    }

    pub fn create_shared_region(&mut self, sender_pid: u32, payload: &[u8]) -> MemoryReply {
        let mut ops = KernelMemoryOps;
        self.create_shared_region_with(&mut ops, sender_pid, payload)
    }

    pub fn attach_shared_region_with<O: MemoryOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        payload: &[u8],
    ) -> MemoryReply {
        if sender_pid == 0 {
            self.record_denied();
            return MemoryReply::error(syscall::EACCES);
        }
        let handle = match payload_u64(payload, 0) {
            Ok(value) => value,
            Err(err) => return MemoryReply::error(err),
        };
        let Some(idx) = self.region_index(handle) else {
            return MemoryReply::error(syscall::ENOENT);
        };
        let region = self.regions[idx];
        if region.kind != RegionKind::Shared {
            return MemoryReply::error(syscall::EINVAL);
        }

        // Strict SHM ACL: only the owner, PID 1 (init_server), an explicitly authorized
        // peer (`allowed_pid != 0 && allowed_pid == sender_pid`), or an already-attached PID
        // may attach; guessing a handle never grants access.
        let already_attached = region
            .attachments
            .iter()
            .find(|att| att.active && att.pid == sender_pid)
            .copied();
        let is_owner = region.owner_pid == sender_pid;
        let is_init = sender_pid == 1;
        let is_allowed_peer = region.allowed_pid != 0 && region.allowed_pid == sender_pid;
        if !is_owner && !is_init && !is_allowed_peer && already_attached.is_none() {
            self.record_denied();
            return MemoryReply::error(syscall::EACCES);
        }

        if let Some(existing) = already_attached {
            let mut snap = self.region_snapshot(idx);
            snap.base_addr = existing.mapped_addr;
            return match self.quotas.snapshot(region.owner_pid) {
                Ok(quota) => Self::reply_with_region(snap, quota),
                Err(err) => MemoryReply::error(err),
            };
        }

        let Some(att_idx) = region.attachments.iter().position(|att| !att.active) else {
            return MemoryReply::error(syscall::ENOSPC);
        };
        let hint_addr = payload_u64(payload, 8).unwrap_or(0);
        if hint_addr != 0
            && (hint_addr < PAGE_SIZE
                || !hint_addr.is_multiple_of(PAGE_SIZE)
                || hint_addr.checked_add(region.length).is_none())
        {
            return MemoryReply::error(syscall::EINVAL);
        }
        let Some((src_pid, src_addr)) = region
            .attachments
            .iter()
            .find(|att| att.active)
            .map(|att| (att.pid, att.mapped_addr))
        else {
            return MemoryReply::error(syscall::ENOENT);
        };

        let mapped_addr = ops.share_range(
            src_pid,
            src_addr,
            sender_pid,
            region.length,
            region.prot,
            hint_addr,
        );
        if mapped_addr < 0 {
            return MemoryReply::error(mapped_addr);
        }

        self.regions[idx].attachments[att_idx] = SharedAttachment {
            active: true,
            pid: sender_pid,
            mapped_addr: mapped_addr as u64,
        };
        self.regions[idx].share_count = self.regions[idx].share_count.saturating_add(1);

        let mut snap = self.region_snapshot(idx);
        snap.base_addr = mapped_addr as u64;
        match self.quotas.snapshot(region.owner_pid) {
            Ok(quota) => Self::reply_with_region(snap, quota),
            Err(err) => MemoryReply::error(err),
        }
    }

    pub fn attach_shared_region(&mut self, sender_pid: u32, payload: &[u8]) -> MemoryReply {
        let mut ops = KernelMemoryOps;
        self.attach_shared_region_with(&mut ops, sender_pid, payload)
    }

    pub fn destroy_shared_region_with<O: MemoryOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        payload: &[u8],
    ) -> MemoryReply {
        if sender_pid == 0 {
            self.record_denied();
            return MemoryReply::error(syscall::EACCES);
        }
        let handle = match payload_u64(payload, 0) {
            Ok(value) => value,
            Err(err) => return MemoryReply::error(err),
        };
        let Some(idx) = self.region_index(handle) else {
            return MemoryReply::error(syscall::ENOENT);
        };
        let region = self.regions[idx];
        if region.kind != RegionKind::Shared {
            return MemoryReply::error(syscall::EINVAL);
        }

        let att_pos = region
            .attachments
            .iter()
            .position(|att| att.active && att.pid == sender_pid);
        let is_owner = sender_pid == region.owner_pid;
        let is_init = sender_pid == 1;
        if att_pos.is_none() && !is_owner && !is_init {
            self.record_denied();
            return MemoryReply::error(syscall::EACCES);
        }

        if let Some(att_idx) = att_pos {
            let att = region.attachments[att_idx];
            let rc = ops.munmap_pid(att.pid, att.mapped_addr, region.length);
            if rc < 0 && !Self::is_dead_or_unmapped_err(rc) {
                return MemoryReply::error(rc);
            }
            self.regions[idx].attachments[att_idx] = SharedAttachment::empty();
            let remaining = self.regions[idx].share_count.saturating_sub(1);
            self.regions[idx].share_count = remaining;
            if remaining > 0 {
                return match self.quotas.snapshot(region.owner_pid) {
                    Ok(quota) => Self::reply_with_region(self.region_snapshot(idx), quota),
                    Err(err) => MemoryReply::error(err),
                };
            }
        } else if region.share_count > 0 && !is_init {
            return MemoryReply::error(syscall::EBUSY);
        }

        if let Err(rc) = self.unmap_all_shared_attachments(ops, idx) {
            return MemoryReply::error(rc);
        }

        self.regions[idx] = RegionEntry::empty();
        self.total_frees = self.total_frees.saturating_add(1);
        let used_bytes = match self.quotas.release(region.owner_pid, region.length) {
            Ok(quota) => quota.used_bytes,
            Err(syscall::ENOENT) => 0,
            Err(err) => return MemoryReply::error(err),
        };
        if region.owner_exited {
            let _ = self.quotas.remove_pid(region.owner_pid);
        }
        MemoryReply::ok(0, 0, used_bytes, 0)
    }

    pub fn destroy_shared_region(&mut self, sender_pid: u32, payload: &[u8]) -> MemoryReply {
        let mut ops = KernelMemoryOps;
        self.destroy_shared_region_with(&mut ops, sender_pid, payload)
    }

    /// Reaps all private regions, shared attachments, and idle quota entry belonging to
    /// an exited `target_pid` (strictly restricted to `init_server` or `exo_shield`).
    pub fn handle_cleanup_pid_with<O: MemoryOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        is_supervisor: bool,
        payload: &[u8],
    ) -> MemoryReply {
        if sender_pid == 0 || !is_supervisor {
            self.record_denied();
            return MemoryReply::error(syscall::EPERM);
        }
        let target_pid = match payload_u32(payload, 0) {
            Ok(value) => value,
            Err(err) => return MemoryReply::error(err),
        };
        if target_pid <= 2 {
            return MemoryReply::error(syscall::EINVAL);
        }

        let mut freed_regions = 0u64;
        let mut detached_shm = 0u64;
        let mut freed_bytes = 0u64;

        for idx in 0..MAX_REGIONS {
            if !self.regions[idx].active {
                continue;
            }
            let region = self.regions[idx];
            match region.kind {
                RegionKind::Private => {
                    if region.owner_pid == target_pid {
                        let _ = ops.munmap_pid(region.owner_pid, region.base_addr, region.length);
                        self.regions[idx] = RegionEntry::empty();
                        let _ = self.quotas.release(region.owner_pid, region.length);
                        self.total_frees = self.total_frees.saturating_add(1);
                        freed_regions += 1;
                        freed_bytes = freed_bytes.saturating_add(region.length);
                    }
                }
                RegionKind::Shared => {
                    let mut touched = false;
                    for att_i in 0..MAX_SHM_ATTACHMENTS {
                        let att = self.regions[idx].attachments[att_i];
                        if att.active && att.pid == target_pid {
                            let _ = ops.munmap_pid(att.pid, att.mapped_addr, region.length);
                            self.regions[idx].attachments[att_i] = SharedAttachment::empty();
                            self.regions[idx].share_count =
                                self.regions[idx].share_count.saturating_sub(1);
                            detached_shm += 1;
                            touched = true;
                        }
                    }
                    if self.regions[idx].owner_pid == target_pid
                        && self.regions[idx].share_count > 0
                    {
                        // Revoke further attachments once the owner exits while live peers drain.
                        self.regions[idx].allowed_pid = 0;
                        self.regions[idx].owner_exited = true;
                    }
                    if (touched || self.regions[idx].owner_pid == target_pid)
                        && self.regions[idx].share_count == 0
                    {
                        let owner = self.regions[idx].owner_pid;
                        let owner_exited = self.regions[idx].owner_exited;
                        let length = self.regions[idx].length;
                        self.regions[idx] = RegionEntry::empty();
                        let _ = self.quotas.release(owner, length);
                        if owner_exited {
                            let _ = self.quotas.remove_pid(owner);
                        }
                        self.total_frees = self.total_frees.saturating_add(1);
                        freed_regions += 1;
                        freed_bytes = freed_bytes.saturating_add(length);
                    }
                }
            }
        }

        let _ = self.quotas.remove_pid(target_pid);
        MemoryReply::ok(target_pid as u64, freed_regions, detached_shm, freed_bytes)
    }

    pub fn handle_stats(&self) -> MemoryReply {
        let s = self.stats_snapshot();
        let counts_packed = (s.active_regions as u64)
            | ((s.shared_regions as u64) << 16)
            | ((s.tracked_pids as u64) << 32);
        let free_and_denied =
            (s.total_frees & 0xFFFF_FFFF) | ((s.denied_requests & 0xFFFF_FFFF) << 32);
        MemoryReply::ok(
            s.total_allocated_bytes,
            counts_packed,
            s.total_allocs,
            free_and_denied,
        )
    }
}

impl Default for MemoryService {
    fn default() -> Self {
        Self::new()
    }
}
