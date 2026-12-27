//! # arch/x86_64/irq/mod.rs
//!
//! GI-03 Driver Framework v10 IRQ routing.
//! Strict implementation: canonical types + full routing + watchdog.

pub mod pic;
pub mod routing;
pub mod types;
pub mod watchdog;

// Re-export public types
pub use types::{
    IpcEndpoint, IrqAckResult, IrqOwnerPid, IrqSourceKind, IrqVector,
};

// Re-export routing functions
pub use routing::{
    ack_irq_canonical as ack_irq,
    irq_error_to_errno, // Syscall helpers
    parse_irq_source_kind,
    sys_irq_register_canonical as sys_irq_register,
};
