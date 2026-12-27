//! One window: its pixels, its place, its events.

use crate::desktop;
use exo_syscall_abi as syscall;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShmPixelEncoding {
    Argb8888 = 0,
    Xrgb8888 = 1,
    Abgr8888 = 2,
    Xbgr8888 = 3,
    Rgb565 = 4,
    Rgb888 = 5,
    Bgr888 = 6,
}

impl ShmPixelEncoding {
    pub fn from_wl_shm_format(fmt: u32) -> Self {
        match fmt {
            0 | 0x34325241 => Self::Argb8888,
            1 | 0x34325258 => Self::Xrgb8888,
            2 | 0x34324241 => Self::Abgr8888,
            3 | 0x34324258 => Self::Xbgr8888,
            4 | 0x36314752 => Self::Rgb565,
            5 | 0x34324752 => Self::Rgb888,
            6 | 0x34324742 => Self::Bgr888,
            _ => Self::Argb8888,
        }
    }

    #[inline]
    pub fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::Rgb565 => 2,
            Self::Rgb888 | Self::Bgr888 => 3,
            _ => 4,
        }
    }
}

#[derive(Clone, Copy)]
pub struct PointerEventRecord {
    pub valid: bool,
    pub surface_idx: u8,
    pub surface_id: u32,
    pub sx: i32,
    pub sy: i32,
    pub button: u32,
    pub pressed: bool,
}

impl PointerEventRecord {
    pub const fn empty() -> Self {
        Self {
            valid: false,
            surface_idx: 0xFF,
            surface_id: 0,
            sx: 0,
            sy: 0,
            button: 0,
            pressed: false,
        }
    }
}

#[derive(Clone, Copy)]
pub enum UiAction {
    None,
    Redraw(u32, u32),
    StartDrag {
        surf_idx: usize,
        off_x: i32,
        off_y: i32,
    },
    StartResize {
        surf_idx: usize,
        start_mx: u32,
        start_my: u32,
        orig_w: u32,
        orig_h: u32,
    },
    StartTermSelect {
        surf_idx: usize,
    },
    Kickoff(desktop::KickoffAction),
    ClientPointer {
        surf_idx: usize,
        sx: i32,
        sy: i32,
    },
}

#[derive(Clone, Copy)]
pub struct CompositorSurface {
    pub active: bool,
    pub surface_id: u32,
    pub owner_pid: u32,
    pub shm_handle: u64,
    pub virt_addr: u64,
    pub buf_size_bytes: u64,
    pub buffer_offset: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub format: u32,
    pub z_order: u8,
    pub damaged: bool,
    pub damage: syscall::DamageRect,
    pub title: [u8; 32],
    pub title_len: u8,
    pub toplevel: bool,
    pub minimized: bool,
    pub maximized: bool,
    pub focused: bool,
    pub is_terminal: bool,
    pub is_root_compositor: bool,
    pub committed: bool,
}

impl CompositorSurface {
    pub const fn empty() -> Self {
        Self {
            active: false,
            surface_id: 0,
            owner_pid: 0,
            shm_handle: 0,
            virt_addr: 0,
            buf_size_bytes: 0,
            buffer_offset: 0,
            x: 80,
            y: 72,
            width: 0,
            height: 0,
            stride_bytes: 0,
            format: ShmPixelEncoding::Argb8888 as u32,
            z_order: 1,
            damaged: false,
            damage: syscall::DamageRect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            title: [0; 32],
            title_len: 0,
            toplevel: false,
            minimized: false,
            maximized: false,
            focused: false,
            is_terminal: false,
            is_root_compositor: false,
            committed: false,
        }
    }

    pub fn title_str(&self) -> &[u8] {
        let n = (self.title_len as usize).min(self.title.len());
        if n == 0 {
            b"ExoSurface"
        } else {
            &self.title[..n]
        }
    }
}
