#![no_std]
#![no_main]
#![allow(dead_code)]

//! network_server V5 -- ExoNet IPC network server + 64 KiB window + 127.0.0.1 loopback + DHCP.

mod calls;
mod log;
mod policy;
mod service;
mod settings;

use core::cell::UnsafeCell;
use core::panic::PanicInfo;

use spin::Mutex;

use buf_pool::{NetBufPool, PACKET_OFFSET};
use dhcp::DhcpAction;
use driver_link::DriverLink;
use transient_drain::IsolationState;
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
use smoltcp_iface::{SmoltcpIface, TcpConnectStatus};
use socket_table::{
    report_no_answer, SocketKind, SocketSnapshot, SocketState, SocketTable, MAX_SOCKETS,
};
use stats::NetStats;
use tcp_store::TcpStateStore;
use virtio_device::ExoNetDevice;
use log::debug_errno;
use service::NetworkService;

pub(crate) use exo_network_server::{
    buf_pool, dhcp, links, loopback_dev, martian, mss, ndp, places, policy_gate, protocol, routing, socket_table, stats, tcp_store,
    watched,
};

mod driver_link;
mod smoltcp_iface;
mod transient_drain;
mod virtio_device;

static NETWORK_SERVICE: Mutex<NetworkService> = Mutex::new(NetworkService::new());

#[no_mangle]
pub extern "C" fn _start() -> ! {
    register_endpoint();
    smoltcp_iface::read_clock();
    if let Err(errno) = smoltcp_iface::make_tcp_memory() {
        debug_errno(b"network_server: no memory for the connections, errno ", errno);
        // `init` starts it again.
        panic!("no memory");
    }
    {
        let mut service = NETWORK_SERVICE.lock();
        service.sockets.set_port_secret(smoltcp_iface::random_u64());
        service.bootstrap();
    }

    let mut raw = [0u8; RAW_MSG_SIZE];
    // The driver has said something, and what it needs is not done yet. Its next messages first: all the rest is done
    // once for all of them.
    let mut is_behind = false;
    loop {
        if !is_behind {
            NETWORK_SERVICE.lock().serve_links();
        }
        // A message does not wait behind links that never stop ringing.
        let may_sleep = !is_behind && smoltcp_iface::LINKS.bells.sleep();
        let received = recv_raw(&mut raw, may_sleep);
        smoltcp_iface::LINKS.bells.wake();
        // An error of the kernel: nothing has come.
        let n = received.unwrap_or(0);
        if n == 0 || raw[..n] == *exo_syscall_abi::LINK_BELL {
            smoltcp_iface::read_clock();
            let mut service = NETWORK_SERVICE.lock();
            let is_quiet = n == 0 && may_sleep;
            if core::mem::take(&mut is_behind) || is_quiet { service.tick() } else { service.tick_if_late() }
            if is_quiet {
                service.flush_all();
            }
            continue;
        }

        let call = parse_raw_call(&raw[..n]);
        if let Some(ctrl) = parse_driver_ctrl(&raw[..n]).filter(|_| call.is_none()) {
            let mut service = NETWORK_SERVICE.lock();
            service.handle_driver_ctrl(ctrl);
            is_behind = service.has_room_for_packets();
            if !is_behind {
                smoltcp_iface::read_clock();
                service.tick();
            }
            continue;
        }
        smoltcp_iface::read_clock();
        if core::mem::take(&mut is_behind) {
            NETWORK_SERVICE.lock().tick();
        }
        if let Some(call) = call {
            let (reply, data, data_len) = {
                let mut service = NETWORK_SERVICE.lock();
                service.dispatch_raw_call(call.payload)
            };
            let _ = if data_len == 0 {
                send_rpc_reply(call.reply_ep, call.cookie, &reply)
            } else {
                send_rpc_reply_with_data(call.reply_ep, call.cookie, &reply, &data[..data_len])
            };
            NETWORK_SERVICE.lock().after_answer(call.payload, reply.status);
        } else if let Some(ctrl) = parse_policy_ctrl(&raw[..n]) {
            NETWORK_SERVICE.lock().handle_policy_ctrl(ctrl);
        } else {
            NETWORK_SERVICE.lock().tick();
        }
    }
}

/// The time when the last message arrived.
fn monotonic_ms() -> u64 {
    smoltcp_iface::now_ms()
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let _ = unsafe {
        exo_syscall_abi::syscall1(
            exo_syscall_abi::SYS_EXO_PHOENIX_STATE_SET,
            exo_syscall_abi::ExoPhoenixStateWire::Normal.as_syscall_arg(),
        )
    };
    exo_syscall_abi::panic_exit(b"network_server: panic\n", info)
}
