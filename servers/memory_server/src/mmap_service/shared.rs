//! Memory that several programs have together.

use exo_syscall_abi as syscall;

use crate::ipc_bridge::{payload_u32, payload_u64, MemoryReply};
use super::ops::{KernelMemoryOps, MemoryOps, PAGE_SIZE};
use super::regions::{MAX_SHM_ATTACHMENTS, RegionEntry, RegionKind, SharedAttachment};
use super::service::MemoryService;

impl MemoryService {

    /// Unmaps all active attachments of a shared region one by one, updating `attachments`
    /// and `share_count` immediately after each successful unmap to avoid state drift on
    /// partial errors.
    pub(super) fn unmap_all_shared_attachments<O: MemoryOps>(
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
}
