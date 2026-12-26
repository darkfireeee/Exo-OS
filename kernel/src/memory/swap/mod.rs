// kernel/src/memory/swap/mod.rs
//
// Swap module — page eviction and swap device management.

pub mod backend;

pub use backend::{
    SwapError, SwapSlot, SWAP_BACKEND,
};
