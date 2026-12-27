//! The windows: made, counted, given back.

use crate::desktop;
use crate::protocol::MAX_SURFACES_PER_CLIENT;
use exo_syscall_abi as syscall;
use super::ops::{
    MAX_SHM_SURFACES, SurfaceOps, init_bytes_32, unmap_surface_slot, validate_surface_dimensions,
};
use super::surface::{CompositorSurface, PointerEventRecord, ShmPixelEncoding};

pub struct SurfaceTable {
    pub surfaces: [CompositorSurface; MAX_SHM_SURFACES],
    pub last_pointer: PointerEventRecord,
    pub next_surface_id: u32,
    pub next_z: u8,
    pub wire_messages_processed: u64,
    pub kickoff_open: bool,
    pub selected_category: u8,
    pub selected_app: u8,
    pub focused_surface_idx: u8,
}

impl SurfaceTable {
    pub const fn new() -> Self {
        let mut surfaces = [CompositorSurface::empty(); MAX_SHM_SURFACES];
        let mut term = CompositorSurface::empty();
        term.active = true;
        term.surface_id = 1;
        term.owner_pid = 0;
        term.x = desktop::WIN_LEFT_X as i32;
        term.y = desktop::WIN_TOP_Y as i32;
        term.z_order = 2;
        term.toplevel = true;
        // Terminal does NOT auto-open on boot — user launches it as a normal app.
        term.minimized = true;
        term.focused = false;
        term.is_terminal = true;
        term.committed = true;
        term.title = init_bytes_32(b"ExoTerm - exosh (Wayland)");
        term.title_len = 25;
        surfaces[0] = term;

        Self {
            surfaces,
            last_pointer: PointerEventRecord::empty(),
            next_surface_id: 2,
            next_z: 3,
            wire_messages_processed: 0,
            kickoff_open: false,
            selected_category: 0,
            selected_app: 0,
            focused_surface_idx: 0,
        }
    }

    /// Returns `true` while Stratum 2 `exo_compositor` owns a committed fullscreen root surface.
    #[inline]
    pub fn has_active_root_compositor(&self) -> bool {
        let mut i = 1usize;
        while i < MAX_SHM_SURFACES {
            let s = &self.surfaces[i];
            if s.active && s.is_root_compositor && s.committed {
                return true;
            }
            i += 1;
        }
        false
    }

    pub fn client_surface_count(&self, owner_pid: u32) -> usize {
        let mut count = 0usize;
        let mut i = 1usize;
        while i < MAX_SHM_SURFACES {
            let s = &self.surfaces[i];
            if s.active && !s.is_root_compositor && s.owner_pid == owner_pid {
                count += 1;
            }
            i += 1;
        }
        count
    }

    pub fn total_allocated_bytes(&self) -> u64 {
        let mut total = 0u64;
        let mut i = 1usize;
        while i < MAX_SHM_SURFACES {
            if self.surfaces[i].active {
                total = total.saturating_add(self.surfaces[i].buf_size_bytes);
            }
            i += 1;
        }
        total
    }

    /// Allocates a fullscreen borderless root desktop surface, properly unmapping any
    /// previous stale root surface from an earlier `exo_compositor` respawn.
    pub fn alloc_root_surface_with<O: SurfaceOps>(
        &mut self,
        ops: &mut O,
        owner_pid: u32,
        width: u32,
        height: u32,
    ) -> Result<usize, i64> {
        let _dims = validate_surface_dimensions(width, height)?;
        let mut r = 1usize;
        while r < MAX_SHM_SURFACES {
            if self.surfaces[r].active && self.surfaces[r].is_root_compositor {
                unmap_surface_slot(&mut self.surfaces[r], ops);
            }
            r += 1;
        }
        let idx = self.alloc_surface_inner(ops, owner_pid, width, height, true)?;
        let s = &mut self.surfaces[idx];
        s.is_root_compositor = true;
        s.x = 0;
        s.y = 0;
        s.toplevel = false;
        s.title = init_bytes_32(b"Exo-OS Strata Desktop");
        s.title_len = 21;
        ops.log(b"fb_server: root compositor surface granted\n");
        Ok(idx)
    }

    /// Allocates a dynamic client surface with strict dimension bounds and per-PID quota.
    pub fn alloc_surface_with<O: SurfaceOps>(
        &mut self,
        ops: &mut O,
        owner_pid: u32,
        width: u32,
        height: u32,
        exempt_from_client_quota: bool,
    ) -> Result<usize, i64> {
        self.alloc_surface_inner(ops, owner_pid, width, height, exempt_from_client_quota)
    }

    fn alloc_surface_inner<O: SurfaceOps>(
        &mut self,
        ops: &mut O,
        owner_pid: u32,
        width: u32,
        height: u32,
        exempt_from_client_quota: bool,
    ) -> Result<usize, i64> {
        if owner_pid == 0 {
            return Err(syscall::EACCES);
        }
        let (stride_bytes, size_bytes) = validate_surface_dimensions(width, height)?;
        if !exempt_from_client_quota && self.client_surface_count(owner_pid) >= MAX_SURFACES_PER_CLIENT
        {
            return Err(syscall::ENOMEM);
        }

        let mut free_idx = None;
        let mut i = 1usize;
        while i < MAX_SHM_SURFACES {
            if !self.surfaces[i].active {
                free_idx = Some(i);
                break;
            }
            i += 1;
        }
        let Some(slot_idx) = free_idx else {
            return Err(syscall::ENOMEM);
        };

        let virt_addr = ops.mmap_local(size_bytes)?;
        let mut client_handle = 0u64;
        if owner_pid > 1 {
            match ops.map_remote(owner_pid, size_bytes) {
                Ok(addr) => client_handle = addr,
                Err(err) => {
                    let _ = ops.munmap_local(virt_addr, size_bytes);
                    return Err(err);
                }
            }
        }

        let id = self.next_surface_id;
        self.next_surface_id = self.next_surface_id.wrapping_add(1).max(2);

        let mut s = CompositorSurface::empty();
        s.active = true;
        s.surface_id = id;
        s.owner_pid = owner_pid;
        s.shm_handle = client_handle;
        s.virt_addr = virt_addr;
        s.buf_size_bytes = size_bytes;
        s.x = 120 + ((slot_idx as i32 - 1) * 32);
        s.y = 76 + ((slot_idx as i32 - 1) * 28);
        s.width = width;
        s.height = height;
        s.stride_bytes = stride_bytes;
        s.format = ShmPixelEncoding::Argb8888 as u32;
        s.z_order = self.bump_z();
        s.damaged = true;
        s.damage = syscall::DamageRect {
            x: 0,
            y: 0,
            width,
            height,
        };
        s.title[..10].copy_from_slice(b"ExoSurface");
        s.title_len = 10;
        self.surfaces[slot_idx] = s;
        Ok(slot_idx)
    }

    /// Destroys a dynamic surface (`surface_id > 1`) and unmaps its local and remote memory.
    pub fn destroy_surface_with<O: SurfaceOps>(
        &mut self,
        ops: &mut O,
        surface_id: u32,
        sender_pid: u32,
        sender_class: u8,
    ) -> Result<(), i64> {
        if surface_id <= 1 {
            return Err(syscall::EINVAL);
        }
        if sender_pid == 0 {
            return Err(syscall::EACCES);
        }
        let is_supervisor = sender_pid == 1 || sender_class == syscall::SVC_EXO_SHIELD;
        let mut i = 1usize;
        while i < MAX_SHM_SURFACES {
            if self.surfaces[i].active && self.surfaces[i].surface_id == surface_id {
                if !is_supervisor && self.surfaces[i].owner_pid != sender_pid {
                    return Err(syscall::EPERM);
                }
                let was_focused = self.surfaces[i].focused;
                unmap_surface_slot(&mut self.surfaces[i], ops);
                if was_focused {
                    self.focus_surface(0);
                }
                return Ok(());
            }
            i += 1;
        }
        Err(syscall::ENOENT)
    }

    /// Internal UI close helper (local click on window close button; never exposed via IPC).
    pub fn destroy_surface_internal_with<O: SurfaceOps>(&mut self, ops: &mut O, surface_id: u32) {
        if surface_id <= 1 {
            return;
        }
        let mut i = 1usize;
        while i < MAX_SHM_SURFACES {
            if self.surfaces[i].active && self.surfaces[i].surface_id == surface_id {
                let was_focused = self.surfaces[i].focused;
                unmap_surface_slot(&mut self.surfaces[i], ops);
                if was_focused {
                    self.focus_surface(0);
                }
                return;
            }
            i += 1;
        }
    }

    pub fn active_surface_count(&self) -> u32 {
        let mut count = 0u32;
        let mut i = 0usize;
        while i < MAX_SHM_SURFACES {
            if self.surfaces[i].active {
                count += 1;
            }
            i += 1;
        }
        count
    }
}

impl Default for SurfaceTable {
    fn default() -> Self {
        Self::new()
    }
}
