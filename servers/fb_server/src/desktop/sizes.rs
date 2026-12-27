//! Where each thing is on the screen.

#[cfg(target_os = "none")]
use exo_syscall_abi as syscall;

pub(super) const WP_SRC_W: u32 = 640;
pub(super) const WP_SRC_H: u32 = 348;

pub const TOP_BAR_H: u32 = 0;
pub const WIN_TOP_Y: u32 = 64;
pub const WIN_TITLE_H: u32 = 24;
pub const TERM_TOP_Y: u32 = WIN_TOP_Y + WIN_TITLE_H + 6;
pub const WIN_LEFT_X: u32 = 500;
pub const TERM_LEFT_X: u32 = WIN_LEFT_X + 10;
pub const WIN_RIGHT_MARGIN: u32 = 14;
pub const TERM_RIGHT_MARGIN: u32 = WIN_RIGHT_MARGIN + 8;
pub const DOCK_BAR_H: u32 = 36;
pub const WIN_BOTTOM_MARGIN: u32 = DOCK_BAR_H + 6;
pub const HEADER_TOTAL_H: u32 = TERM_TOP_Y;

pub const KICKOFF_X: u32 = 8;
pub const KICKOFF_W: u32 = 460;
pub const KICKOFF_H: u32 = 520;
pub const KICKOFF_SIDEBAR_W: u32 = 154;
pub const KICKOFF_CAT_Y_OFFSET: u32 = 8;
pub const KICKOFF_CAT_PITCH: u32 = 38;

pub(super) const MICRO_W: u32 = 5;
pub(super) const MICRO_H: u32 = 7;
pub(super) const MICRO_ADV: u32 = 6;

pub(super) const HUD_W: u32 = 348;
pub(super) const HUD_H: u32 = 224;
