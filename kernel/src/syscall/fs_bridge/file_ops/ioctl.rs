//! `ioctl`.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::mem::size_of;
use spin::Mutex;

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::fs::exofs::syscall::{blob_load, blob_names, object_store};
use crate::syscall::validation::{copy_from_user, copy_to_user, read_user_typed, write_user_typed};
use super::super::{
    FIONBIO, FIONREAD, F_GETFL, F_SETFL, FsBridgeError, NOT_IN_FRONT, O_NONBLOCK,
    PSEUDO_EVENTFD_TAG, PSEUDO_NET_SOCKET_TAG, PSEUDO_PIPE_TAG, PSEUDO_SOCKET_TAG, TTY_MSG_IOCTL,
    TtyRequestWire, byte_queue, dgram_next_packet_len, errno_to_fs_error, eventfd_state,
    exofs_to_bridge_error, fd, fs_fcntl, is_fs_ready, is_pseudo_blob, is_tty_handle, owns_keyboard,
    resolve_fd, set_foreground, socket_is_dgram, socket_payload_len, special, tty_call,
};
use super::blobs::blob_len;

/// `ioctl(fd, request, arg)`.
#[inline]
pub fn fs_ioctl(fd: u32, request: u64, arg: u64, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let resolved = resolve_fd(pid, fd)?;

    // FIONBIO (0x5421): toggle O_NONBLOCK on any descriptor (files, pipes, sockets, TTY).
    if request == FIONBIO {
        if arg == 0 {
            return Err(FsBridgeError::Fault);
        }
        let nonblock_flag = read_user_typed::<i32>(arg).map_err(|_| FsBridgeError::Fault)?;
        let cur_flags = fs_fcntl(fd, F_GETFL, 0, pid)? as u32;
        let next_flags = if nonblock_flag != 0 {
            cur_flags | O_NONBLOCK
        } else {
            cur_flags & !O_NONBLOCK
        };
        let _ = fs_fcntl(fd, F_SETFL, next_flags as u64, pid)?;
        return Ok(0);
    }

    if is_tty_handle(resolved.handle) {
        if request == 0x5413 {
            // TIOCGWINSZ: struct winsize { u16 ws_row, ws_col, ws_xpixel, ws_ypixel }
            if arg == 0 {
                return Err(FsBridgeError::Fault);
            }
            let (px_w, px_h) = crate::arch::x86_64::framebuffer_early::user_framebuffer_info()
                .map(|(_, w, h, _, _, _, _)| (w, h))
                .unwrap_or((1920, 1080));
            let rows = (px_h.saturating_sub(240) / 16).clamp(24, u16::MAX as u32) as u16;
            let cols = (px_w.saturating_sub(520) / 8).clamp(80, u16::MAX as u32) as u16;
            let ws: [u16; 4] = [
                rows,
                cols,
                px_w.min(u16::MAX as u32) as u16,
                px_h.min(u16::MAX as u32) as u16,
            ];
            write_user_typed(arg, ws).map_err(|_| FsBridgeError::Fault)?;
            return Ok(0);
        }
        if request == 0x5401 {
            // TCGETS: query real line discipline state from tty_server and populate Linux termios (60 bytes).
            if arg == 0 {
                return Err(FsBridgeError::Fault);
            }
            let mut req = special::TtyRequestWire::zeroed();
            req.sender_pid = pid;
            req.msg_type = TTY_MSG_IOCTL;
            req.a = request;
            req.b = 0;
            let reply = special::tty_call(&req)?;
            if reply.status < 0 {
                return Err(errno_to_fs_error(reply.status));
            }
            let mode_bits = reply.signal; // bit 0 = echo, bit 1 = canonical
            let mut termios = [0u8; 60];
            let c_iflag: u32 = 0x0100; // ICRNL
            let c_oflag: u32 = 0x0001 | 0x0004; // OPOST | ONLCR
            let c_cflag: u32 = 0x0030 | 0x0080 | 0x000f; // CS8 | CREAD | B38400
            let mut c_lflag: u32 = 0x0001; // ISIG
            if (mode_bits & 1) != 0 {
                c_lflag |= 0x0008; // ECHO
            }
            if (mode_bits & 2) != 0 {
                c_lflag |= 0x0002; // ICANON
            }
            termios[0..4].copy_from_slice(&c_iflag.to_ne_bytes());
            termios[4..8].copy_from_slice(&c_oflag.to_ne_bytes());
            termios[8..12].copy_from_slice(&c_cflag.to_ne_bytes());
            termios[12..16].copy_from_slice(&c_lflag.to_ne_bytes());
            // c_cc starts at offset 17 in Linux x86_64 termios
            termios[17 + 0] = 3; // VINTR = ^C
            termios[17 + 1] = 28; // VQUIT = ^\
            termios[17 + 2] = 127; // VERASE = DEL
            termios[17 + 3] = 21; // VKILL = ^U
            termios[17 + 4] = 4; // VEOF = ^D
            termios[17 + 6] = 1; // VMIN = 1
            copy_to_user(arg as *mut u8, termios.as_ptr(), termios.len())
                .map_err(|_| FsBridgeError::Fault)?;
            return Ok(0);
        }
        if request == 0x5402 || request == 0x5403 || request == 0x5404 {
            if !special::owns_keyboard(pid) {
                return Err(special::NOT_IN_FRONT);
            }
            // TCSETS/TCSETSW/TCSETSF: accept either Linux termios* (>= 0x1000) or exosh raw mode bits (<= 3).
            let mode_bits = if arg <= 3 {
                arg
            } else {
                let mut termios = [0u8; 60];
                copy_from_user(termios.as_mut_ptr(), arg as *const u8, termios.len())
                    .map_err(|_| FsBridgeError::Fault)?;
                let c_lflag = u32::from_ne_bytes([
                    termios[12],
                    termios[13],
                    termios[14],
                    termios[15],
                ]);
                let echo = if (c_lflag & 0x0008) != 0 { 1u64 } else { 0 };
                let canon = if (c_lflag & 0x0002) != 0 { 2u64 } else { 0 };
                echo | canon
            };
            let mut req = special::TtyRequestWire::zeroed();
            req.sender_pid = pid;
            req.msg_type = TTY_MSG_IOCTL;
            req.a = request;
            req.b = mode_bits;
            let reply = special::tty_call(&req)?;
            if reply.status < 0 {
                return Err(errno_to_fs_error(reply.status));
            }
            return Ok(reply.status);
        }
        if request == 0x5410 {
            let group = u32::try_from(arg).map_err(|_| FsBridgeError::Invalid)?;
            special::set_foreground(pid, group)?;
            let mut req = special::TtyRequestWire::zeroed();
            req.sender_pid = pid;
            req.msg_type = TTY_MSG_IOCTL;
            req.a = request;
            req.b = arg;
            let reply = special::tty_call(&req)?;
            if reply.status < 0 {
                return Err(errno_to_fs_error(reply.status));
            }
            return Ok(reply.status);
        }
        return Err(FsBridgeError::NotTty);
    }
    let entry = OBJECT_TABLE
        .get(resolved.handle)
        .map_err(exofs_to_bridge_error)?;
    match request {
        FIONREAD => {
            if arg == 0 {
                return Err(FsBridgeError::Fault);
            }
            let available = if is_pseudo_blob(&entry.blob_id, PSEUDO_EVENTFD_TAG) {
                eventfd_state(entry.blob_id)
                    .map(|(value, _)| if value == 0 { 0 } else { 8 })
                    .unwrap_or(0)
            } else if is_pseudo_blob(&entry.blob_id, PSEUDO_PIPE_TAG) {
                byte_queue::len(&entry.blob_id)
            } else if is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG) {
                if socket_is_dgram(entry.blob_id) {
                    dgram_next_packet_len(entry.blob_id)
                } else {
                    socket_payload_len(entry.blob_id)
                }
            } else if is_pseudo_blob(&entry.blob_id, PSEUDO_NET_SOCKET_TAG) {
                crate::syscall::net_bridge::net_available_bytes_for_blob(entry.blob_id)
            } else {
                blob_len(&entry.blob_id)
                    .map_err(exofs_to_bridge_error)?
                    .saturating_sub(entry.cursor as usize)
            };
            write_user_typed(arg, available as i32).map_err(|_| FsBridgeError::Fault)?;
            Ok(0)
        }
        _ => Err(FsBridgeError::NotTty),
    }
}
