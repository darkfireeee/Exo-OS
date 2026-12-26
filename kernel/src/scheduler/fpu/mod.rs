// kernel/src/scheduler/fpu/mod.rs
//
// FPU scheduler module — logical separation of state / ASM instructions.
// arch/x86_64/cpu/fpu.rs = raw instructions (XSAVE/XRSTOR/FXSAVE).
// This module = policy (lazy, when to save, for which thread).

pub mod lazy;
pub mod save_restore;
pub mod state;

pub use save_restore::{
    clone_fpu_state, free_fpu_state, xsave_current,
};
