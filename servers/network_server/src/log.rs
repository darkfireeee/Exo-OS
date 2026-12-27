//! Lines for the journal.

use core::cell::UnsafeCell;
use core::panic::PanicInfo;

use spin::Mutex;

use buf_pool::{NetBufPool, PACKET_OFFSET};
use dhcp::DhcpAction;
use super::driver_link::DriverLink;
use super::transient_drain::IsolationState;
use protocol::{
    parse_driver_ctrl, parse_net_msg, parse_policy_ctrl, parse_raw_call, recv_raw, register_endpoint, send_rpc_reply,
    send_rpc_reply_with_data, DriverCtrlMsg, MacReplyMsg, NetMsg, NetReply, PacketsMsg,
    NET_CTRL_MAC_REPLY, NET_CTRL_RX_READY,
    NET_DATA_WINDOW_SIZE, NET_FLAG_USE_DATA_WINDOW, NET_INLINE_DATA_MAX, NET_OP_ACCEPT,
    NET_OP_BIND, NET_OP_CLOSE, NET_OP_CONNECT, NET_OP_GETPEERNAME, NET_OP_GETSOCKNAME,
    NET_OP_GETSOCKOPT, NET_OP_HANDSHAKE, NET_OP_LISTEN, NET_OP_OPEN, NET_OP_POLL, NET_OP_RECVFROM,
    NET_OP_RECVMSG, NET_OP_SENDMSG, NET_OP_SENDTO, NET_OP_SETSOCKOPT, NET_OP_SHUTDOWN,
    NET_OP_SOCKETPAIR, RAW_MSG_SIZE,
};
use policy_gate::{PolicyGate, Verdict};
use routing::RouteTable;
use exo_syscall_abi::Ip;
use super::smoltcp_iface::{SmoltcpIface, TcpConnectStatus};
use socket_table::{
    report_no_answer, SocketKind, SocketSnapshot, SocketState, SocketTable, MAX_SOCKETS,
};
use stats::NetStats;
use tcp_store::TcpStateStore;
use super::virtio_device::ExoNetDevice;


/// A line of the journal, cut if it is too long.
pub(super) struct Line {
    pub(super) bytes: [u8; 256],
    pub(super) size: usize,
}

impl core::fmt::Write for Line {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let room = &mut self.bytes[self.size..];
        let size = text.len().min(room.len());
        room[..size].copy_from_slice(&text.as_bytes()[..size]);
        self.size += size;
        Ok(())
    }
}

pub(super) fn log_line(text: core::fmt::Arguments) {
    let mut line = Line { bytes: [0; 256], size: 0 };
    // Never fails.
    let _ = core::fmt::write(&mut line, text);
    debug_write(&line.bytes[..line.size]);
}

pub(super) fn debug_write(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    unsafe {
        let _ = exo_syscall_abi::syscall3(
            exo_syscall_abi::SYS_EXO_LOG,
            bytes.as_ptr() as u64,
            bytes.len() as u64,
            1,
        );
    }
}

pub(super) fn debug_errno(prefix: &[u8], err: i64) {
    debug_write(prefix);
    let negative = err < 0;
    let mut value = if negative {
        err.wrapping_neg() as u64
    } else {
        err as u64
    };
    if negative {
        debug_write(b"-");
    }
    let mut digits = [0u8; 20];
    let mut pos = digits.len();
    if value == 0 {
        pos -= 1;
        digits[pos] = b'0';
    } else {
        while value != 0 {
            pos -= 1;
            digits[pos] = b'0' + (value % 10) as u8;
            value /= 10;
        }
    }
    debug_write(&digits[pos..]);
    debug_write(b"\n");
}
