//! # syscall/fs_bridge/special — Special & pseudo-filesystem descriptors
//!
//! Segregates TTY IPC, pseudo-blob lifecycle, `eventfd`, anonymous pipes and their bytes,
//! zero-copy `splice`/`tee`/`vmsplice`, and `AF_UNIX` stream/datagram/`SCM_RIGHTS` sockets.

pub mod byte_queue;
pub mod devices;
pub mod event_fds;
pub mod eventfd;
pub mod pipe;
pub mod pseudo_blob;
pub mod splice;
pub mod tty_bridge;
pub mod unix_socket;
pub mod waiting;

pub use devices::*;
pub use event_fds::*;
pub use eventfd::*;
pub use pipe::*;
pub use pseudo_blob::*;
pub use splice::*;
pub use tty_bridge::*;
pub use unix_socket::*;
