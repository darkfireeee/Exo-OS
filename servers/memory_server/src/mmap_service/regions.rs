//! One region of memory, and who shares it.

pub const MAX_SHM_ATTACHMENTS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionKind {
    Private,
    Shared,
}

#[derive(Clone, Copy)]
pub(super) struct SharedAttachment {
    pub(super) active: bool,
    pub(super) pid: u32,
    pub(super) mapped_addr: u64,
}

impl SharedAttachment {
    pub(super) const fn empty() -> Self {
        Self {
            active: false,
            pid: 0,
            mapped_addr: 0,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct RegionEntry {
    pub(super) active: bool,
    pub(super) owner_exited: bool,
    pub(super) kind: RegionKind,
    pub(super) handle: u64,
    pub(super) owner_pid: u32,
    pub(super) allowed_pid: u32,
    pub(super) base_addr: u64,
    pub(super) length: u64,
    pub(super) prot: u32,
    pub(super) flags: u32,
    pub(super) share_count: u16,
    pub(super) attachments: [SharedAttachment; MAX_SHM_ATTACHMENTS],
}

impl RegionEntry {
    pub(super) const fn empty() -> Self {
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
