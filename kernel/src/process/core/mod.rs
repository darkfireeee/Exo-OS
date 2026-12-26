// kernel/src/process/core/mod.rs
//
// Core submodule of the process/ module — fundamental types.
// Only depends on memory/ and scheduler/.

pub mod pcb;
pub mod pid;
pub mod registry;
pub mod stack_ranges;
pub mod tcb;

pub use pcb::ProcessControlBlock;
pub use tcb::ProcessThread;
