// kernel/src/process/signal/mod.rs
//
// Module signal/ — moved from scheduler/ (RULE SIGNAL-01 DOC1).
// POSIX signals = process lifecycle, not scheduling.

pub mod default;
pub mod delivery;
pub mod handler;
pub mod mask;
pub mod queue;
pub mod tcb;
pub mod wait;

pub use default::Signal;
pub use delivery::send_signal_to_pid;
