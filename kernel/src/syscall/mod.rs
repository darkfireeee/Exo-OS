//! # kernel/src/syscall/mod.rs — Exo-OS syscall module
//!
//! ## Overview
//!
//! This module orchestrates the kernel's entire syscall interface.
//! It is structured into independent layers:
//!
//! ```text
//! ┌──────────────────────────────────────────────────────────┐
//! │  arch/x86_64/syscall.rs                                  │
//! │  syscall_rust_handler(frame)  ← Hardware SYSCALL         │
//! └──────────────────┬───────────────────────────────────────┘
//!                    │ direct call
//! ┌──────────────────▼───────────────────────────────────────┐
//! │  syscall::dispatch::dispatch(frame)                      │
//! │  ├─ number validation      numbers::is_valid_syscall()   │
//! │  ├─ fast-path              fast_path::try_fast_path()    │
//! │  ├─ compat translation     compat::translate_linux_nr()  │
//! │  ├─ dispatch table         table::get_handler()          │
//! │  └─ signal delivery        post_dispatch()               │
//! └──────────────────────────────────────────────────────────┘
//! ```
//!
//! ## Modules
//!
//! | Module       | Role                                              |
//! |--------------|---------------------------------------------------|
//! | `numbers`    | SYS_* constants and errno                         |
//! | `validation` | Safe types for userspace arguments                |
//! | `fast_path`  | Ultra-fast handlers (<150 cycles, lockless)       |
//! | `table`      | O(1) table + slow-path handlers                   |
//! | `dispatch`   | Full dispatch pipeline                            |
//! | `compat`     | linux.rs + posix.rs layers                        |
//!
//! ## Respected Architectural Rules
//!
//! - **SIGNAL-01 (DOC1)**: signal delivery only upon return to
//!   userspace, via `dispatch::post_dispatch()`.
//! - **SCHED-03 (DOC3)**: futex housed in `memory::utils::futex_table`.
//! - **regle_bonus**: lock ordering Memory < Sched < Security < IPC < FS
//!   (= Memory acquired first, FS acquired last); each `unsafe` preceded
//!   by `// SAFETY:`.
//! - **NO-ALLOC** on hot paths (`fast_path`, dispatch fast branch).

pub mod compat;
pub mod dispatch;
pub mod fast_path;
pub mod fs_bridge;
pub mod net_bridge;
pub mod server_window;
pub mod numbers;
pub mod table;
pub mod together;
pub mod validation;
// New modules — fixes BUG-01..BUG-09
pub mod errno;
pub mod handlers;

// ─────────────────────────────────────────────────────────────────────────────
// Public re-exports
// ─────────────────────────────────────────────────────────────────────────────

/// Validation types for userspace arguments.
pub use validation::USER_ADDR_MAX;

/// Dispatch statistics for monitoring.
pub use dispatch::dispatch_stats;

/// Fast-path statistics.

/// Compat statistics.

// Link to SyscallFrame defined in arch/

// ─────────────────────────────────────────────────────────────────────────────
// Global statistics aggregate
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use crate::syscall::fs_bridge::fs_getdents64;
    use crate::syscall::fs_bridge::fs_open;
    use crate::syscall::table::sys_exofs_open_by_path;
    use crate::syscall::table::sys_exofs_readdir;
    use exo_abi::SYS_EXOFS_OPEN_BY_PATH;
    use exo_abi::SYS_EXOFS_READDIR;
    use exo_abi::is_exofs_syscall;
    use super::*;
}
