#![no_std]

pub mod exocordon;
// FIX-ROUTER-02 (exoos_ipc_incoherences.md §2): router and load_balancer
// were declared neither in lib.rs nor in main.rs — dead code never compiled,
// which hid the hardcoded syscall 302 and passing src_pid in the flags
// position. Both modules are now compiled with the crate.
pub mod load_balancer;
pub mod registry;
pub mod router;
pub mod security_gate;
