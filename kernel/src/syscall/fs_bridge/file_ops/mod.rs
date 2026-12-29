//! # syscall/fs_bridge/file_ops

#![allow(unused_imports)]

mod blobs;
mod ioctl;
mod map;
mod read_write;
mod shared;
mod whole;

pub use blobs::{
    blob_len, ensure_blob_exists, read_blob_at, read_blob_bytes_at, read_with_memory,
    resize_regular_blob, snapshot_blob, write_blob_at, write_blob_bytes_at,
};
pub(crate) use blobs::copy_blob_to_user;
pub use ioctl::fs_ioctl;
pub use map::fs_mmap_file;
pub use read_write::{
    fs_lseek, fs_pread64, fs_preadv, fs_pwrite64, fs_pwritev, fs_read, fs_readv, fs_write,
    fs_writev,
};
pub use shared::{
    shown_again,
    SHARED_BLOB_FRAMES, SharedBlobPage, SharedFrames, cut_shared_frames,
    get_or_alloc_shared_blob_frame, sync_all_shared_frames, sync_blob_write_to_shared_frames,
    is_written_in_memory, sync_shared_frames_to_blob,
};
pub use whole::{
    fs_copy_file_range, fs_fadvise64, fs_fallocate, fs_fsync, fs_ftruncate, fs_sendfile,
    fs_truncate,
};
