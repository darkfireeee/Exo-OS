//! What the kernel asks `usb_server` about the files of a stick.
//!
//! Every question names the file by its path: the server keeps no list of open files, and a program
//! goes on after the server has started again. Paths and contents pass through a window in the memory of
//! the server; one question at a time.

/// Room for the paths at the start of the window, then for the contents.
pub const FILES_PATH_ROOM: usize = 8192;
pub const FILES_DATA_ROOM: usize = 64 * 1024;
pub const FILES_WINDOW_SIZE: usize = FILES_PATH_ROOM + FILES_DATA_ROOM;

pub const FILES_STAT: u32 = 1;
/// Up to `size` bytes at `offset`, put in the window.
pub const FILES_READ: u32 = 2;
/// The `size` bytes of the window go at `offset`.
pub const FILES_WRITE: u32 = 3;
pub const FILES_SET_SIZE: u32 = 4;
/// A file; a directory if `offset` is 1. The same for the next one.
pub const FILES_CREATE: u32 = 5;
pub const FILES_REMOVE: u32 = 6;
/// The path is followed by the new one, of `other` bytes.
pub const FILES_RENAME: u32 = 7;
/// Names from the number `offset`, as [`FilesName`], put in the window.
pub const FILES_LIST: u32 = 8;
/// Everything is on the stick when the answer comes.
pub const FILES_SYNC: u32 = 9;
/// `size`: all the room; `modified`: what is free.
pub const FILES_SPACE: u32 = 10;

pub const FILES_IS_DIRECTORY: u32 = 1;
pub const FILES_IS_READ_ONLY: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FilesRequest {
    /// 0: the kernel. It writes there the PID of any program that sends a message itself.
    pub sender_pid: u32,
    pub operation: u32,
    /// Number that the server gave to the volume: never the same for two sticks.
    pub volume: u64,
    pub offset: u64,
    /// Seconds since 1970, for what changes.
    pub now: i64,
    pub size: u32,
    pub path: u16,
    pub other: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FilesReply {
    /// 0, or an error as system calls give them.
    pub status: i64,
    pub size: u64,
    pub modified: i64,
    pub flags: u32,
    /// Number of names in the window.
    pub names: u32,
    /// Which file it is, whatever the way to write its path.
    pub id: u64,
}

/// Before each name of a list. Names follow each other without a gap.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FilesName {
    pub flags: u16,
    pub length: u16,
}

const _: () = assert!(core::mem::size_of::<FilesRequest>() == 40);
const _: () = assert!(core::mem::size_of::<FilesReply>() == 40);
const _: () = assert!(core::mem::size_of::<FilesName>() == 4);
