// kernel/src/process/lifecycle/mod.rs
//
// Submodule lifecycle/ — process/thread life cycle.

pub mod create;
pub mod exec;
pub mod exit;
pub mod fork;
pub mod next_program;
pub mod reap;
pub mod wait;

pub use create::{create_init_process_from_elf, CreateError};
pub use exec::{load_elf_for_boot, ExecError};
