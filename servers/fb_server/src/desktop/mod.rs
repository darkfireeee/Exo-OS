//! # `desktop.rs` — ExoCompositor Modern Plasma / Kickoff Desktop (Wayland / Strata)
//!
//! Renders the native Exo-OS Full-HD desktop into the RAM shadow backbuffer:
//! 1. High-resolution Bayer-dithered RGB565 wallpaper (`wallpaper_640x348_rgb565.bin`) scaled 3:1
//!    to `1920x1044` with fixed-point bilinear interpolation.
//! 2. Interactive `xdg_toplevel` Wayland windows (`ExoTerm - exosh (Wayland)` terminal
//!    and client SHM surfaces) composited in painter z-order with traffic-light controls & move/resize.
//! 3. Native Exo-OS Kickoff Application Launcher Menu (zero legacy external branding).
//! 4. Full-width bottom Plasma panel (`DOCK_BAR_H = 36`) with launcher emblem, quick icons,
//!    interactive window task pills (clickable to minimize/restore), live clipboard badge, and live UTC clock.
//! 5. Live CMOS RTC Calendar & system HUD cards (`ExoDoctor`, `ExoFS Storage`, `Wayland`, `About Exo-OS`).

mod clock;
mod draw;
mod icons;
mod menu;
mod render;
mod sizes;
mod state;

pub use clock::{RtcDateTime, civil_from_days, current_rtc_minute, rtc_now_utc};
#[cfg(target_os = "none")]
pub use clock::current_rtc_unix_secs;
#[cfg(not(target_os = "none"))]
pub use clock::current_rtc_unix_secs;
pub use draw::{
    blend_argb8888, blend_rgba_to_fb, draw_text_alpha, draw_text_alpha_7px, draw_text_micro,
    draw_text_micro_clipped, write_shadow_px,
};
pub use menu::{
    KICKOFF_CATEGORIES, KickoffAction, KickoffItem, kickoff_items_for_category, kickoff_layout,
};
pub use render::{
    render_bottom_panel_with_wayland, render_desktop_base_with_wayland, render_desktop_with_wayland,
    render_kickoff_menu, render_terminal_window_at, render_wallpaper, render_wallpaper_rect,
    render_wayland_window_chrome,
};
pub use sizes::{
    DOCK_BAR_H, HEADER_TOTAL_H, KICKOFF_CAT_PITCH, KICKOFF_CAT_Y_OFFSET, KICKOFF_H,
    KICKOFF_SIDEBAR_W, KICKOFF_W, KICKOFF_X, TERM_LEFT_X, TERM_RIGHT_MARGIN, TERM_TOP_Y, TOP_BAR_H,
    WIN_BOTTOM_MARGIN, WIN_LEFT_X, WIN_RIGHT_MARGIN, WIN_TITLE_H, WIN_TOP_Y,
};
pub use state::{DesktopState, DockOverlay};
