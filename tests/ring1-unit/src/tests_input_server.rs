//! Unit tests of `input_server`.

use exo_input_server::protocol::{
    validate_input_event, validate_reply_endpoint, INPUT_MSG_STATS, INPUT_REQ_ENDPOINT_SIZE,
    INPUT_REQ_FULL_SIZE, INPUT_REQ_MIN_HEADER_SIZE,
};
use exo_input_server::queue::INPUT_QUEUE_LEN;
use exo_input_server::subscribers::{InputOps, MAX_SUBSCRIBERS_PER_PID};
use exo_input_server::{dispatch_request_with, DispatchContext, InputService};
use exo_syscall_abi as syscall;
use std::collections::HashMap;

struct MockInputOps {
    delivered: Vec<(u64, syscall::InputEventWire, u64)>,
    endpoint_rc: HashMap<u64, i64>,
    restrictions: HashMap<u32, u32>,
    gone: Vec<u32>,
}

impl MockInputOps {
    fn new() -> Self {
        Self {
            delivered: Vec::new(),
            endpoint_rc: HashMap::new(),
            restrictions: HashMap::new(),
            gone: Vec::new(),
        }
    }
}

impl InputOps for MockInputOps {
    fn peer_identity(&self, pid: u32) -> Option<u64> {
        (!self.gone.contains(&pid)).then_some(pid.into())
    }

    fn deliver_reply(
        &mut self,
        endpoint: u64,
        reply: &syscall::InputReply,
        timeout_ms: u64,
    ) -> i64 {
        let rc = self.endpoint_rc.get(&endpoint).copied().unwrap_or(0);
        if rc >= 0 {
            self.delivered.push((endpoint, reply.event, timeout_ms));
        }
        rc
    }

    fn peer_restrictions(&self, pid: u32) -> u32 {
        self.restrictions.get(&pid).copied().unwrap_or(0)
    }
}

/// The desktop has the keyboard and ends. The kernel refuses what is sent to it, as it would for a program that has no
/// right to listen: the shell of the console never got a key again.
#[test]
fn the_keyboard_does_not_stay_with_a_program_that_has_ended() {
    use exo_input_server::subscribers::DeliverOutcome;
    let mut table = exo_input_server::subscribers::SubscriberTable::new();
    let (desktop, terminal) = (70u32, 71u32);
    let at = |pid: u32| u64::from(pid) << 32 | 1;
    table.attach(at(desktop), desktop, syscall::SVC_EXO_COMPOSITOR).unwrap();
    table.attach(at(terminal), terminal, syscall::SVC_TTY_SERVER).unwrap();
    table.set_kbd_focus(at(desktop), true, desktop, false).unwrap();
    let mut ops = MockInputOps::new();
    ops.endpoint_rc.insert(at(desktop), syscall::EACCES);
    // Alive, it only is late: its keys are never given to another one.
    assert_eq!(table.deliver_event(&mut ops, kbd_event(1, b'a'), 0), DeliverOutcome::FocusedBackpressure);
    assert!(ops.delivered.is_empty());
    ops.gone.push(desktop);
    assert_eq!(table.deliver_event(&mut ops, kbd_event(1, b'b'), 0), DeliverOutcome::Delivered);
    assert_eq!(ops.delivered.iter().map(|sent| sent.0).collect::<Vec<_>>(), [at(terminal)]);
    assert_eq!((table.active_count(), table.kbd_focus_endpoint()), (1, 0));
}

fn make_ctx(pid: u32, class: u8, restrictions: u32) -> DispatchContext {
    DispatchContext {
        sender_pid: pid,
        sender_class: class,
        sender_restrictions: restrictions,
        self_pid: 11,
    }
}

fn kbd_event(code: u16, ascii: u8) -> syscall::InputEventWire {
    syscall::InputEventWire {
        device: syscall::INPUT_DEVICE_KEYBOARD,
        state: syscall::INPUT_KEY_PRESSED,
        code,
        value: 1,
        ascii,
        modifiers: syscall::INPUT_MOD_SHIFT,
        _pad: [0; 4],
    }
}

fn mouse_event(code: u16, value: i16) -> syscall::InputEventWire {
    syscall::InputEventWire {
        device: syscall::INPUT_DEVICE_MOUSE,
        state: syscall::INPUT_KEY_PRESSED,
        code,
        value,
        ascii: 0,
        modifiers: 0,
        _pad: [0; 4],
    }
}

fn make_req(
    sender_pid: u32,
    msg_type: u32,
    reply_endpoint: u64,
    event: syscall::InputEventWire,
) -> syscall::InputRequest {
    syscall::InputRequest {
        sender_pid,
        msg_type,
        reply_endpoint,
        event,
    }
}

#[test]
fn test_input_confinement_sender_auth_and_reply_anti_spoofing() {
    let mut svc = InputService::new();
    let mut ops = MockInputOps::new();

    // Direct validate_reply_endpoint invariants.
    assert!(validate_reply_endpoint(40, 0));
    assert!(validate_reply_endpoint(40, 40));
    assert!(validate_reply_endpoint(40, (40u64 << 32) | 7));
    assert!(!validate_reply_endpoint(0, 1));
    assert!(!validate_reply_endpoint(40, 1));
    assert!(!validate_reply_endpoint(40, 11));
    assert!(!validate_reply_endpoint(40, (41u64 << 32) | 1));

    // sender_pid == 0 rejected with EACCES and no reply.
    let hb = make_req(0, syscall::INPUT_MSG_HEARTBEAT, 0, syscall::InputEventWire::default());
    let r0 = dispatch_request_with(
        &mut svc,
        &mut ops,
        make_ctx(0, syscall::SVC_UNKNOWN, 0),
        &hb,
        INPUT_REQ_FULL_SIZE,
    );
    assert_eq!(r0.reply.status, syscall::EACCES);
    assert_eq!(r0.reply_target, 0);

    // Truncated frame (< 8 bytes) rejected with EINVAL and no reply.
    let r_short = dispatch_request_with(
        &mut svc,
        &mut ops,
        make_ctx(40, syscall::SVC_EXOSH, 0),
        &hb,
        INPUT_REQ_MIN_HEADER_SIZE - 1,
    );
    assert_eq!(r_short.reply.status, syscall::EINVAL);
    assert_eq!(r_short.reply_target, 0);

    // Forged cross-PID reply_endpoint rejected with EPERM and no reply.
    let spoof = make_req(40, syscall::INPUT_MSG_ATTACH, 1, syscall::InputEventWire::default());
    let r_spoof = dispatch_request_with(
        &mut svc,
        &mut ops,
        make_ctx(40, syscall::SVC_EXOSH, 0),
        &spoof,
        INPUT_REQ_ENDPOINT_SIZE,
    );
    assert_eq!(r_spoof.reply.status, syscall::EPERM);
    assert_eq!(r_spoof.reply_target, 0);

    // Attach exosh first, then quarantine it: SANDBOX_FULL blocks EVEN heartbeat
    // and immediately detaches exosh's active subscription.
    let exosh_ep = (40u64 << 32) | 0x494E_5001;
    let att = make_req(40, syscall::INPUT_MSG_ATTACH, exosh_ep, syscall::InputEventWire::default());
    let r_att = dispatch_request_with(
        &mut svc,
        &mut ops,
        make_ctx(40, syscall::SVC_EXOSH, 0),
        &att,
        INPUT_REQ_FULL_SIZE,
    );
    assert_eq!(r_att.reply.status, 0);
    assert_eq!(r_att.reply_target, 0);
    assert_eq!(svc.subscribers.active_count(), 1);

    let sb_ctx = make_ctx(40, syscall::SVC_EXOSH, syscall::EXO_RESTRICT_SANDBOX_FULL);
    let r_sb = dispatch_request_with(
        &mut svc,
        &mut ops,
        sb_ctx,
        &make_req(40, syscall::INPUT_MSG_HEARTBEAT, 40, syscall::InputEventWire::default()),
        INPUT_REQ_FULL_SIZE,
    );
    assert_eq!(r_sb.reply.status, syscall::EPERM);
    assert_eq!(svc.subscribers.active_count(), 0);

    // NO_RING1_CRITICAL_IPC allowed on heartbeat, denied on POLL/ATTACH/STATS.
    let no_r1_ctx = make_ctx(
        41,
        syscall::SVC_EXO_COMPOSITOR,
        syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC,
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            no_r1_ctx,
            &make_req(41, syscall::INPUT_MSG_HEARTBEAT, 41, syscall::InputEventWire::default()),
            INPUT_REQ_MIN_HEADER_SIZE,
        )
        .reply
        .status,
        0
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            no_r1_ctx,
            &make_req(41, syscall::INPUT_MSG_POLL, 41, syscall::InputEventWire::default()),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        syscall::EPERM
    );

    // Unauthorized classes denied on PUSH, POLL, ATTACH, DETACH, GRAB_KBD, STATS;
    // VAR-15 unknown opcodes (1, 5) rejected with EINVAL.
    let net_ctx = make_ctx(21, syscall::SVC_NETWORK_SERVER, 0);
    for op in [
        syscall::INPUT_MSG_PUSH,
        syscall::INPUT_MSG_POLL,
        syscall::INPUT_MSG_ATTACH,
        syscall::INPUT_MSG_DETACH,
        syscall::INPUT_MSG_GRAB_KBD,
        INPUT_MSG_STATS,
    ] {
        let ep = if op == syscall::INPUT_MSG_ATTACH { (21u64 << 32) | 1 } else { 21 };
        let r = dispatch_request_with(
            &mut svc,
            &mut ops,
            net_ctx,
            &make_req(21, op, ep, kbd_event(0x1E, b'a')),
            INPUT_REQ_FULL_SIZE,
        );
        assert_eq!(r.reply.status, syscall::EPERM, "op {:#x} must fail with EPERM", op);
    }
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            net_ctx,
            &make_req(21, 1, 21, syscall::InputEventWire::default()),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        syscall::EINVAL
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            net_ctx,
            &make_req(21, 5, 21, syscall::InputEventWire::default()),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        syscall::EINVAL
    );
}

#[test]
fn test_input_producer_acl_event_validation_and_queue_device_filtering() {
    let mut svc = InputService::new();
    let mut ops = MockInputOps::new();

    // Direct event wire validator checks.
    assert!(validate_input_event(&kbd_event(0x1E, b'a')));
    assert!(validate_input_event(&mouse_event(0x0110, 5)));
    let mut bad_dev = kbd_event(0x1E, b'a');
    bad_dev.device = 3;
    assert!(!validate_input_event(&bad_dev));
    let mut bad_state = kbd_event(0x1E, b'a');
    bad_state.state = 2;
    assert!(!validate_input_event(&bad_state));
    let mut bad_mod = kbd_event(0x1E, b'a');
    bad_mod.modifiers = 0x10;
    assert!(!validate_input_event(&bad_mod));

    let ps2_ctx = make_ctx(17, syscall::SVC_PS2_DRIVER, 0);
    let usb_ctx = make_ctx(18, syscall::SVC_USB_SERVER, 0);
    let fb_ctx = make_ctx(20, syscall::SVC_FB_SERVER, 0);
    let tty_ctx = make_ctx(12, syscall::SVC_TTY_SERVER, 0);
    let exosh_ctx = make_ctx(40, syscall::SVC_EXOSH, 0);

    // Unauthorized caller pushing malformed event STILL gets EPERM (auth before validation).
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            exosh_ctx,
            &make_req(40, syscall::INPUT_MSG_PUSH, 40, bad_dev),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        syscall::EPERM
    );

    // Authorized producer pushing malformed event gets EINVAL.
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            ps2_ctx,
            &make_req(17, syscall::INPUT_MSG_PUSH, 17, bad_mod),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        syscall::EINVAL
    );

    // fb_server may inject keyboard paste events, NOT mouse events.
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            fb_ctx,
            &make_req(20, syscall::INPUT_MSG_PUSH, 0, mouse_event(0x0110, 10)),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        syscall::EPERM
    );
    let r_fb_kbd = dispatch_request_with(
        &mut svc,
        &mut ops,
        fb_ctx,
        &make_req(20, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x1E, b'A')),
        INPUT_REQ_FULL_SIZE,
    );
    assert_eq!(r_fb_kbd.reply.status, 0);
    assert_eq!(r_fb_kbd.reply_target, 0); // fire-and-forget

    // Queue mixed mouse + keyboard events with no subscribers attached.
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            ps2_ctx,
            &make_req(17, syscall::INPUT_MSG_PUSH, 0, mouse_event(0x0110, 11)),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        0
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            usb_ctx,
            &make_req(18, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x30, b'B')),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        0
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            usb_ctx,
            &make_req(18, syscall::INPUT_MSG_PUSH, 0, mouse_event(0x0111, -4)),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        0
    );
    assert_eq!(svc.queue.len(), 4);

    // Keyboard-only subscriber (tty_server) pops ONLY keyboard events in FIFO order,
    // leaving mouse events untouched!
    let p1 = dispatch_request_with(
        &mut svc,
        &mut ops,
        tty_ctx,
        &make_req(12, syscall::INPUT_MSG_POLL, 12, syscall::InputEventWire::default()),
        INPUT_REQ_FULL_SIZE,
    );
    assert_eq!(p1.reply.status, 0);
    assert_eq!(p1.reply.event.ascii, b'A');
    let p2 = dispatch_request_with(
        &mut svc,
        &mut ops,
        tty_ctx,
        &make_req(12, syscall::INPUT_MSG_POLL, 12, syscall::InputEventWire::default()),
        INPUT_REQ_FULL_SIZE,
    );
    assert_eq!(p2.reply.status, 0);
    assert_eq!(p2.reply.event.ascii, b'B');
    let p3 = dispatch_request_with(
        &mut svc,
        &mut ops,
        tty_ctx,
        &make_req(12, syscall::INPUT_MSG_POLL, 12, syscall::InputEventWire::default()),
        INPUT_REQ_FULL_SIZE,
    );
    assert_eq!(p3.reply.status, syscall::EAGAIN);
    assert_eq!(svc.queue.len(), 2);

    // Mouse-only subscriber (fb_server) pops the 2 mouse events in exact FIFO order!
    let m1 = dispatch_request_with(
        &mut svc,
        &mut ops,
        fb_ctx,
        &make_req(20, syscall::INPUT_MSG_POLL, 20, syscall::InputEventWire::default()),
        INPUT_REQ_FULL_SIZE,
    );
    assert_eq!(m1.reply.status, 0);
    assert_eq!(m1.reply.event.value, 11);
    let m2 = dispatch_request_with(
        &mut svc,
        &mut ops,
        fb_ctx,
        &make_req(20, syscall::INPUT_MSG_POLL, 20, syscall::InputEventWire::default()),
        INPUT_REQ_FULL_SIZE,
    );
    assert_eq!(m2.reply.status, 0);
    assert_eq!(m2.reply.event.value, -4);
    assert!(svc.queue.is_empty());

    // Queue overflow beyond INPUT_QUEUE_LEN returns ENOBUFS and increments dropped_events.
    for _ in 0..INPUT_QUEUE_LEN {
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                ps2_ctx,
                &make_req(17, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x1E, b'x')),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            0
        );
    }
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            ps2_ctx,
            &make_req(17, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x1E, b'y')),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        syscall::ENOBUFS
    );
    assert_eq!(svc.stats_snapshot().dropped_events, 1);
}

#[test]
fn test_input_class_based_routing_per_pid_quota_and_quarantine_eviction() {
    let mut svc = InputService::new();
    let mut ops = MockInputOps::new();

    let exosh_ctx = make_ctx(40, syscall::SVC_EXOSH, 0);
    let fb_ctx = make_ctx(20, syscall::SVC_FB_SERVER, 0);
    let comp_ctx = make_ctx(41, syscall::SVC_EXO_COMPOSITOR, 0);
    let ps2_ctx = make_ctx(17, syscall::SVC_PS2_DRIVER, 0);

    // Deliberately pick non-standard channel numbers: routing MUST obey ServiceClass!
    let exosh_ep1 = (40u64 << 32) | 0x9999;
    let exosh_ep2 = (40u64 << 32) | 0x999A;
    let exosh_ep3 = (40u64 << 32) | 0x999B;
    let fb_ep = (20u64 << 32) | 0x8888;
    let comp_ep = (41u64 << 32) | 0x434F_4D50;

    for (ctx, ep) in [(exosh_ctx, exosh_ep1), (fb_ctx, fb_ep), (comp_ctx, comp_ep)] {
        let r = dispatch_request_with(
            &mut svc,
            &mut ops,
            ctx,
            &make_req(ctx.sender_pid, syscall::INPUT_MSG_ATTACH, ep, syscall::InputEventWire::default()),
            INPUT_REQ_FULL_SIZE,
        );
        assert_eq!(r.reply.status, 0);
        assert_eq!(r.reply_target, 0);
    }

    // Per-PID quota caps exosh at MAX_SUBSCRIBERS_PER_PID (2); idempotent refresh succeeds.
    assert_eq!(MAX_SUBSCRIBERS_PER_PID, 2);
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            exosh_ctx,
            &make_req(40, syscall::INPUT_MSG_ATTACH, exosh_ep1, syscall::InputEventWire::default()),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        0
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            exosh_ctx,
            &make_req(40, syscall::INPUT_MSG_ATTACH, exosh_ep2, syscall::InputEventWire::default()),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        0
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            exosh_ctx,
            &make_req(40, syscall::INPUT_MSG_ATTACH, exosh_ep3, syscall::InputEventWire::default()),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        syscall::ENOMEM
    );

    // Mouse event delivered ONLY to fb_server + exo_compositor, NEVER to exosh!
    ops.delivered.clear();
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            ps2_ctx,
            &make_req(17, syscall::INPUT_MSG_PUSH, 0, mouse_event(0x0110, 7)),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        0
    );
    let mouse_targets: Vec<u64> = ops.delivered.iter().map(|(ep, _, _)| *ep).collect();
    assert_eq!(mouse_targets, vec![fb_ep, comp_ep]);

    // Keyboard event delivered ONLY to exosh + exo_compositor, NEVER to fb_server!
    ops.delivered.clear();
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            ps2_ctx,
            &make_req(17, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x1E, b'k')),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        0
    );
    let kbd_targets: Vec<u64> = ops.delivered.iter().map(|(ep, _, _)| *ep).collect();
    assert_eq!(kbd_targets, vec![exosh_ep1, comp_ep, exosh_ep2]);

    // Quarantining exosh (PID 40) immediately stops delivery and evicts BOTH its slots!
    ops.restrictions.insert(40, syscall::EXO_RESTRICT_SANDBOX_FULL);
    ops.delivered.clear();
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            ps2_ctx,
            &make_req(17, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x1F, b's')),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        0
    );
    let kbd_after_quarantine: Vec<u64> = ops.delivered.iter().map(|(ep, _, _)| *ep).collect();
    assert_eq!(kbd_after_quarantine, vec![comp_ep]);
    assert_eq!(svc.subscribers.pid_subscription_count(40), 0);

    // Transient EAGAIN does NOT evict fb_ep; dead ESRCH DOES evict fb_ep.
    ops.endpoint_rc.insert(fb_ep, syscall::EAGAIN);
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            ps2_ctx,
            &make_req(17, syscall::INPUT_MSG_PUSH, 0, mouse_event(0x0110, 1)),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        0
    );
    assert_eq!(svc.subscribers.pid_subscription_count(20), 1);

    ops.endpoint_rc.insert(fb_ep, syscall::ESRCH);
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            ps2_ctx,
            &make_req(17, syscall::INPUT_MSG_PUSH, 0, mouse_event(0x0110, 2)),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        0
    );
    assert_eq!(svc.subscribers.pid_subscription_count(20), 0);
}

#[test]
fn test_input_kbd_focus_anti_hijack_no_backpressure_leak_and_supervisor_detach() {
    let mut svc = InputService::new();
    let mut ops = MockInputOps::new();

    let exosh_ctx = make_ctx(40, syscall::SVC_EXOSH, 0);
    let tty_ctx = make_ctx(12, syscall::SVC_TTY_SERVER, 0);
    let fb_ctx = make_ctx(20, syscall::SVC_FB_SERVER, 0);
    let comp_ctx = make_ctx(41, syscall::SVC_EXO_COMPOSITOR, 0);
    let shield_ctx = make_ctx(9, syscall::SVC_EXO_SHIELD, 0);
    let ps2_ctx = make_ctx(17, syscall::SVC_PS2_DRIVER, 0);

    let exosh_ep = (40u64 << 32) | 1;
    let comp_ep = (41u64 << 32) | 0x434F_4D50;
    let fb_ep = (20u64 << 32) | 1;

    for (ctx, ep) in [(exosh_ctx, exosh_ep), (comp_ctx, comp_ep), (fb_ctx, fb_ep)] {
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                ctx,
                &make_req(ctx.sender_pid, syscall::INPUT_MSG_ATTACH, ep, syscall::InputEventWire::default()),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            0
        );
    }

    // exosh and tty_server CANNOT grab or clear exclusive keyboard focus!
    let mut grab_ev = syscall::InputEventWire::default();
    grab_ev.device = syscall::INPUT_DEVICE_KEYBOARD;
    grab_ev.value = 1;
    let mut release_ev = grab_ev;
    release_ev.value = 0;

    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            exosh_ctx,
            &make_req(40, syscall::INPUT_MSG_GRAB_KBD, exosh_ep, grab_ev),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        syscall::EPERM
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            tty_ctx,
            &make_req(12, syscall::INPUT_MSG_GRAB_KBD, 0, release_ev),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        syscall::EPERM
    );

    // Compositor grab with reply_endpoint == 0 rejected with EINVAL.
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            comp_ctx,
            &make_req(41, syscall::INPUT_MSG_GRAB_KBD, 0, grab_ev),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        syscall::EINVAL
    );

    // Compositor grabs exclusive keyboard focus cleanly (reply suppressed on stream ep).
    let r_grab = dispatch_request_with(
        &mut svc,
        &mut ops,
        comp_ctx,
        &make_req(41, syscall::INPUT_MSG_GRAB_KBD, comp_ep, grab_ev),
        INPUT_REQ_FULL_SIZE,
    );
    assert_eq!(r_grab.reply.status, 0);
    assert_eq!(r_grab.reply_target, 0);
    assert_eq!(svc.subscribers.kbd_focus_endpoint(), comp_ep);

    // Non-owner (fb_server) CANNOT release compositor's keyboard focus!
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            fb_ctx,
            &make_req(20, syscall::INPUT_MSG_GRAB_KBD, 0, release_ev),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        syscall::EPERM
    );
    assert_eq!(svc.subscribers.kbd_focus_endpoint(), comp_ep);

    // While focused, keyboard goes ONLY to comp_ep (NOT exosh), while mouse still goes to fb_ep + comp_ep.
    ops.delivered.clear();
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            ps2_ctx,
            &make_req(17, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x1E, b'p')),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        0
    );
    assert_eq!(ops.delivered.len(), 1);
    assert_eq!(ops.delivered[0].0, comp_ep);

    // CRITICAL SECURITY INVARIANT: transient backpressure (EAGAIN) on focused comp_ep
    // MUST NOT leak the keystroke to background exosh or the shared InputQueue!
    ops.delivered.clear();
    ops.endpoint_rc.insert(comp_ep, syscall::EAGAIN);
    let r_bp = dispatch_request_with(
        &mut svc,
        &mut ops,
        ps2_ctx,
        &make_req(17, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x1E, b's')),
        INPUT_REQ_FULL_SIZE,
    );
    assert_eq!(r_bp.reply.status, syscall::EAGAIN);
    assert!(ops.delivered.is_empty(), "focused keystroke leaked on EAGAIN!");
    assert!(svc.queue.is_empty(), "focused keystroke leaked into shared InputQueue!");
    assert_eq!(svc.subscribers.kbd_focus_endpoint(), comp_ep);
    assert_eq!(svc.stats_snapshot().dropped_events, 1);

    // Dead focus holder (ESRCH) clears focus and falls back to live broadcast subscribers (exosh).
    ops.endpoint_rc.insert(comp_ep, syscall::ESRCH);
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            ps2_ctx,
            &make_req(17, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x1E, b'z')),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        0
    );
    assert_eq!(svc.subscribers.kbd_focus_endpoint(), 0);
    assert_eq!(ops.delivered.len(), 1);
    assert_eq!(ops.delivered[0].0, exosh_ep);

    // Supervisor (ExoShield) can forcibly detach PID 40 via INPUT_MSG_DETACH and query STATS.
    let mut detach_ev = syscall::InputEventWire::default();
    detach_ev._pad = 40u32.to_le_bytes();
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            shield_ctx,
            &make_req(9, syscall::INPUT_MSG_DETACH, 0, detach_ev),
            INPUT_REQ_FULL_SIZE,
        )
        .reply
        .status,
        0
    );
    assert_eq!(svc.subscribers.pid_subscription_count(40), 0);

    let st = dispatch_request_with(
        &mut svc,
        &mut ops,
        shield_ctx,
        &make_req(9, INPUT_MSG_STATS, 9, syscall::InputEventWire::default()),
        INPUT_REQ_MIN_HEADER_SIZE,
    );
    assert_eq!(st.reply.status & 0xFFFF, 1); // only fb_ep remains active
    assert_eq!((st.reply.status >> 16) & 1, 0); // focus cleared
    assert_eq!((st.reply.status >> 32) & 0x7FFF_FFFF, 1); // 1 dropped event (backpressure)
    assert_eq!(u32::from_le_bytes(st.reply._pad), 3); // 3 denied (exosh grab, tty release, fb release)
}
