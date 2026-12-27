//! Unit tests of `tty_server`.

use exo_syscall_abi as syscall;
use exo_tty_server::protocol::{
    decode_tty_request, parse_raw_call, validate_reply_endpoint, RawCallHeader, EINTR, ENOTTY,
    IOCTL_TCGETS, IOCTL_TCSETS, IOCTL_TIOCSPGRP, RAW_CALL_HEADER_SIZE, RAW_CALL_MAGIC, SIGINT,
    SIGNAL_EOF, TTY_MSG_HEARTBEAT, TTY_MSG_STATS, TTY_REQ_FULL_SIZE, TTY_REQ_HEADER_SIZE,
};
use exo_tty_server::{TtyOps, TtyService};
use std::collections::HashMap;

struct MockTtyOps {
    console: Vec<u8>,
    bells: usize,
    signals: Vec<(u32, u32)>,
    group_signals: Vec<(u32, u32)>,
    raw_replies: Vec<(u64, u64, syscall::TtyReply)>,
    direct_replies: Vec<(u32, u64, syscall::TtyReply)>,
    classes: HashMap<u32, u8>,
    restrictions: HashMap<u32, u32>,
    fail_raw_reply: HashMap<u64, i64>,
    fail_signal: HashMap<u32, i64>,
}

impl MockTtyOps {
    fn new() -> Self {
        let mut classes = HashMap::new();
        classes.insert(1, syscall::SVC_INIT_SERVER);
        classes.insert(2, syscall::SVC_MEMORY_SERVER);
        classes.insert(9, syscall::SVC_EXO_SHIELD);
        classes.insert(11, syscall::SVC_INPUT_SERVER);
        classes.insert(12, syscall::SVC_TTY_SERVER);
        classes.insert(17, syscall::SVC_PS2_DRIVER);
        classes.insert(20, syscall::SVC_FB_SERVER);
        classes.insert(40, syscall::SVC_EXOSH);
        classes.insert(41, syscall::SVC_EXO_COMPOSITOR);
        classes.insert(45, syscall::SVC_FB_SERVER); // respawned Ring 1 server with PID > 19
        Self {
            console: Vec::new(),
            bells: 0,
            signals: Vec::new(),
            group_signals: Vec::new(),
            raw_replies: Vec::new(),
            direct_replies: Vec::new(),
            classes,
            restrictions: HashMap::new(),
            fail_raw_reply: HashMap::new(),
            fail_signal: HashMap::new(),
        }
    }
}

impl TtyOps for MockTtyOps {
    fn console_write(&mut self, bytes: &[u8]) {
        self.console.extend_from_slice(bytes);
    }

    fn play_bell(&mut self) {
        self.bells += 1;
    }

    fn send_group_signal(&mut self, group: u32, sig: u32) -> i64 {
        self.group_signals.push((group, sig));
        self.fail_signal.get(&group).copied().unwrap_or(0)
    }
    fn send_signal(&mut self, pid: u32, sig: u32) -> i64 {
        self.signals.push((pid, sig));
        self.fail_signal.get(&pid).copied().unwrap_or(0)
    }

    fn send_raw_call_reply(
        &mut self,
        reply_ep: u64,
        cookie: u64,
        reply: &syscall::TtyReply,
    ) -> i64 {
        let rc = self.fail_raw_reply.get(&reply_ep).copied().unwrap_or(0);
        if rc >= 0 {
            self.raw_replies.push((reply_ep, cookie, *reply));
        }
        rc
    }

    fn send_tty_reply(
        &mut self,
        sender_pid: u32,
        reply_ep: u64,
        reply: &syscall::TtyReply,
    ) -> i64 {
        self.direct_replies.push((sender_pid, reply_ep, *reply));
        0
    }

    fn peer_class(&self, pid: u32) -> u8 {
        self.classes
            .get(&pid)
            .copied()
            .unwrap_or(syscall::SVC_UNKNOWN)
    }

    fn peer_restrictions(&self, pid: u32) -> u32 {
        self.restrictions.get(&pid).copied().unwrap_or(0)
    }
}

fn encode_tty_req(req: &syscall::TtyRequest) -> Vec<u8> {
    let mut out = vec![0u8; TTY_REQ_FULL_SIZE];
    out[0..4].copy_from_slice(&req.sender_pid.to_le_bytes());
    out[4..8].copy_from_slice(&req.msg_type.to_le_bytes());
    out[8..16].copy_from_slice(&req.reply_endpoint.to_le_bytes());
    out[16..24].copy_from_slice(&req.a.to_le_bytes());
    out[24..32].copy_from_slice(&req.b.to_le_bytes());
    out[32..].copy_from_slice(&req.data);
    out
}

fn encode_raw_call(reply_ep: u64, cookie: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; RAW_CALL_HEADER_SIZE + payload.len()];
    out[0..4].copy_from_slice(&RAW_CALL_MAGIC.to_le_bytes());
    out[4..8].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    out[8..16].copy_from_slice(&cookie.to_le_bytes());
    out[16..24].copy_from_slice(&reply_ep.to_le_bytes());
    out[RAW_CALL_HEADER_SIZE..].copy_from_slice(payload);
    out
}

fn make_req(sender_pid: u32, msg_type: u32, reply_ep: u64, a: u64, b: u64) -> syscall::TtyRequest {
    let mut r = syscall::TtyRequest::zeroed();
    r.sender_pid = sender_pid;
    r.msg_type = msg_type;
    r.reply_endpoint = reply_ep;
    r.a = a;
    r.b = b;
    r
}

#[test]
fn test_tty_confinement_raw_call_anti_spoofing_and_reply_validation() {
    let mut svc = TtyService::new();
    let mut ops = MockTtyOps::new();

    assert!(validate_reply_endpoint(40, 0));
    assert!(validate_reply_endpoint(40, 40));
    assert!(validate_reply_endpoint(40, (40u64 << 32) | 3));
    assert!(!validate_reply_endpoint(0, 1));
    assert!(!validate_reply_endpoint(40, 1));
    assert!(!validate_reply_endpoint(40, (41u64 << 32) | 3));

    // Forged RawCallHeader with non-ephemeral reply_ep (missing bit 63) or cookie==0 rejected!
    let req = make_req(40, syscall::TTY_MSG_WRITE, 0, 0, 0);
    let req_bytes = encode_tty_req(&req);
    let forged_raw = encode_raw_call(1, 0xABCD, &req_bytes);
    assert!(parse_raw_call(&forged_raw).is_none());
    svc.dispatch_frame_with(&mut ops, &forged_raw);
    assert!(ops.raw_replies.is_empty());

    let zero_cookie_raw = encode_raw_call((1u64 << 63) | 7, 0, &req_bytes);
    assert!(parse_raw_call(&zero_cookie_raw).is_none());
    svc.dispatch_frame_with(&mut ops, &zero_cookie_raw);
    assert!(ops.raw_replies.is_empty());

    // Bare TtyRequest with sender_pid==0 or forged cross-PID reply_endpoint dropped silently.
    let pid0 = encode_tty_req(&make_req(0, TTY_MSG_HEARTBEAT, 0, 0, 0));
    svc.dispatch_frame_with(&mut ops, &pid0);
    assert!(ops.direct_replies.is_empty());

    let spoof_direct = encode_tty_req(&make_req(40, TTY_MSG_HEARTBEAT, 1, 0, 0));
    svc.dispatch_frame_with(&mut ops, &spoof_direct);
    assert!(ops.direct_replies.is_empty());

    // SANDBOX_FULL blocked even on TTY_MSG_HEARTBEAT.
    ops.restrictions.insert(40, syscall::EXO_RESTRICT_SANDBOX_FULL);
    let hb_sb = make_req(40, TTY_MSG_HEARTBEAT, 40, 0, 0);
    assert_eq!(
        svc.dispatch_request_with(&mut ops, &hb_sb, 0, None)
            .unwrap()
            .status,
        syscall::EPERM
    );

    // NO_RING1_CRITICAL_IPC allowed on heartbeat, denied on WRITE/READ_LINE/IOCTL/STATS.
    ops.restrictions
        .insert(40, syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC);
    assert_eq!(
        svc.dispatch_request_with(&mut ops, &hb_sb, 0, None)
            .unwrap()
            .status,
        0
    );
    assert_eq!(
        svc.dispatch_request_with(
            &mut ops,
            &make_req(40, syscall::TTY_MSG_WRITE, 40, 0, 0),
            0,
            None,
        )
        .unwrap()
        .status,
        syscall::EPERM
    );
    ops.restrictions.remove(&40);

    // Unauthorized callers denied on TTY_MSG_INPUT_BYTE and TTY_MSG_STATS; VAR-15 opcode 2 -> EINVAL.
    assert_eq!(
        svc.dispatch_request_with(
            &mut ops,
            &make_req(40, syscall::TTY_MSG_INPUT_BYTE, 40, b'A' as u64, 0),
            0,
            None,
        )
        .unwrap()
        .status,
        syscall::EPERM
    );
    assert_eq!(
        svc.dispatch_request_with(
            &mut ops,
            &make_req(40, TTY_MSG_STATS, 40, 0, 0),
            0,
            None,
        )
        .unwrap()
        .status,
        syscall::EPERM
    );
    assert_eq!(
        svc.dispatch_request_with(&mut ops, &make_req(50, 2, 50, b'A' as u64, 0), 0, None)
            .unwrap()
            .status,
        syscall::EINVAL
    );
    // Authorized injector with out-of-range byte > 255 gets EINVAL.
    assert_eq!(
        svc.dispatch_request_with(
            &mut ops,
            &make_req(11, syscall::TTY_MSG_INPUT_BYTE, 11, 0x1FF, 0),
            0,
            None,
        )
        .unwrap()
        .status,
        syscall::EINVAL
    );
}

#[test]
fn test_tty_tiocspgrp_protects_respawned_ring1_servers_and_background_jobs() {
    let mut svc = TtyService::new();
    let mut ops = MockTtyOps::new();

    // Respawned Ring 1 server (PID 45 > 19, SVC_FB_SERVER) reading via RawCall MUST NOT
    // become foreground_pid!
    let fb_hdr = RawCallHeader {
        magic: RAW_CALL_MAGIC,
        payload_len: TTY_REQ_FULL_SIZE as u32,
        cookie: 101,
        reply_ep: (1u64 << 63) | 101,
    };
    let r_fb = svc.dispatch_request_with(
        &mut ops,
        &make_req(45, syscall::TTY_MSG_READ_LINE, 0, 0, 0),
        0,
        Some(fb_hdr),
    );
    assert!(r_fb.is_none()); // queued as pending read
    assert_eq!(svc.stats_snapshot().foreground_pid, 0);

    // TIOCSPGRP rejects > u32::MAX (EINVAL), PID <= 1, and Ring 1/Stratum 2 classes (EPERM).
    assert_eq!(
        svc.dispatch_request_with(
            &mut ops,
            &make_req(40, syscall::TTY_MSG_IOCTL, 40, IOCTL_TIOCSPGRP, (u32::MAX as u64) + 1),
            0,
            None,
        )
        .unwrap()
        .status,
        syscall::EINVAL
    );
    for protected_pid in [1u64, 2, 11, 20, 41, 45] {
        assert_eq!(
            svc.dispatch_request_with(
                &mut ops,
                &make_req(40, syscall::TTY_MSG_IOCTL, 40, IOCTL_TIOCSPGRP, protected_pid),
                0,
                None,
            )
            .unwrap()
            .status,
            syscall::EPERM,
            "protected PID {} must never become foreground",
            protected_pid
        );
    }

    // exosh (session manager) sets foreground_pid to unprivileged child PID 50.
    assert_eq!(
        svc.dispatch_request_with(
            &mut ops,
            &make_req(40, syscall::TTY_MSG_IOCTL, 40, IOCTL_TIOCSPGRP, 50),
            0,
            None,
        )
        .unwrap()
        .status,
        0
    );
    assert_eq!(svc.stats_snapshot().foreground_pid, 50);

    // Unrelated background job PID 60 CANNOT clear (0) or steal PID 50's foreground!
    assert_eq!(
        svc.dispatch_request_with(
            &mut ops,
            &make_req(60, syscall::TTY_MSG_IOCTL, 60, IOCTL_TIOCSPGRP, 0),
            0,
            None,
        )
        .unwrap()
        .status,
        syscall::EPERM
    );
    assert_eq!(
        svc.dispatch_request_with(
            &mut ops,
            &make_req(60, syscall::TTY_MSG_IOCTL, 60, IOCTL_TIOCSPGRP, 51),
            0,
            None,
        )
        .unwrap()
        .status,
        syscall::EPERM
    );
    assert_eq!(svc.stats_snapshot().foreground_pid, 50);

    // PID 50 itself CAN reset foreground_pid to 0.
    assert_eq!(
        svc.dispatch_request_with(
            &mut ops,
            &make_req(50, syscall::TTY_MSG_IOCTL, 50, IOCTL_TIOCSPGRP, 0),
            0,
            None,
        )
        .unwrap()
        .status,
        0
    );
    assert_eq!(svc.stats_snapshot().foreground_pid, 0);

    // TCSETS validates mode_bits <= 3; unknown ioctl returns ENOTTY.
    assert_eq!(
        svc.dispatch_request_with(
            &mut ops,
            &make_req(40, syscall::TTY_MSG_IOCTL, 40, IOCTL_TCSETS, 4),
            0,
            None,
        )
        .unwrap()
        .status,
        syscall::EINVAL
    );
    assert_eq!(
        svc.dispatch_request_with(
            &mut ops,
            &make_req(40, syscall::TTY_MSG_IOCTL, 40, IOCTL_TCSETS, 1),
            0,
            None,
        )
        .unwrap()
        .status,
        0
    );
    let get = svc
        .dispatch_request_with(
            &mut ops,
            &make_req(40, syscall::TTY_MSG_IOCTL, 40, IOCTL_TCGETS, 0),
            0,
            None,
        )
        .unwrap();
    assert_eq!(get.status, 0);
    assert_eq!(get.signal, 1); // echo=1, canonical=0
    assert_eq!(
        svc.dispatch_request_with(
            &mut ops,
            &make_req(40, syscall::TTY_MSG_IOCTL, 40, 0x9999, 0),
            0,
            None,
        )
        .unwrap()
        .status,
        ENOTTY
    );
}

#[test]
fn test_tty_ctrl_c_multi_reader_single_sigint_ctrl_d_eof_and_dead_reader_restore() {
    let mut svc = TtyService::new();
    let mut ops = MockTtyOps::new();

    // Queue 3 blocked readers: PID 50 (twice) and PID 51, plus a protected PID 45 (fb_server).
    for (idx, pid) in [(1u64, 50u32), (2, 50), (3, 51), (4, 45)] {
        let hdr = RawCallHeader {
            magic: RAW_CALL_MAGIC,
            payload_len: TTY_REQ_FULL_SIZE as u32,
            cookie: idx,
            reply_ep: (1u64 << 63) | idx,
        };
        assert!(svc
            .dispatch_request_with(
                &mut ops,
                &make_req(pid, syscall::TTY_MSG_READ_LINE, 0, 0, 0),
                0,
                Some(hdr),
            )
            .is_none());
    }
    assert_eq!(svc.stats_snapshot().pending_reads, 4);
    // Reading does not take the keyboard from anybody.
    assert_eq!(svc.stats_snapshot().foreground_pid, 0);

    // Ctrl+C wakes ALL 4 readers with EINTR, sends SIGINT ONCE to PID 50 and ONCE to PID 51,
    // and NEVER sends SIGINT to protected Ring 1 PID 45!
    let r_int = svc.handle_input_with(&mut ops, 0x03);
    assert_eq!(r_int.signal, SIGINT);
    assert_eq!(svc.stats_snapshot().pending_reads, 0);
    assert_eq!(ops.raw_replies.len(), 4);
    assert!(ops
        .raw_replies
        .iter()
        .all(|(_, _, rep)| rep.status == EINTR && rep.signal == SIGINT));
    assert_eq!(ops.signals, vec![(50, SIGINT), (51, SIGINT)]);

    // `cat | sort`: the whole group in front is told, once, whoever reads.
    let in_front = make_req(1, syscall::TTY_MSG_IOCTL, 1, IOCTL_TIOCSPGRP, 51);
    assert_eq!(svc.dispatch_request_with(&mut ops, &in_front, 0, None).unwrap().status, 0);
    let hdr = RawCallHeader { magic: RAW_CALL_MAGIC, payload_len: TTY_REQ_FULL_SIZE as u32, cookie: 9, reply_ep: 1 << 63 | 9 };
    let read = make_req(51, syscall::TTY_MSG_READ_LINE, 0, 0, 0);
    assert!(svc.dispatch_request_with(&mut ops, &read, 0, Some(hdr)).is_none());
    ops.signals.clear();
    let _ = svc.handle_input_with(&mut ops, 0x03);
    assert_eq!((&ops.signals[..], &ops.group_signals[..]), (&[][..], &[(51, SIGINT)][..]));

    // Dead foreground PID (ESRCH) is automatically cleared on Ctrl+C.
    ops.fail_signal.insert(51, syscall::ESRCH);
    ops.signals.clear();
    let _ = svc.handle_input_with(&mut ops, 0x03);
    assert_eq!(svc.stats_snapshot().foreground_pid, 0);

    // Ctrl+D (EOF) wakes blocked reader with status=0, signal=4, len=0!
    ops.raw_replies.clear();
    let eof_ep = (1u64 << 63) | 500;
    let eof_hdr = RawCallHeader {
        magic: RAW_CALL_MAGIC,
        payload_len: TTY_REQ_FULL_SIZE as u32,
        cookie: 500,
        reply_ep: eof_ep,
    };
    assert!(svc
        .dispatch_request_with(
            &mut ops,
            &make_req(52, syscall::TTY_MSG_READ_LINE, 0, 0, 0),
            0,
            Some(eof_hdr),
        )
        .is_none());
    let _ = svc.handle_input_with(&mut ops, 0x04);
    assert_eq!(ops.raw_replies.len(), 1);
    assert_eq!(ops.raw_replies[0].0, eof_ep);
    assert_eq!(ops.raw_replies[0].2.status, 0);
    assert_eq!(ops.raw_replies[0].2.signal, SIGNAL_EOF);
    assert_eq!(ops.raw_replies[0].2.len, 0);

    // Dead-reader skipping & line restoration when all pending readers expired!
    ops.raw_replies.clear();
    let dead_ep = (1u64 << 63) | 601;
    let live_ep = (1u64 << 63) | 602;
    ops.fail_raw_reply.insert(dead_ep, syscall::ENOENT);
    for (ep, cookie) in [(dead_ep, 601u64), (live_ep, 602u64)] {
        let hdr = RawCallHeader {
            magic: RAW_CALL_MAGIC,
            payload_len: TTY_REQ_FULL_SIZE as u32,
            cookie,
            reply_ep: ep,
        };
        assert!(svc
            .dispatch_request_with(
                &mut ops,
                &make_req(52, syscall::TTY_MSG_READ_LINE, 0, 0, 0),
                0,
                Some(hdr),
            )
            .is_none());
    }
    for &b in b"hi\n" {
        let _ = svc.handle_input_with(&mut ops, b);
    }
    assert_eq!(ops.raw_replies.len(), 1);
    assert_eq!(ops.raw_replies[0].0, live_ep);
    assert_eq!(&ops.raw_replies[0].2.data[..3], b"hi\n");

    // Now queue ONLY a dead reader: typed line MUST be restored into `ready` buffer!
    ops.raw_replies.clear();
    let dead2_ep = (1u64 << 63) | 603;
    ops.fail_raw_reply.insert(dead2_ep, syscall::ENOENT);
    let dead2_hdr = RawCallHeader {
        magic: RAW_CALL_MAGIC,
        payload_len: TTY_REQ_FULL_SIZE as u32,
        cookie: 603,
        reply_ep: dead2_ep,
    };
    assert!(svc
        .dispatch_request_with(
            &mut ops,
            &make_req(52, syscall::TTY_MSG_READ_LINE, 0, 0, 0),
            0,
            Some(dead2_hdr),
        )
        .is_none());
    for &b in b"keep\n" {
        let _ = svc.handle_input_with(&mut ops, b);
    }
    assert!(ops.raw_replies.is_empty());
    assert_eq!(svc.stats_snapshot().ready_len, 5);
    let read_back = svc
        .dispatch_request_with(
            &mut ops,
            &make_req(52, syscall::TTY_MSG_READ_LINE, 52, 0, 0),
            0,
            None,
        )
        .unwrap();
    assert_eq!(read_back.status, 0);
    assert_eq!(read_back.len, 5);
    assert_eq!(&read_back.data[..5], b"keep\n");
}

#[test]
fn test_tty_write_truncation_bell_ansi_arrows_raw_noecho_and_stats() {
    let mut svc = TtyService::new();
    let mut ops = MockTtyOps::new();

    // Short frame write: req.a = 180, but only 5 data bytes arrived -> clamps to 5 bytes!
    let mut raw_bytes = vec![0u8; TTY_REQ_HEADER_SIZE + 5];
    raw_bytes[0..4].copy_from_slice(&40u32.to_le_bytes());
    raw_bytes[4..8].copy_from_slice(&syscall::TTY_MSG_WRITE.to_le_bytes());
    raw_bytes[8..16].copy_from_slice(&40u64.to_le_bytes());
    raw_bytes[16..24].copy_from_slice(&180u64.to_le_bytes());
    raw_bytes[32..37].copy_from_slice(b"ab\x07cd");
    let (decoded, avail) = decode_tty_request(&raw_bytes).expect("valid short TTY_MSG_WRITE");
    assert_eq!(avail, 5);
    assert_eq!(decoded.data[5], 0);
    svc.dispatch_frame_with(&mut ops, &raw_bytes);
    assert_eq!(ops.console, b"ab\x07cd");
    assert_eq!(ops.bells, 1);
    assert_eq!(ops.direct_replies.len(), 1);
    assert_eq!(ops.direct_replies[0].2.len, 5);

    // InputEventWire arrow key translation + ignores mouse / release events.
    let up_ev = syscall::InputEventWire {
        device: syscall::INPUT_DEVICE_KEYBOARD,
        state: syscall::INPUT_KEY_PRESSED,
        code: 0x0052,
        value: 1,
        ascii: 0,
        modifiers: 0,
        _pad: [0; 4],
    };
    let mouse_ev = syscall::InputEventWire {
        device: syscall::INPUT_DEVICE_MOUSE,
        state: syscall::INPUT_KEY_PRESSED,
        code: 0x0110,
        value: 5,
        ascii: b'X',
        modifiers: 0,
        _pad: [0; 4],
    };
    svc.handle_input_event_with(&mut ops, mouse_ev);
    svc.handle_input_event_with(&mut ops, up_ev);
    let _ = svc.handle_input_with(&mut ops, b'\n');
    let line = svc
        .dispatch_request_with(
            &mut ops,
            &make_req(40, syscall::TTY_MSG_READ_LINE, 40, 0, 0),
            0,
            None,
        )
        .unwrap();
    assert_eq!(&line.data[..line.len as usize], b"\x1b[A\n");

    // Raw+noecho mode with 0 pending readers suppresses buffering (exosh interactive mode).
    assert_eq!(
        svc.dispatch_request_with(
            &mut ops,
            &make_req(40, syscall::TTY_MSG_IOCTL, 40, IOCTL_TCSETS, 0),
            0,
            None,
        )
        .unwrap()
        .status,
        0
    );
    let _ = svc.handle_input_with(&mut ops, b'q');
    assert_eq!(svc.stats_snapshot().ready_len, 0);

    // Supervisor (ExoShield) queries TTY_MSG_STATS.
    let st = svc
        .dispatch_request_with(&mut ops, &make_req(9, TTY_MSG_STATS, 9, 0, 0), 0, None)
        .unwrap();
    assert_eq!(st.status & 0xFFFF, 0); // ready_len
    assert_eq!((st.status >> 16) & 0xFFFF, 0); // pending_reads
    assert_eq!(st.signal & 0x3, 0); // echo=0, canonical=0
    assert_eq!(st.signal >> 2, 1); // bell_count == 1
    assert_eq!(st.len, 0); // denied_requests == 0
}
