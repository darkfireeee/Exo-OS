//! # exo_shield::server — IPC server subsystem and NGAV orchestration
//!
//! Segregated modular organization:
//! - `protocol`    : IPC constants, envelope formats, statistics, and global counters
//! - `pipeline`    : Security hook processing pipeline, containment, and ML inference
//! - `gate`        : IPC authorization gate and capability verification
//! - `handlers`    : Individual IPC command handlers and dispatch table
//! - `feed`        : Kernel security event feed drainage (SYS_EXO_SHIELD_DRAIN)
//! - `maintenance` : Periodic maintenance tasks and scan scheduler

pub mod protocol;
pub mod pipeline;
pub mod gate;
pub mod handlers;
pub mod feed;
pub mod maintenance;

pub use protocol::*;
pub use pipeline::*;
pub use gate::*;
pub use handlers::*;
pub use feed::*;
pub use maintenance::*;
