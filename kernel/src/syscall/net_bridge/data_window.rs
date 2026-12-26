//! # syscall/net_bridge/data_window.rs — Ring 0 <-> `network_server` 64 KiB `NET_DATA_WINDOW`

use spin::Mutex;

use crate::syscall::server_window::{ServerWindow, WindowGuard, WindowLock};

use super::{
    call_network, current_pid, make_msg_for, reply_u32, reply_u64, NET_DATA_WINDOW_MAX, NET_OP_HANDSHAKE,
};

pub(super) static NET_DATA_WINDOW_CACHE: Mutex<Option<ServerWindow>> = Mutex::new(None);
static NET_DATA_LOCK: WindowLock = WindowLock::new();

/// Serializes access to the window of `network_server`.
pub(super) fn lock_net_data_window() -> Result<WindowGuard<'static>, i64> {
    NET_DATA_LOCK.lock()
}

pub(super) fn ensure_net_data_window() -> Option<ServerWindow> {
    let cached = *NET_DATA_WINDOW_CACHE.lock();
    if let Some(window) = cached {
        if window.is_there() {
            return Some(window);
        }
        // Cached `network_server` PID exited (e.g., ExoPhoenix COLD_RESPAWN): drop stale
        // window cache so the handshake immediately rebinds to the respawned server PID.
        *NET_DATA_WINDOW_CACHE.lock() = None;
    }
    let msg = make_msg_for(current_pid(), NET_OP_HANDSHAKE, 0, 0, 0, 0, 0);
    let reply = call_network(&msg).ok()?;
    let len = reply_u32(&reply, 16) as usize;
    if reply.status < 0 || len > NET_DATA_WINDOW_MAX {
        return None;
    }
    let window = ServerWindow::new(reply_u32(&reply, 0), reply_u64(&reply, 8), len)?;
    *NET_DATA_WINDOW_CACHE.lock() = Some(window);
    super::link::open(reply_u32(&reply, 0), reply_u64(&reply, 24));
    Some(window)
}

/// The window of a server that is gone is of no use any more.
pub(super) fn or_forget(result: Result<(), i64>) -> Result<(), i64> {
    if result == Err(exo_abi::errno::ENETDOWN) {
        *NET_DATA_WINDOW_CACHE.lock() = None;
    }
    result
}
