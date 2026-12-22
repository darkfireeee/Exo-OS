//! Stratum 1 framebuffer MMIO guardian, RAM shadow buffer, and VirtIO-GPU flush bridge.

use core::sync::atomic::{AtomicBool, Ordering};
use exo_syscall_abi as syscall;

#[inline]
pub fn fill_buffer_rect(
    base: usize,
    row_stride: usize,
    x: u32,
    y: u32,
    x_end: u32,
    y_end: u32,
    bpp: usize,
    pixel: u32,
) {
    if base == 0 || x >= x_end || y >= y_end {
        return;
    }
    if bpp == 4 {
        let width = (x_end - x) as usize;
        let pixel64 = (pixel as u64) | ((pixel as u64) << 32);
        let mut row = y;
        while row < y_end {
            let row_base = base
                .saturating_add((row as usize).saturating_mul(row_stride))
                .saturating_add((x as usize).saturating_mul(4));
            let mut col = 0usize;
            while col < width {
                let addr = row_base + col * 4;
                // SAFETY: Caller (`Framebuffer::fill_rect_shadow` / `scroll_up_pixels_shadow`)
                // validated `Framebuffer::is_present()` (guaranteeing `height * stride * bpp <= size_bytes`)
                // and clamped `[x..x_end) x [y..y_end)` within framebuffer bounds.
                unsafe {
                    if col + 1 < width && (addr & 7) == 0 {
                        core::ptr::write(addr as *mut u64, pixel64);
                        col += 2;
                    } else {
                        core::ptr::write(addr as *mut u32, pixel);
                        col += 1;
                    }
                }
            }
            row = row.saturating_add(1);
        }
        return;
    }
    if bpp == 3 {
        let bytes = pixel.to_le_bytes();
        let width = (x_end - x) as usize;
        let mut row = y;
        while row < y_end {
            let row_base = base
                .saturating_add((row as usize).saturating_mul(row_stride))
                .saturating_add((x as usize).saturating_mul(3));
            let mut col = 0usize;
            while col < width {
                let addr = row_base.saturating_add(col.saturating_mul(3));
                // SAFETY: Caller validated `Framebuffer::is_present()` and clamped `[x..x_end) x [y..y_end)`.
                unsafe {
                    core::ptr::write(addr as *mut u8, bytes[0]);
                    core::ptr::write((addr + 1) as *mut u8, bytes[1]);
                    core::ptr::write((addr + 2) as *mut u8, bytes[2]);
                }
                col += 1;
            }
            row = row.saturating_add(1);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Framebuffer {
    pub virt_addr: u64,
    pub shadow_addr: u64,
    pub width: u32,
    pub height: u32,
    pub stride_pixels: u32,
    pub bpp: u32,
    pub format: u32,
    pub size_bytes: u64,
}

/// Hardware-burst 64-bit MMIO copy (`rep movsq` on x86_64).
///
/// # Safety
/// `src` and `dst` must be valid for `qwords * 8` bytes of non-overlapping reads/writes.
#[inline(always)]
unsafe fn copy_qwords_mmio(mut src: *const u64, mut dst: *mut u64, mut qwords: usize) {
    if qwords == 0 {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: Caller guarantees non-overlapping valid `src` and `dst` spans of `qwords * 8` bytes.
        unsafe {
            core::arch::asm!(
                "rep movsq",
                inout("rsi") src,
                inout("rdi") dst,
                inout("rcx") qwords,
                options(nostack, preserves_flags)
            );
        }
        let _ = (src, dst, qwords);
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let mut i = 0usize;
        while i < qwords {
            // SAFETY: Caller guarantees non-overlapping valid `src` and `dst` spans of `qwords * 8` bytes.
            unsafe {
                core::ptr::write_volatile(dst.add(i), core::ptr::read(src.add(i)));
            }
            i += 1;
        }
    }
}

impl Framebuffer {
    pub const fn absent() -> Self {
        Self {
            virt_addr: 0,
            shadow_addr: 0,
            width: 0,
            height: 0,
            stride_pixels: 0,
            bpp: 0,
            format: 0,
            size_bytes: 0,
        }
    }

    /// Validates that the framebuffer geometry fits strictly inside `size_bytes`
    /// with a supported pixel depth (24-bit or 32-bit, i.e., 3 or 4 bytes per pixel).
    #[inline]
    pub fn is_present(self) -> bool {
        if self.virt_addr == 0
            || self.width == 0
            || self.height == 0
            || self.stride_pixels < self.width
            || self.size_bytes == 0
        {
            return false;
        }
        let bpp_bytes = self.bytes_per_pixel();
        if bpp_bytes != 3 && bpp_bytes != 4 {
            return false;
        }
        let Some(row_bytes) = (self.stride_pixels as u64).checked_mul(bpp_bytes as u64) else {
            return false;
        };
        let Some(required_bytes) = row_bytes.checked_mul(self.height as u64) else {
            return false;
        };
        required_bytes <= self.size_bytes && self.size_bytes <= usize::MAX as u64
    }

    #[inline]
    pub fn draw_target_base(self) -> usize {
        if self.shadow_addr != 0 {
            self.shadow_addr as usize
        } else {
            self.virt_addr as usize
        }
    }

    #[inline]
    pub fn bytes_per_pixel(self) -> u32 {
        ((self.bpp.saturating_add(7)) / 8).max(1)
    }

    #[inline]
    pub fn encode(self, r: u8, g: u8, b: u8) -> u32 {
        match self.format {
            1 => ((b as u32) << 16) | ((g as u32) << 8) | (r as u32),
            _ => ((r as u32) << 16) | ((g as u32) << 8) | (b as u32),
        }
    }

    #[inline]
    pub fn pixel_offset(self, x: u32, y: u32) -> Option<usize> {
        if !self.is_present() || x >= self.width || y >= self.height {
            return None;
        }
        let bpp = self.bytes_per_pixel() as usize;
        let offset = (y as usize)
            .checked_mul(self.stride_pixels as usize)?
            .checked_add(x as usize)?
            .checked_mul(bpp)?;
        if offset.checked_add(bpp)? <= self.size_bytes as usize {
            Some(offset)
        } else {
            None
        }
    }

    #[inline]
    pub fn put_pixel_direct(self, x: u32, y: u32, pixel: u32) {
        let Some(offset) = self.pixel_offset(x, y) else {
            return;
        };
        let bpp = self.bytes_per_pixel();
        let bytes = pixel.to_le_bytes();
        if self.shadow_addr != 0 {
            let s_addr = (self.shadow_addr as usize).saturating_add(offset);
            // SAFETY: `pixel_offset` verified `offset + bpp <= self.size_bytes` for the shadow buffer.
            unsafe {
                match bpp {
                    4 => core::ptr::write(s_addr as *mut u32, pixel),
                    3 => {
                        core::ptr::write(s_addr as *mut u8, bytes[0]);
                        core::ptr::write((s_addr + 1) as *mut u8, bytes[1]);
                        core::ptr::write((s_addr + 2) as *mut u8, bytes[2]);
                    }
                    _ => {}
                }
            }
        }
        let addr = (self.virt_addr as usize).saturating_add(offset);
        // SAFETY: `pixel_offset` verified `offset + bpp <= self.size_bytes` for the MMIO framebuffer.
        unsafe {
            match bpp {
                4 => core::ptr::write_volatile(addr as *mut u32, pixel),
                3 => {
                    core::ptr::write_volatile(addr as *mut u8, bytes[0]);
                    core::ptr::write_volatile((addr + 1) as *mut u8, bytes[1]);
                    core::ptr::write_volatile((addr + 2) as *mut u8, bytes[2]);
                }
                _ => {}
            }
        }
    }

    #[inline]
    pub fn read_pixel(self, x: u32, y: u32) -> u32 {
        let Some(offset) = self.pixel_offset(x, y) else {
            return 0;
        };
        let base = self.draw_target_base();
        let addr = base.saturating_add(offset);
        // SAFETY: `pixel_offset` verified `offset + bpp <= self.size_bytes` inside the mapped buffer.
        unsafe {
            match self.bytes_per_pixel() {
                4 => core::ptr::read(addr as *const u32),
                3 => {
                    let b0 = core::ptr::read(addr as *const u8);
                    let b1 = core::ptr::read((addr + 1) as *const u8);
                    let b2 = core::ptr::read((addr + 2) as *const u8);
                    u32::from_le_bytes([b0, b1, b2, 0])
                }
                _ => 0,
            }
        }
    }

    #[inline]
    pub fn fill_rect_shadow(self, x: u32, y: u32, w: u32, h: u32, pixel: u32) {
        if !self.is_present() || w == 0 || h == 0 {
            return;
        }
        let x_end = x.saturating_add(w).min(self.width);
        let y_end = y.saturating_add(h).min(self.height);
        if x >= x_end || y >= y_end {
            return;
        }
        let bpp = self.bytes_per_pixel() as usize;
        let row_stride = (self.stride_pixels as usize).saturating_mul(bpp);
        fill_buffer_rect(
            self.draw_target_base(),
            row_stride,
            x,
            y,
            x_end,
            y_end,
            bpp,
            pixel,
        );
    }

    pub fn flush_rows(self, y_min: u32, y_max: u32) {
        if !self.is_present() || self.shadow_addr == 0 || y_min >= y_max {
            return;
        }
        let y0 = y_min.min(self.height) as usize;
        let y1 = y_max.min(self.height) as usize;
        if y0 >= y1 {
            return;
        }
        let bpp = self.bytes_per_pixel() as usize;
        let row_stride = (self.stride_pixels as usize).saturating_mul(bpp);
        let offset = y0.saturating_mul(row_stride);
        let len = (y1 - y0)
            .saturating_mul(row_stride)
            .min((self.size_bytes as usize).saturating_sub(offset));
        if len == 0 {
            return;
        }
        // SAFETY: `offset + len <= self.size_bytes` and shadow/MMIO buffers are disjoint mappings.
        unsafe {
            let src = (self.shadow_addr as usize + offset) as *const u64;
            let dst = (self.virt_addr as usize + offset) as *mut u64;
            let qwords = len / 8;
            copy_qwords_mmio(src, dst, qwords);
            let rem_start = qwords * 8;
            let src_b = (self.shadow_addr as usize + offset + rem_start) as *const u8;
            let dst_b = (self.virt_addr as usize + offset + rem_start) as *mut u8;
            let mut b = 0usize;
            while rem_start + b < len {
                core::ptr::write_volatile(dst_b.add(b), core::ptr::read(src_b.add(b)));
                b += 1;
            }
        }
    }

    pub fn flush_rect(self, x: u32, y: u32, w: u32, h: u32) {
        if !self.is_present() || self.shadow_addr == 0 || w == 0 || h == 0 {
            return;
        }
        let bpp = self.bytes_per_pixel() as usize;
        let mut x0 = x.min(self.width) as usize;
        let mut x1 = (x.saturating_add(w)).min(self.width) as usize;
        // Align 32-bit x-bounds to 8-byte (2-pixel) boundaries so scanlines hit rep movsq.
        if bpp == 4 {
            x0 &= !1;
            x1 = (x1.saturating_add(1)).min(self.width as usize) & !1;
            if x1 <= x0 {
                x1 = (x.saturating_add(w)).min(self.width) as usize;
            }
        }
        let y0 = y.min(self.height) as usize;
        let y1 = (y.saturating_add(h)).min(self.height) as usize;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let stride = (self.stride_pixels as usize).saturating_mul(bpp);
        let copy_bytes = (x1 - x0).saturating_mul(bpp);
        let max_bytes = self.size_bytes as usize;

        if x0 == 0 && copy_bytes == stride {
            let offset = y0.saturating_mul(stride);
            let total_bytes = (y1 - y0)
                .saturating_mul(stride)
                .min(max_bytes.saturating_sub(offset));
            if total_bytes == 0 {
                return;
            }
            let qwords = total_bytes / 8;
            let rem_start = qwords * 8;
            // SAFETY: `offset + total_bytes <= self.size_bytes` across disjoint shadow and MMIO mappings.
            unsafe {
                copy_qwords_mmio(
                    (self.shadow_addr as usize + offset) as *const u64,
                    (self.virt_addr as usize + offset) as *mut u64,
                    qwords,
                );
                let src_b = (self.shadow_addr as usize + offset + rem_start) as *const u8;
                let dst_b = (self.virt_addr as usize + offset + rem_start) as *mut u8;
                let mut b = 0usize;
                while rem_start + b < total_bytes {
                    core::ptr::write_volatile(dst_b.add(b), core::ptr::read(src_b.add(b)));
                    b += 1;
                }
            }
            return;
        }

        let mut row_y = y0;
        while row_y < y1 {
            let offset = row_y
                .saturating_mul(stride)
                .saturating_add(x0.saturating_mul(bpp));
            let row_len = copy_bytes.min(max_bytes.saturating_sub(offset));
            if row_len == 0 {
                break;
            }
            // SAFETY: `offset + row_len <= self.size_bytes` across disjoint shadow and MMIO mappings.
            unsafe {
                let mut src_addr = self.shadow_addr as usize + offset;
                let mut dst_addr = self.virt_addr as usize + offset;
                let mut rem = row_len;
                if rem >= 8 && (dst_addr & 7) == 0 && (src_addr & 7) == 0 {
                    let qwords = rem / 8;
                    copy_qwords_mmio(src_addr as *const u64, dst_addr as *mut u64, qwords);
                    let moved = qwords * 8;
                    src_addr += moved;
                    dst_addr += moved;
                    rem -= moved;
                }
                while rem >= 4 && (dst_addr & 3) == 0 && (src_addr & 3) == 0 {
                    core::ptr::write_volatile(
                        dst_addr as *mut u32,
                        core::ptr::read(src_addr as *const u32),
                    );
                    src_addr += 4;
                    dst_addr += 4;
                    rem -= 4;
                }
                while rem > 0 {
                    core::ptr::write_volatile(
                        dst_addr as *mut u8,
                        core::ptr::read(src_addr as *const u8),
                    );
                    src_addr += 1;
                    dst_addr += 1;
                    rem -= 1;
                }
            }
            row_y += 1;
        }
    }

    pub fn scroll_up_pixels_shadow(
        self,
        x_left: u32,
        x_right: u32,
        y_top: u32,
        y_bottom: u32,
        dy: u32,
        fill: u32,
    ) {
        if dy == 0
            || y_top >= y_bottom
            || y_bottom > self.height
            || dy >= (y_bottom - y_top)
            || x_left >= x_right
            || x_right > self.width
            || !self.is_present()
        {
            return;
        }
        let bpp = self.bytes_per_pixel() as usize;
        let row_stride = (self.stride_pixels as usize).saturating_mul(bpp);
        let row_copy_bytes = ((x_right - x_left) as usize).saturating_mul(bpp);
        let x_offset_bytes = (x_left as usize).saturating_mul(bpp);
        let copy_rows = (y_bottom - y_top).saturating_sub(dy) as usize;
        let base = self.draw_target_base();

        let mut r = 0usize;
        while r < copy_rows {
            let dst_y = (y_top as usize) + r;
            let src_y = dst_y + (dy as usize);
            let dst_addr = base + dst_y * row_stride + x_offset_bytes;
            let src_addr = base + src_y * row_stride + x_offset_bytes;
            // SAFETY: `is_present()` guarantees the entire `height * stride * bpp` buffer is mapped,
            // and `src_y < y_bottom <= self.height` and `x_right <= self.width`.
            unsafe {
                core::ptr::copy(src_addr as *const u8, dst_addr as *mut u8, row_copy_bytes);
            }
            r += 1;
        }
        fill_buffer_rect(
            base,
            row_stride,
            x_left,
            y_bottom - dy,
            x_right,
            y_bottom,
            bpp,
            fill,
        );
    }
}

static VIRTIO_GPU_HW_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn virtio_gpu_hw_active() -> bool {
    VIRTIO_GPU_HW_ACTIVE.load(Ordering::Acquire)
}

/// Probe `virtio_drivers` (endpoint 13) once to detect active VirtIO-GPU 1.2 PCI hardware.
pub fn probe_virtio_gpu_status() {
    #[repr(C)]
    struct VirtioReq {
        sender_pid: u32,
        msg_type: u32,
        payload: [u8; syscall::IPC_INLINE_PAYLOAD_SIZE],
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct VirtioReply {
        status: i64,
        backend_ready: u32,
        queue_count: u32,
        flags: u32,
        _pad: [u8; 44],
    }
    // SAFETY: `SYS_GETPID` is a side-effect-free read-only syscall.
    let pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) } as u32;
    if pid == 0 {
        return;
    }
    let reply_ep = ((pid as u64) << 32) | 2;
    let mut payload = [0u8; syscall::IPC_INLINE_PAYLOAD_SIZE];
    payload[0..8].copy_from_slice(&reply_ep.to_le_bytes());
    let req = VirtioReq {
        sender_pid: pid,
        msg_type: 1, // VIRTIO_MSG_STATUS
        payload,
    };
    let send_flags = syscall::ipc_send_timeout_flags(40);
    // SAFETY: `req` is a valid stack-allocated 200-byte IPC envelope for `SYS_IPC_SEND`.
    let send_rc = unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            13,
            &req as *const VirtioReq as u64,
            core::mem::size_of::<VirtioReq>() as u64,
            send_flags,
            0,
            0,
        )
    };
    if send_rc < 0 {
        return;
    }
    let mut rep = VirtioReply {
        status: -1,
        backend_ready: 0,
        queue_count: 0,
        flags: 0,
        _pad: [0; 44],
    };
    // SAFETY: `rep` is a valid mutable 64-byte reply buffer for `SYS_IPC_RECV`.
    let recv_rc = unsafe {
        syscall::syscall4(
            syscall::SYS_IPC_RECV,
            reply_ep,
            &mut rep as *mut VirtioReply as u64,
            core::mem::size_of::<VirtioReply>() as u64,
            syscall::IPC_FLAG_TIMEOUT | 60,
        )
    };
    if recv_rc >= core::mem::size_of::<VirtioReply>() as i64
        && rep.status == 0
        && (rep.flags & 1) != 0
    {
        VIRTIO_GPU_HW_ACTIVE.store(true, Ordering::Release);
        syscall::boot_log(b"fb_server: VirtIO-GPU 1.2 hardware backend detected\n");
    }
}

const ENABLE_VIRTIO_GPU_IPC_NOTIFY: bool = false;

pub fn notify_virtio_gpu_flush(x: u32, y: u32, w: u32, h: u32) {
    if !ENABLE_VIRTIO_GPU_IPC_NOTIFY {
        return;
    }
    #[repr(C)]
    struct VirtioReq {
        sender_pid: u32,
        msg_type: u32,
        payload: [u8; syscall::IPC_INLINE_PAYLOAD_SIZE],
    }
    let mut req = VirtioReq {
        sender_pid: 0,
        msg_type: syscall::VIRTIO_GPU_MSG_TRANSFER_FLUSH,
        payload: [0; syscall::IPC_INLINE_PAYLOAD_SIZE],
    };
    req.payload[0..4].copy_from_slice(&x.to_le_bytes());
    req.payload[4..8].copy_from_slice(&y.to_le_bytes());
    req.payload[8..12].copy_from_slice(&w.to_le_bytes());
    req.payload[12..16].copy_from_slice(&h.to_le_bytes());

    let send_flags = syscall::ipc_send_timeout_flags(4);
    // SAFETY: `req` is a valid stack-allocated 200-byte IPC envelope for `SYS_IPC_SEND`.
    unsafe {
        let _ = syscall::syscall6(
            syscall::SYS_IPC_SEND,
            13,
            &req as *const VirtioReq as u64,
            core::mem::size_of::<VirtioReq>() as u64,
            send_flags,
            0,
            0,
        );
    }
}

pub fn notify_virtio_gpu_move_cursor(x: u32, y: u32) {
    if !ENABLE_VIRTIO_GPU_IPC_NOTIFY {
        return;
    }
    #[repr(C)]
    struct VirtioCursorReq {
        sender_pid: u32,
        msg_type: u32,
        payload: [u8; syscall::IPC_INLINE_PAYLOAD_SIZE],
    }
    let mut req = VirtioCursorReq {
        sender_pid: 0,
        msg_type: syscall::VIRTIO_GPU_MSG_MOVE_CURSOR,
        payload: [0; syscall::IPC_INLINE_PAYLOAD_SIZE],
    };
    req.payload[0..4].copy_from_slice(&x.to_le_bytes());
    req.payload[4..8].copy_from_slice(&y.to_le_bytes());

    let send_flags = syscall::ipc_send_timeout_flags(4);
    // SAFETY: `req` is a valid stack-allocated 200-byte IPC envelope for `SYS_IPC_SEND`.
    unsafe {
        let _ = syscall::syscall6(
            syscall::SYS_IPC_SEND,
            13,
            &req as *const VirtioCursorReq as u64,
            core::mem::size_of::<VirtioCursorReq>() as u64,
            send_flags,
            0,
            0,
        );
    }
}
