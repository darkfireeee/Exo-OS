//! USB driver: xHCI controllers, hubs, keyboards and mice.
//!
//! `descriptors` reads what a device says of itself, `ring` and `xhci` talk to the controller,
//! `bus` follows the devices as they come and go. `hw` is what they need from the machine: the
//! tests give their own.

#![cfg_attr(not(test), no_std)]

pub mod bus;
pub mod descriptors;
pub mod hw;
pub mod ring;
pub mod xhci;
