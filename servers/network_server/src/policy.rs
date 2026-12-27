//! Who may reach what: the question to the arbiter, and its answer.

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
use super::monotonic_ms;
use super::log::{debug_write, log_line};
use super::service::NetworkService;

/// Policy refusal reports allowed per second on the debug console.
pub(super) const POLICY_LOG_BURST: u32 = 8;

impl NetworkService {

    #[inline]
    pub(super) fn is_sender_inet_blocked(sender_pid: u32) -> bool {
        if sender_pid <= 1 {
            return false;
        }
        let r = exo_syscall_abi::peer_restrictions(sender_pid);
        (r & (exo_syscall_abi::EXO_RESTRICT_SANDBOX_FULL
            | exo_syscall_abi::EXO_RESTRICT_NO_NETWORK
            | exo_syscall_abi::EXO_RESTRICT_NO_INET))
            != 0
    }

    #[inline]
    pub(super) fn is_sender_unix_blocked(sender_pid: u32) -> bool {
        if sender_pid <= 1 {
            return false;
        }
        let r = exo_syscall_abi::peer_restrictions(sender_pid);
        (r & (exo_syscall_abi::EXO_RESTRICT_SANDBOX_FULL | exo_syscall_abi::EXO_RESTRICT_NO_NETWORK))
            != 0
    }

    /// Network policy gate (phase 4): loopback and kernel-internal callers pass;
    /// everyone else needs an admission for their executable or service class.
    pub(super) fn policy_check(&mut self, msg: &NetMsg, ip: Ip, port: u16, proto: u8, kind: u8) -> Result<(), i64> {
        if msg.sender_pid == 0 || ip.is_loopback() && kind != exo_syscall_abi::ADMIT_KIND_LISTEN {
            return Ok(());
        }
        let now = monotonic_ms();
        let mut verdict = self.policy.decide(&[msg.subject], ip, port, proto, kind, now);
        if !matches!(verdict, Verdict::Admitted(_)) {
            let class = exo_syscall_abi::peer_service_class(msg.sender_pid);
            if class != exo_syscall_abi::SVC_UNKNOWN {
                verdict = self.policy.decide(
                    &[exo_syscall_abi::subject_from_class(class)],
                    ip,
                    port,
                    proto,
                    kind,
                    now,
                );
            }
        }
        match verdict {
            Verdict::Admitted(_) => Ok(()),
            Verdict::WouldDeny => {
                self.report_policy("netpolicy: observe, would refuse", msg, ip, port, now);
                Ok(())
            }
            Verdict::Deny => {
                self.report_policy("netpolicy: refused", msg, ip, port, now);
                // What others send to a program says nothing about it.
                if kind != exo_syscall_abi::ADMIT_KIND_LISTEN {
                    report_no_answer(msg.sender_pid, ip, port);
                }
                Err(exo_syscall_abi::EACCES)
            }
        }
    }

    fn report_policy(&mut self, prefix: &str, msg: &NetMsg, ip: Ip, port: u16, now: u64) {
        let (lpid, lip, lport, lms) = self.policy_log_last;
        if lpid == msg.sender_pid && lip == ip && lport == port && now.saturating_sub(lms) < 10_000 {
            return;
        }
        self.policy_log_last = (msg.sender_pid, ip, port, now);
        if now.saturating_sub(self.policy_log_refill_ms) >= 1_000 {
            self.policy_log_budget = POLICY_LOG_BURST;
            self.policy_log_refill_ms = now;
        }
        if self.policy_log_budget == 0 {
            return;
        }
        self.policy_log_budget -= 1;
        let (pid, mode) = (msg.sender_pid, self.policy.mode());
        let end = core::net::SocketAddr::new(ip.into(), port);
        log_line(format_args!("{prefix} pid={pid} mode={mode} dst={end}\n"));
    }

    /// Control envelope from the Arbiter: only `net_policy_server` is obeyed.
    pub(super) fn handle_policy_ctrl(&mut self, ctrl: DriverCtrlMsg) {
        if exo_syscall_abi::peer_service_class(ctrl.sender_pid) != exo_syscall_abi::SVC_NET_POLICY_SERVER {
            debug_write(b"netpolicy: control envelope from a non-Arbiter sender ignored\n");
            return;
        }
        let hdr_size = core::mem::size_of::<exo_syscall_abi::PolicyCtrlHeader>();
        let entry_size = core::mem::size_of::<exo_syscall_abi::AdmitEntry>();
        // SAFETY: `PolicyCtrlHeader` is plain `repr(C)` data and the payload is 192 bytes.
        let hdr = unsafe {
            core::ptr::read_unaligned(ctrl.payload.as_ptr() as *const exo_syscall_abi::PolicyCtrlHeader)
        };
        let mut entries = [exo_syscall_abi::AdmitEntry::default(); exo_syscall_abi::POLICY_CTRL_MAX_ENTRIES];
        for (i, e) in entries.iter_mut().enumerate() {
            let off = hdr_size + i * entry_size;
            // SAFETY: `off + entry_size <= 16 + 7 * 24 <= 192`; plain `repr(C)` data.
            *e = unsafe {
                core::ptr::read_unaligned(ctrl.payload[off..].as_ptr() as *const exo_syscall_abi::AdmitEntry)
            };
        }
        let mut ack = self.policy.apply(&hdr, &entries, monotonic_ms());
        ack.reaches = self.iface.reaches();
        if hdr.reply_ep != 0 {
            send_policy_ack(hdr.reply_ep, &ack);
        }
    }
}

/// Engine -> Arbiter ack of a policy control envelope (best effort, 10 ms).
fn send_policy_ack(reply_ep: u64, ack: &exo_syscall_abi::PolicyAck) {
    let mut out = DriverCtrlMsg::zeroed();
    out.msg_type = exo_syscall_abi::NET_CTRL_POLICY_ACK;
    // SAFETY: `PolicyAck` is plain `repr(C)` data, 16 bytes, inside the 192-byte payload.
    unsafe {
        core::ptr::write_unaligned(out.payload.as_mut_ptr() as *mut exo_syscall_abi::PolicyAck, *ack);
    }
    // SAFETY: `out` is a valid 200-byte envelope on the stack for the duration of the call.
    let rc = unsafe {
        exo_syscall_abi::syscall6(
            exo_syscall_abi::SYS_IPC_SEND,
            reply_ep,
            &out as *const DriverCtrlMsg as u64,
            core::mem::size_of::<DriverCtrlMsg>() as u64,
            exo_syscall_abi::IPC_FLAG_INJECT_SRC_PID | exo_syscall_abi::ipc_send_timeout_flags(10),
            0,
            0,
        )
    };
    if rc < 0 {
        debug_write(b"netpolicy: ack send failed\n");
    }
}
