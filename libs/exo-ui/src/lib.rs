#![no_std]
//! # `exo-ui` — ExoOS 2D Graphics UI Engine
//!
//! Pure-Rust (`#![no_std]` + `alloc`), zero external dependencies, designed for both
//! software fallback and hardware backends (virtio-gpu / native GPU):
//! - [`color`]: Light/Dark neutral palettes, harmonized accents, and smooth transitions.
//! - [`canvas`]: anti-aliased vector primitives, blur, shadows, and harmonious backgrounds.
//! - [`font`]: 8-bit anti-aliased UTF-8 fonts (`.exofont`).
//! - [`charts`]: radial gauges, time-series curves, SLA bars, and 6-axis radar.
//! - [`text_edit`]: global clipboard, mouse/keyboard selection, `Ctrl+A/C/X/V/Z/Y`.
//! - [`widgets`]: geometry, native controls, option states, and context menus.

extern crate alloc;

pub mod canvas;
pub mod charts;
pub mod color;
pub mod font;
pub mod text_edit;
pub mod widgets;

pub use canvas::Canvas;
pub use color::{AccentPreset, AnimationMode, Color, Palette, Theme, ThemeMode};
pub use font::ExoFont;
pub use text_edit::{Clipboard, TextField};
pub use widgets::{ContextMenu, ContextMenuItem, OptionState, Rect};
