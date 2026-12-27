//! Memory of one program: taken, given back, protected, counted.

use exo_syscall_abi as syscall;

use crate::ipc_bridge::{payload_u32, payload_u64, MemoryReply};
use super::ops::{KernelMemoryOps, MemoryOps};
use super::regions::{MAX_SHM_ATTACHMENTS, RegionEntry, RegionKind, SharedAttachment};
use super::service::{MAX_REGIONS, MemoryService};

impl MemoryService {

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
