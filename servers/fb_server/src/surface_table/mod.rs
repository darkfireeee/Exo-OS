//! Stratum 1 `SurfaceGrant` / `DamageRect` scanout table for `fb_server` (S5B).
//!
//! All Wayland wire protocol parsing, `/run/user/wayland-0` socket I/O, and client SHM pool
//! validation live exclusively in Stratum 2 (`servers/exo_compositor`). This module owns:
//! - Bounded `SurfaceGrant` allocation, backing unmap cleanup, and damage scanout;
//! - Z-ordered compositing of committed surface grants and emergency terminal bounds.

mod compose;
mod ops;
mod pointer;
mod surface;
mod table;
mod windows;

pub use ops::{
    KernelSurfaceOps, MAX_SHM_SURFACES, SurfaceOps, is_console_service_class,
    validate_surface_dimensions,
};
pub use surface::{CompositorSurface, PointerEventRecord, ShmPixelEncoding, UiAction};
pub use table::SurfaceTable;
