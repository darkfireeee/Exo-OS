//! # syscall/compat/mod.rs — ABI compatibility layer
//!
//! This submodule groups two complementary layers:
//!
//! | Module     | Role                                                          |
//! |------------|---------------------------------------------------------------|
//! | `linux`    | Translates removed / renamed Linux numbers                    |
//! | `posix`    | POSIX.1-2017 handlers + constants + arg validation            |
//!
//! ## Call Pipeline (dispatch.rs)
//!
//! ```text
//! dispatch()
//!   ├─ try_fast_path()          fast_path.rs
//!   ├─ translate_linux_nr()     compat::linux
//!   └─ get_handler()            table.rs  ←  compat::posix::get_posix_handler()
//! ```
//!
//! `dispatch.rs` calls `translate_linux_nr` to remap/block obsolete numbers,
//! then `get_handler` which delegates to `get_posix_handler` as a
//! secondary resort for POSIX numbers not included in the main table.

pub mod linux;
pub mod posix;
