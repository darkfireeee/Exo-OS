//! Files of removable disks: FAT12, FAT16, FAT32 and exFAT.
//!
//! A disk comes from anywhere: every number read from it is checked before it is used, nothing is
//! `unsafe`, and no loop follows the disk without a limit.
//!
//! These formats have no journal. The order of the writes makes that a disk unplugged at the wrong time
//! only loses what was being written: contents, then the table of clusters, then the name and the size.
//! See [`Volume::commit`].
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod date;
mod directory;
mod mount;
mod space;
mod store;
mod volume;

pub use directory::Entry;
pub use store::Disk;
pub use volume::{Space, Volume};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The disk refused, or is gone.
    Io,
    /// What the disk says makes no sense.
    Damaged,
    /// No volume of a known format.
    Unknown,
    NotFound,
    Exists,
    NotDirectory,
    IsDirectory,
    NotEmpty,
    NoSpace,
    /// More than the format can hold: 4 GiB in a FAT file.
    TooLarge,
    /// A name that the format cannot hold.
    BadName,
    ReadOnly,
    /// More than the memory can hold.
    NoMemory,
}

pub type Result<T> = core::result::Result<T, Error>;
