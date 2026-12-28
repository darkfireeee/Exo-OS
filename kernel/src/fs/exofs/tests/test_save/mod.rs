//! test_save — What a user must find on disk after a save, with or without a
//! power cut. Everything goes through the real POSIX calls (`fs_bridge`) and the
//! real epoch commit, on a simulated disk.

mod at_once;
mod cuts;
mod during;

mod former;
mod full;
mod given_up;
mod histories;
mod large;
mod mapped;
mod naming;
mod removed;
mod running;
mod support;
mod together;

