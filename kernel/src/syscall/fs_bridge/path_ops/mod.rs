//! # syscall/fs_bridge/path_ops/mod.rs — Path resolution, tree traversal, symlinks and metadata
//!
//! This module segregates filesystem traversal and manipulation logic into submodules:
//! - `resolution` : Path normalization, Blake3 hashing, traversal and directory indexing.
//! - `names`      : Hard links, identifiers still in use, removal of the last name.
//! - `operations` : POSIX VFS primitives (open, stat, lstat, fstat, mkdir, rmdir, unlink, rename, link).
//! - `symlinks`   : POSIX symbolic link handling and resolution (symlink, readlink).
//! - `give_back`  : A file as it was before an attack.
//! - `metadata`   : Directory reading (getdents64), permissions, attributes, statx, synchronization.

pub mod former;
pub mod give_back;
pub mod metadata;
pub mod names;
pub mod operations;
pub mod resolution;
pub mod symlinks;

pub use give_back::*;
pub use metadata::*;
pub use names::*;
pub use operations::*;
pub use resolution::*;
pub use symlinks::*;
