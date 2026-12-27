//! The menu of the programs: its categories and its lines.

use crate::framebuffer::Framebuffer;
#[cfg(target_os = "none")]
use exo_syscall_abi as syscall;
use super::sizes::{
    DOCK_BAR_H, KICKOFF_CAT_PITCH, KICKOFF_H, KICKOFF_SIDEBAR_W, KICKOFF_W, KICKOFF_X,
};
use super::state::DockOverlay;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum KickoffAction {
    OpenTerminal,
    RunCmd(&'static [u8]),
    ToggleOverlay(DockOverlay),
    ClearTerminal,
    CloseMenu,
    Reboot,
    Shutdown,
}

#[derive(Clone, Copy)]
pub struct KickoffItem {
    pub title: &'static [u8],
    pub subtitle: &'static [u8],
    pub icon: u8,
    pub action: KickoffAction,
}

pub const KICKOFF_CATEGORIES: [&[u8]; 8] = [
    b"Favorites",
    b"All Applications",
    b"System & Security",
    b"Wayland & GUI",
    b"Development",
    b"Network & IPC",
    b"Storage & FS",
    b"Utilities",
];

static CAT_FAVORITES: [KickoffItem; 8] = [
    KickoffItem {
        title: b"ExoTerm (exosh)",
        subtitle: b"Wayland native interactive shell",
        icon: 0,
        action: KickoffAction::OpenTerminal,
    },
    KickoffItem {
        title: b"ExoDoctor Health",
        subtitle: b"Kernel, ExoShield & 19-service audit",
        icon: 6,
        action: KickoffAction::RunCmd(b"exo doctor\n"),
    },
    KickoffItem {
        title: b"Wayland Demo",
        subtitle: b"wayland-rs SHM & xdg_toplevel test",
        icon: 5,
        action: KickoffAction::RunCmd(b"exo wayland\n"),
    },
    KickoffItem {
        title: b"ExoFS Explorer",
        subtitle: b"Browse ExoFS v2 root & Storage HUD",
        icon: 3,
        action: KickoffAction::RunCmd(b"ls -la /\n"),
    },
    KickoffItem {
        title: b"Process & Task Top",
        subtitle: b"Inspect Ring 0/1 tasks & CPU ticks",
        icon: 1,
        action: KickoffAction::RunCmd(b"top\n"),
    },
    KickoffItem {
        title: b"Calendar & RTC",
        subtitle: b"Live CMOS UTC clock & calendar HUD",
        icon: 4,
        action: KickoffAction::ToggleOverlay(DockOverlay::Calendar),
    },
    KickoffItem {
        title: b"System Telemetry",
        subtitle: b"Display CPU, memory & Wayland stack",
        icon: 2,
        action: KickoffAction::RunCmd(b"exo info\n"),
    },
    KickoffItem {
        title: b"About Exo-OS",
        subtitle: b"Strata microkernel desktop overview",
        icon: 2,
        action: KickoffAction::ToggleOverlay(DockOverlay::About),
    },
];

static CAT_ALL_APPS: [KickoffItem; 8] = [
    KickoffItem {
        title: b"ExoTerm (exosh)",
        subtitle: b"Wayland native interactive shell",
        icon: 0,
        action: KickoffAction::OpenTerminal,
    },
    KickoffItem {
        title: b"ExoDoctor Diagnostics",
        subtitle: b"Live microkernel health verification",
        icon: 6,
        action: KickoffAction::RunCmd(b"exo doctor\n"),
    },
    KickoffItem {
        title: b"ExoShield",
        subtitle: b"Programs refused and confined",
        icon: 6,
        action: KickoffAction::RunCmd(b"exo shield\n"),
    },
    KickoffItem {
        title: b"ExoFS v2 Browser",
        subtitle: b"Storage HUD & BLAKE3/Ed25519 cache",
        icon: 3,
        action: KickoffAction::ToggleOverlay(DockOverlay::Storage),
    },
    KickoffItem {
        title: b"Wayland Compositor",
        subtitle: b"Wire v1.22 SHM & surface inspector",
        icon: 5,
        action: KickoffAction::ToggleOverlay(DockOverlay::Wayland),
    },
    KickoffItem {
        title: b"Calendar CLI & HUD",
        subtitle: b"Print live Gregorian UTC calendar",
        icon: 4,
        action: KickoffAction::RunCmd(b"calendar\n"),
    },
    KickoffItem {
        title: b"IPC Router Bench",
        subtitle: b"Measure 1000 zero-copy IPC heartbeats",
        icon: 1,
        action: KickoffAction::RunCmd(b"bench ipc 1000\n"),
    },
    KickoffItem {
        title: b"Loopback Ping",
        subtitle: b"ICMP echo test via network_server",
        icon: 5,
        action: KickoffAction::RunCmd(b"ping 127.0.0.1\n"),
    },
];

static CAT_SYSTEM: [KickoffItem; 7] = [
    KickoffItem {
        title: b"ExoDoctor HUD",
        subtitle: b"Open Ring 0 / Ring 1 status card",
        icon: 6,
        action: KickoffAction::ToggleOverlay(DockOverlay::Doctor),
    },
    KickoffItem {
        title: b"ExoShield Audit",
        subtitle: b"Zero-trust Ring 1 capability report",
        icon: 6,
        action: KickoffAction::RunCmd(b"exo shield\n"),
    },
    KickoffItem {
        title: b"Memory Info",
        subtitle: b"Frame allocator, heaps & slab pages",
        icon: 1,
        action: KickoffAction::RunCmd(b"meminfo\n"),
    },
    KickoffItem {
        title: b"Syscall Telemetry",
        subtitle: b"Kernel syscall invocation counters",
        icon: 1,
        action: KickoffAction::RunCmd(b"syscall-stat\n"),
    },
    KickoffItem {
        title: b"Process List (ps)",
        subtitle: b"Active tasks, UID/GID & memory",
        icon: 1,
        action: KickoffAction::RunCmd(b"ps\n"),
    },
    KickoffItem {
        title: b"Uname & Build",
        subtitle: b"Kernel architecture & version info",
        icon: 2,
        action: KickoffAction::RunCmd(b"uname -a\n"),
    },
    KickoffItem {
        title: b"About Exo-OS",
        subtitle: b"Show Strata desktop specifications",
        icon: 2,
        action: KickoffAction::ToggleOverlay(DockOverlay::About),
    },
];

static CAT_WAYLAND: [KickoffItem; 6] = [
    KickoffItem {
        title: b"Focus ExoTerm Window",
        subtitle: b"Restore & focus Wayland terminal",
        icon: 0,
        action: KickoffAction::OpenTerminal,
    },
    KickoffItem {
        title: b"Wayland Inspector HUD",
        subtitle: b"Monitor active SHM & xdg surfaces",
        icon: 5,
        action: KickoffAction::ToggleOverlay(DockOverlay::Wayland),
    },
    KickoffItem {
        title: b"Run wayland-rs Roundtrip",
        subtitle: b"memfd + SCM_RIGHTS + ARGB8888 test",
        icon: 5,
        action: KickoffAction::RunCmd(b"exo wayland\n"),
    },
    KickoffItem {
        title: b"Clear ExoTerm Console",
        subtitle: b"Reset terminal cell viewport",
        icon: 1,
        action: KickoffAction::ClearTerminal,
    },
    KickoffItem {
        title: b"Framebuffer Resolution",
        subtitle: b"Query active Full-HD GOP display",
        icon: 2,
        action: KickoffAction::RunCmd(b"exo fb\n"),
    },
    KickoffItem {
        title: b"Close Launcher Menu",
        subtitle: b"Reveal full desktop wallpaper",
        icon: 4,
        action: KickoffAction::CloseMenu,
    },
];

static CAT_DEV: [KickoffItem; 6] = [
    KickoffItem {
        title: b"ExoShell (exosh)",
        subtitle: b"Open interactive command shell",
        icon: 0,
        action: KickoffAction::OpenTerminal,
    },
    KickoffItem {
        title: b"Bench IPC (1000 ops)",
        subtitle: b"Roundtrip latency in ns/op",
        icon: 1,
        action: KickoffAction::RunCmd(b"bench ipc 1000\n"),
    },
    KickoffItem {
        title: b"Bench Scheduler (5000)",
        subtitle: b"Cooperative context switch timing",
        icon: 1,
        action: KickoffAction::RunCmd(b"bench sched 5000\n"),
    },
    KickoffItem {
        title: b"Bench Crypto (200 ops)",
        subtitle: b"RING1 CSPRNG & AEAD benchmark",
        icon: 6,
        action: KickoffAction::RunCmd(b"bench crypto 200\n"),
    },
    KickoffItem {
        title: b"Bench Filesystem (1 MiB)",
        subtitle: b"Sequential ExoFS write/read rate",
        icon: 3,
        action: KickoffAction::RunCmd(b"bench fs 1\n"),
    },
    KickoffItem {
        title: b"Shell Builtins Help",
        subtitle: b"List all exosh commands",
        icon: 2,
        action: KickoffAction::RunCmd(b"help\n"),
    },
];

static CAT_NETWORK: [KickoffItem; 5] = [
    KickoffItem {
        title: b"Ping Loopback",
        subtitle: b"Send 4 ICMP echo probes (Ctrl+C ok)",
        icon: 5,
        action: KickoffAction::RunCmd(b"ping 127.0.0.1\n"),
    },
    KickoffItem {
        title: b"Exo Network Check",
        subtitle: b"Verify TCP/UDP & loopback drivers",
        icon: 5,
        action: KickoffAction::RunCmd(b"exo net\n"),
    },
    KickoffItem {
        title: b"IPC Router Stats",
        subtitle: b"Endpoint queues & ring buffer load",
        icon: 1,
        action: KickoffAction::RunCmd(b"ipc-stat\n"),
    },
    KickoffItem {
        title: b"TCP Port Probe :80",
        subtitle: b"Test TCP connect handshake flow",
        icon: 5,
        action: KickoffAction::RunCmd(b"tcping 127.0.0.1 80\n"),
    },
    KickoffItem {
        title: b"Network Interfaces",
        subtitle: b"Inspect socket stack configuration",
        icon: 2,
        action: KickoffAction::RunCmd(b"exo info\n"),
    },
];

static CAT_STORAGE: [KickoffItem; 6] = [
    KickoffItem {
        title: b"ExoFS v2 Storage HUD",
        subtitle: b"Open live VFS & SHM status card",
        icon: 3,
        action: KickoffAction::ToggleOverlay(DockOverlay::Storage),
    },
    KickoffItem {
        title: b"List Root /",
        subtitle: b"Inspect root directory entries",
        icon: 3,
        action: KickoffAction::RunCmd(b"ls -la /\n"),
    },
    KickoffItem {
        title: b"Filesystem Usage (df)",
        subtitle: b"Block & inode utilization summary",
        icon: 3,
        action: KickoffAction::RunCmd(b"df\n"),
    },
    KickoffItem {
        title: b"Sync Filesystem",
        subtitle: b"Flush writeback buffers to disk",
        icon: 3,
        action: KickoffAction::RunCmd(b"sync\n"),
    },
    KickoffItem {
        title: b"Browse /sbin Services",
        subtitle: b"List Ring 1 microkernel servers",
        icon: 1,
        action: KickoffAction::RunCmd(b"ls /sbin\n"),
    },
    KickoffItem {
        title: b"Browse /bin Utilities",
        subtitle: b"List coreutils & system binaries",
        icon: 1,
        action: KickoffAction::RunCmd(b"ls /bin\n"),
    },
];

static CAT_UTILITIES: [KickoffItem; 6] = [
    KickoffItem {
        title: b"Calendar & Clock HUD",
        subtitle: b"Live CMOS RTC month grid overlay",
        icon: 4,
        action: KickoffAction::ToggleOverlay(DockOverlay::Calendar),
    },
    KickoffItem {
        title: b"Calendar CLI View",
        subtitle: b"Print UTC calendar in ExoTerm",
        icon: 4,
        action: KickoffAction::RunCmd(b"calendar\n"),
    },
    KickoffItem {
        title: b"Audio Chime Test",
        subtitle: b"Play AC97 / PC speaker test tone",
        icon: 2,
        action: KickoffAction::RunCmd(b"chime\n"),
    },
    KickoffItem {
        title: b"Clear Console",
        subtitle: b"Clear ExoTerm scroll viewport",
        icon: 0,
        action: KickoffAction::ClearTerminal,
    },
    KickoffItem {
        title: b"Sleep 5s (Ctrl+C Test)",
        subtitle: b"Interruptible wait test (press Ctrl+C)",
        icon: 1,
        action: KickoffAction::RunCmd(b"sleep 5000\n"),
    },
    KickoffItem {
        title: b"About Exo-OS",
        subtitle: b"Build & microkernel highlights",
        icon: 2,
        action: KickoffAction::ToggleOverlay(DockOverlay::About),
    },
];

pub fn kickoff_items_for_category(cat: u8) -> &'static [KickoffItem] {
    match cat {
        0 => &CAT_FAVORITES,
        1 => &CAT_ALL_APPS,
        2 => &CAT_SYSTEM,
        3 => &CAT_WAYLAND,
        4 => &CAT_DEV,
        5 => &CAT_NETWORK,
        6 => &CAT_STORAGE,
        _ => &CAT_UTILITIES,
    }
}

/// Returns `(mx, my, mw, mh, sidebar_w, cat_pitch, row_h)` adapted to viewport resolution.
pub fn kickoff_layout(fb: Framebuffer) -> (u32, u32, u32, u32, u32, u32, u32) {
    let dock_y = fb.height.saturating_sub(DOCK_BAR_H);
    let wide = fb.width >= 1280 && fb.height >= 720;
    let mw = if wide {
        KICKOFF_W
    } else {
        360u32.min(fb.width.saturating_sub(16))
    };
    let mh = if wide {
        KICKOFF_H
    } else {
        444u32.min(dock_y.saturating_sub(12))
    };
    let mx = if wide { KICKOFF_X } else { 6 };
    let my = dock_y.saturating_sub(mh + 4);
    let sidebar_w = if wide { KICKOFF_SIDEBAR_W } else { 130 };
    let cat_pitch = if wide { KICKOFF_CAT_PITCH } else { 32 };
    let row_h = if wide { 48 } else { 38 };
    (mx, my, mw, mh, sidebar_w, cat_pitch, row_h)
}
