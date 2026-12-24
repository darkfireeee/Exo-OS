//! USB driver: xHCI controllers, hubs, keyboards, mice and sticks.
//!
//! `descriptors` reads what a device says of itself, `ring` and `xhci` talk to the controller,
//! `files` answers the kernel about their files, `bus` follows the devices as they come and go, `storage` reads and writes the blocks of a stick.
//! `hw` is what they need from the machine: the tests give their own.

#![cfg_attr(not(test), no_std)]

pub mod bus;
pub mod descriptors;
pub mod files;
pub mod hw;
pub mod ring;
pub mod storage;
pub mod xhci;
