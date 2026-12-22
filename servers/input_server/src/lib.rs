#![no_std]

//! # exo-input-server — Stratum 1 Input Event Broker & Seat Focus Guardian (Endpoint `11`)
//!
//! Mediates keyboard and pointer events between Ring 1 hardware drivers (`ps2_driver`,
//! `usb_server`, `fb_server` fallback paste) and authorized display/terminal consumers
//! (`exo_compositor`, `fb_server`, `tty_server`, `exosh`, `init_server`) without heap
//! allocation, enforcing Zero-Trust confinement and anti-keylogging seat isolation.

pub mod protocol;
pub mod queue;
pub mod subscribers;

use exo_syscall_abi as syscall;
use protocol::{
    reply_error, reply_ok, validate_input_event, validate_reply_endpoint, INPUT_MSG_STATS,
    INPUT_REQ_ENDPOINT_SIZE, INPUT_REQ_EVENT_END_SIZE, INPUT_REQ_MIN_HEADER_SIZE,
};
use queue::InputQueue;
use subscribers::{subscriber_caps, DeliverOutcome, InputOps, KernelInputOps, SubscriberTable};

/// Authenticated caller context passed into `dispatch_request_with`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispatchContext {
    pub sender_pid: u32,
    pub sender_class: u8,
    pub sender_restrictions: u32,
    pub self_pid: u32,
}

/// Dispatch result pairing the `InputReply` payload with the validated destination
/// endpoint (`0` means suppress reply, e.g. fire-and-forget or stream attach success).
#[derive(Clone, Copy, Debug)]
pub struct DispatchOutcome {
    pub reply: syscall::InputReply,
    pub reply_target: u64,
}

/// Aggregate telemetry snapshot of `input_server`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputStatsSnapshot {
    pub queue_depth: u32,
    pub active_subscribers: u32,
    pub kbd_focus_active: bool,
    pub dropped_events: u64,
    pub denied_requests: u32,
}

/// Self-contained Stratum 1 input broker state (no hidden global `UnsafeCell` aliasing).
pub struct InputService {
    pub queue: InputQueue,
    pub subscribers: SubscriberTable,
    denied_requests: u32,
}

#[inline]
pub const fn is_supervisor(sender_pid: u32, sender_class: u8) -> bool {
    sender_pid == 1
        || matches!(
            sender_class,
            syscall::SVC_INIT_SERVER | syscall::SVC_EXO_SHIELD
        )
}

#[inline]
pub const fn is_input_producer_class(sender_pid: u32, sender_class: u8) -> bool {
    sender_pid == 1
        || matches!(
            sender_class,
            syscall::SVC_INIT_SERVER
                | syscall::SVC_PS2_DRIVER
                | syscall::SVC_USB_SERVER
                | syscall::SVC_FB_SERVER
        )
}

/// Returns `true` iff `(sender_pid, sender_class)` is authorized to inject `event_device`
/// events via `INPUT_MSG_PUSH`.
///
/// `ps2_driver`, `usb_server`, and `init_server` may push keyboard and mouse events;
/// `fb_server` may inject keyboard events only (fallback terminal clipboard/kickoff).
#[inline]
pub const fn is_input_producer(sender_pid: u32, sender_class: u8, event_device: u8) -> bool {
    if sender_pid == 1 {
        return true;
    }
    match sender_class {
        syscall::SVC_INIT_SERVER | syscall::SVC_PS2_DRIVER | syscall::SVC_USB_SERVER => true,
        syscall::SVC_FB_SERVER => event_device == syscall::INPUT_DEVICE_KEYBOARD,
        _ => false,
    }
}

/// Returns `true` iff `(sender_pid, sender_class)` is authorized to claim or release
/// exclusive keyboard seat focus (`INPUT_MSG_GRAB_KBD`).
///
/// Explicitly excludes `SVC_EXOSH` and `SVC_TTY_SERVER` so a shell cannot steal or clear
/// `exo_compositor`'s exclusive keyboard focus.
#[inline]
pub const fn is_kbd_focus_manager(sender_pid: u32, sender_class: u8) -> bool {
    is_supervisor(sender_pid, sender_class)
        || matches!(
            sender_class,
            syscall::SVC_EXO_COMPOSITOR | syscall::SVC_FB_SERVER
        )
}

impl InputService {
    pub const fn new() -> Self {
        Self {
            queue: InputQueue::new(),
            subscribers: SubscriberTable::new(),
            denied_requests: 0,
        }
    }

    pub fn record_denied(&mut self) {
        self.denied_requests = self.denied_requests.saturating_add(1);
    }

    pub fn stats_snapshot(&self) -> InputStatsSnapshot {
        InputStatsSnapshot {
            queue_depth: self.queue.len() as u32,
            active_subscribers: self.subscribers.active_count(),
            kbd_focus_active: self.subscribers.kbd_focus_endpoint() != 0,
            dropped_events: self.queue.dropped_events(),
            denied_requests: self.denied_requests,
        }
    }
}

impl Default for InputService {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
fn validated_reply_target(sender_pid: u32, req_reply_endpoint: u64) -> u64 {
    if req_reply_endpoint != 0 && validate_reply_endpoint(sender_pid, req_reply_endpoint) {
        req_reply_endpoint
    } else {
        sender_pid as u64
    }
}

/// Dispatches an authenticated `InputRequest` against `service` using `ops`.
///
/// Global security invariants enforced before any opcode executes:
/// 1. Rejects unauthenticated `sender_pid == 0` (`EACCES`, no reply).
/// 2. Rejects truncated frames shorter than `INPUT_REQ_MIN_HEADER_SIZE` (`EINVAL`, no reply).
/// 3. Rejects forged cross-PID `reply_endpoint` values (`EPERM`, no reply).
/// 4. Rejects `EXO_RESTRICT_SANDBOX_FULL` on ALL opcodes including heartbeat (`EPERM`)
///    and immediately detaches any stale subscriber slots owned by `sender_pid`.
/// 5. Rejects `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` on ALL non-heartbeat opcodes (`EPERM`)
///    and immediately detaches any stale subscriber slots owned by `sender_pid`.
pub fn dispatch_request_with<O: InputOps>(
    service: &mut InputService,
    ops: &mut O,
    ctx: DispatchContext,
    req: &syscall::InputRequest,
    received_bytes: usize,
) -> DispatchOutcome {
    let qdepth = service.queue.len() as u32;

    if ctx.sender_pid == 0 {
        service.record_denied();
        return DispatchOutcome {
            reply: reply_error(syscall::EACCES, qdepth),
            reply_target: 0,
        };
    }

    if received_bytes < INPUT_REQ_MIN_HEADER_SIZE {
        service.record_denied();
        return DispatchOutcome {
            reply: reply_error(syscall::EINVAL, qdepth),
            reply_target: 0,
        };
    }

    let req_reply_ep = if received_bytes >= INPUT_REQ_ENDPOINT_SIZE {
        req.reply_endpoint
    } else {
        0
    };

    if !validate_reply_endpoint(ctx.sender_pid, req_reply_ep) {
        service.record_denied();
        return DispatchOutcome {
            reply: reply_error(syscall::EPERM, qdepth),
            reply_target: 0,
        };
    }

    if (ctx.sender_restrictions & syscall::EXO_RESTRICT_SANDBOX_FULL) != 0 {
        let _ = service.subscribers.detach_pid(ctx.sender_pid);
        service.record_denied();
        return DispatchOutcome {
            reply: reply_error(syscall::EPERM, service.queue.len() as u32),
            reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
        };
    }

    if req.msg_type == syscall::INPUT_MSG_HEARTBEAT {
        let s = service.stats_snapshot();
        let flags = (s.active_subscribers & 0xFF)
            | ((s.kbd_focus_active as u32) << 8);
        let mut rep = reply_ok(syscall::InputEventWire::default(), s.queue_depth);
        rep._pad = flags.to_le_bytes();
        return DispatchOutcome {
            reply: rep,
            reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
        };
    }

    if (ctx.sender_restrictions & syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC) != 0 {
        let _ = service.subscribers.detach_pid(ctx.sender_pid);
        service.record_denied();
        return DispatchOutcome {
            reply: reply_error(syscall::EPERM, service.queue.len() as u32),
            reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
        };
    }

    match req.msg_type {
        syscall::INPUT_MSG_PUSH => {
            if received_bytes < INPUT_REQ_EVENT_END_SIZE {
                service.record_denied();
                return DispatchOutcome {
                    reply: reply_error(syscall::EINVAL, qdepth),
                    reply_target: req_reply_ep,
                };
            }
            if !is_input_producer_class(ctx.sender_pid, ctx.sender_class) {
                service.record_denied();
                return DispatchOutcome {
                    reply: reply_error(syscall::EPERM, qdepth),
                    reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
                };
            }
            if !validate_input_event(&req.event) {
                return DispatchOutcome {
                    reply: reply_error(syscall::EINVAL, qdepth),
                    reply_target: req_reply_ep,
                };
            }
            if !is_input_producer(ctx.sender_pid, ctx.sender_class, req.event.device) {
                service.record_denied();
                return DispatchOutcome {
                    reply: reply_error(syscall::EPERM, qdepth),
                    reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
                };
            }
            let status = match service
                .subscribers
                .deliver_event(ops, req.event, service.queue.len() as u32)
            {
                DeliverOutcome::Delivered => 0,
                DeliverOutcome::FocusedBackpressure => {
                    // Focus holder's mailbox is temporarily full; account drop without
                    // leaking focused keystrokes into the shared broadcast queue.
                    service.queue.record_drop();
                    syscall::EAGAIN
                }
                DeliverOutcome::NoSubscribers => match service.queue.push(req.event) {
                    Ok(()) => 0,
                    Err(err) => err,
                },
            };
            DispatchOutcome {
                reply: syscall::InputReply {
                    status,
                    event: syscall::InputEventWire::default(),
                    queue_depth: service.queue.len() as u32,
                    _pad: [0; 4],
                },
                reply_target: req_reply_ep,
            }
        }
        syscall::INPUT_MSG_POLL => {
            let Some(caps) = subscriber_caps(ctx.sender_pid, ctx.sender_class) else {
                service.record_denied();
                return DispatchOutcome {
                    reply: reply_error(syscall::EPERM, qdepth),
                    reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
                };
            };
            let event = service
                .queue
                .pop_matching(caps.wants_keyboard, caps.wants_mouse);
            let reply = match event {
                Some(ev) => reply_ok(ev, service.queue.len() as u32),
                None => reply_error(syscall::EAGAIN, service.queue.len() as u32),
            };
            DispatchOutcome {
                reply,
                reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
            }
        }
        syscall::INPUT_MSG_ATTACH => {
            if received_bytes < INPUT_REQ_ENDPOINT_SIZE {
                service.record_denied();
                return DispatchOutcome {
                    reply: reply_error(syscall::EINVAL, qdepth),
                    reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
                };
            }
            match service
                .subscribers
                .attach(req_reply_ep, ctx.sender_pid, ctx.sender_class)
            {
                Ok(()) => DispatchOutcome {
                    reply: reply_ok(syscall::InputEventWire::default(), qdepth),
                    // Never inject a synthetic empty reply into a newly attached event stream.
                    reply_target: 0,
                },
                Err(err) => {
                    if err == syscall::EPERM {
                        service.record_denied();
                    }
                    DispatchOutcome {
                        reply: reply_error(err, qdepth),
                        reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
                    }
                }
            }
        }
        syscall::INPUT_MSG_DETACH => {
            if received_bytes < INPUT_REQ_ENDPOINT_SIZE {
                service.record_denied();
                return DispatchOutcome {
                    reply: reply_error(syscall::EINVAL, qdepth),
                    reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
                };
            }
            let sup = is_supervisor(ctx.sender_pid, ctx.sender_class);
            if !sup && subscriber_caps(ctx.sender_pid, ctx.sender_class).is_none() {
                service.record_denied();
                return DispatchOutcome {
                    reply: reply_error(syscall::EPERM, qdepth),
                    reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
                };
            }
            let supervisor_target_pid = if sup && received_bytes >= INPUT_REQ_EVENT_END_SIZE {
                u32::from_le_bytes(req.event._pad)
            } else {
                0
            };
            let res = if supervisor_target_pid > 1 {
                let _ = service.subscribers.detach_pid(supervisor_target_pid);
                Ok(())
            } else if req_reply_ep == 0 {
                let _ = service.subscribers.detach_pid(ctx.sender_pid);
                Ok(())
            } else {
                service
                    .subscribers
                    .detach(req_reply_ep, ctx.sender_pid, sup)
                    .map(|_| ())
            };
            match res {
                Ok(()) => DispatchOutcome {
                    reply: reply_ok(syscall::InputEventWire::default(), qdepth),
                    reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
                },
                Err(err) => {
                    if err == syscall::EPERM {
                        service.record_denied();
                    }
                    DispatchOutcome {
                        reply: reply_error(err, qdepth),
                        reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
                    }
                }
            }
        }
        syscall::INPUT_MSG_GRAB_KBD => {
            if received_bytes < INPUT_REQ_EVENT_END_SIZE {
                service.record_denied();
                return DispatchOutcome {
                    reply: reply_error(syscall::EINVAL, qdepth),
                    reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
                };
            }
            if !is_kbd_focus_manager(ctx.sender_pid, ctx.sender_class) {
                service.record_denied();
                return DispatchOutcome {
                    reply: reply_error(syscall::EPERM, qdepth),
                    reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
                };
            }
            let grab = req.event.value != 0;
            let sup = is_supervisor(ctx.sender_pid, ctx.sender_class);
            match service
                .subscribers
                .set_kbd_focus(req_reply_ep, grab, ctx.sender_pid, sup)
            {
                Ok(()) => DispatchOutcome {
                    reply: reply_ok(syscall::InputEventWire::default(), qdepth),
                    // Never inject a synthetic empty reply into the compositor's event stream.
                    reply_target: 0,
                },
                Err(err) => {
                    if err == syscall::EPERM {
                        service.record_denied();
                    }
                    DispatchOutcome {
                        reply: reply_error(err, qdepth),
                        reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
                    }
                }
            }
        }
        INPUT_MSG_STATS => {
            if !is_supervisor(ctx.sender_pid, ctx.sender_class) {
                service.record_denied();
                return DispatchOutcome {
                    reply: reply_error(syscall::EPERM, qdepth),
                    reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
                };
            }
            let s = service.stats_snapshot();
            let packed_status = ((s.active_subscribers as u64) & 0xFFFF)
                | ((s.kbd_focus_active as u64) << 16)
                | ((s.dropped_events & 0x7FFF_FFFF) << 32);
            DispatchOutcome {
                reply: syscall::InputReply {
                    status: packed_status as i64,
                    event: syscall::InputEventWire::default(),
                    queue_depth: s.queue_depth,
                    _pad: s.denied_requests.to_le_bytes(),
                },
                reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
            }
        }
        _ => DispatchOutcome {
            reply: reply_error(syscall::EINVAL, qdepth),
            reply_target: validated_reply_target(ctx.sender_pid, req_reply_ep),
        },
    }
}

/// Live bare-metal dispatch helper backed by `KernelInputOps`.
pub fn dispatch_request(
    service: &mut InputService,
    ctx: DispatchContext,
    req: &syscall::InputRequest,
    received_bytes: usize,
) -> DispatchOutcome {
    let mut ops = KernelInputOps;
    dispatch_request_with(service, &mut ops, ctx, req, received_bytes)
}
