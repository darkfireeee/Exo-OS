// libs/exo-types/src/lib.rs
//
// File    : libs/exo_types/src/lib.rs
// Role    : no_std crate of shared ExoOS types — GI-01 Step 1.
//
// DEPENDENCIES: none (fundamental types)
//
// INVARIANTS:
//   - SRV-02: NO blake3 or chacha20poly1305 import in this crate.
//   - IPC-02: All protocol.rs types are Sized and fixed-size.
//   - CI    : grep -r 'blake3\|chacha20' libs/exo_types/ && exit 1
//
// SOURCE OF TRUTH:
//   ExoOS_Kernel_Types_v10.md §1-2, ExoOS_Architecture_v7.md §1.3,
//   ExoOS_Arborescence_V3.md §2, GI-01_Types_TCB_SSR.md

//! Shared ExoOS types crate — no_std.
//!
//! Contains the fundamental types of the ExoOS kernel (physical/virtual addresses,
//! capabilities, IPC messages, object identifiers…) shared across Ring 0, Ring 1, and Ring 3.
//!
//! **SRV-02**: This crate imports neither `blake3` nor `chacha20poly1305`.

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)] // Every unsafe fn must justify its unsafe blocks
#![warn(missing_docs)]
#![allow(clippy::new_without_default)] // const fn new() cannot impl Default

/// Typed physical and virtual addresses.
pub mod addr;
/// Capabilities, rights, and token verification.
pub mod cap;
/// Global constants (page size, reserved identifiers).
pub mod constants;
/// epoll ABI struct and event constants.
pub mod epoll;
/// Unified ExoOS/POSIX error codes.
pub mod error;
/// Fixed-size no_std vector (`FixedVec<T, N>`).
pub mod fixed_vec;
/// Strictly typed identifiers (Pid, Tid, Bdf, EndpointId).
pub mod ids;
/// Fixed-size no_std string (`FixedString<N>`).
pub mod fixed_string;
/// readv/writev-compatible `IoVec` I/O vectors.
pub mod iovec;
/// IPC messages (`IpcMessage`, `IpcEndpoint`).
pub mod ipc_msg;
/// ExoFS object identifiers (`ObjectId`).
pub mod object_id;
/// Linux poll(2) ABI descriptor (`PollFd`).
pub mod pollfd;
/// ExoPhoenix SSR constants and layout.
pub mod ssr_layout;

// ─── Public re-exports ────────────────────────────────────────────────────────
pub use addr::{IoVirtAddr, PhysAddr, VirtAddr};
pub use cap::{verify_cap_token, CapToken, CapabilityType, Rights};
pub use constants::{EXOFS_PAGE_SIZE, ZERO_BLOB_ID_4K};
pub use epoll::EpollEventAbi;
pub use error::ExoError;
pub use fixed_string::{FixedString, PathBuf, ServiceName};
pub use fixed_vec::FixedVec;
pub use ids::{Bdf, EndpointId, Pid, Tid};
pub use iovec::IoVec;
pub use ipc_msg::{IpcEndpoint, IpcMessage};
pub use object_id::ObjectId;
pub use pollfd::PollFd;
pub use ssr_layout::{SsrHeader, SSR_BASE_PHYS, SSR_MAGIC, SSR_MAX_CORES_LAYOUT, SSR_SIZE};
