//! Authenticated subscriber table, service-class-based device filtering, per-PID
//! subscription caps, and exclusive keyboard seat focus (`KBD_FOCUS`).

use crate::protocol::{endpoint_owner_pid, IPC_DELIVER_TIMEOUT_MS};
use exo_syscall_abi as syscall;

pub const MAX_SUBSCRIBERS: usize = 8;
/// Prevents a single client PID from exhausting all `MAX_SUBSCRIBERS` slots.
pub const MAX_SUBSCRIBERS_PER_PID: usize = 2;

/// Device subscription capabilities derived strictly from kernel-attested `ServiceClass`
/// (never from caller-chosen channel IDs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubscriberCaps {
    pub wants_keyboard: bool,
    pub wants_mouse: bool,
}

#[inline]
pub const fn subscriber_caps(sender_pid: u32, sender_class: u8) -> Option<SubscriberCaps> {
    if sender_pid == 1 || sender_class == syscall::SVC_INIT_SERVER {
        return Some(SubscriberCaps {
            wants_keyboard: true,
            wants_mouse: true,
        });
    }
    match sender_class {
        syscall::SVC_EXO_COMPOSITOR => Some(SubscriberCaps {
            wants_keyboard: true,
            wants_mouse: true,
        }),
        syscall::SVC_TTY_SERVER | syscall::SVC_EXOSH => Some(SubscriberCaps {
            wants_keyboard: true,
            wants_mouse: false,
        }),
        syscall::SVC_FB_SERVER => Some(SubscriberCaps {
            wants_keyboard: false,
            wants_mouse: true,
        }),
        _ => None,
    }
}

/// Kernel/IPC delivery abstraction so `SubscriberTable` and `InputService` are
/// 100% testable in host unit tests (`tests/ring1-unit`).
pub trait InputOps {
    fn deliver_reply(&mut self, endpoint: u64, reply: &syscall::InputReply, timeout_ms: u64) -> i64;
    fn peer_restrictions(&self, pid: u32) -> u32;
    /// `None` once the process has ended.
    fn peer_identity(&self, pid: u32) -> Option<u64> {
        syscall::peer_identity(pid)
    }
}

/// Live bare-metal IPC backend for `input_server`.
pub struct KernelInputOps;

impl InputOps for KernelInputOps {
    fn deliver_reply(&mut self, endpoint: u64, reply: &syscall::InputReply, timeout_ms: u64) -> i64 {
        crate::protocol::send_input_reply(endpoint, reply, timeout_ms)
    }

    fn peer_restrictions(&self, pid: u32) -> u32 {
        syscall::peer_restrictions(pid)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliverOutcome {
    /// Delivered to at least one authorized live subscriber (or exclusive keyboard focus).
    Delivered,
    /// Exclusive keyboard focus holder is alive and unconfined, but its mailbox was
    /// temporarily full (`EAGAIN` / `ETIMEDOUT` / `ENOBUFS`). Caller MUST NOT leak the
    /// keystroke to background subscribers or the shared broadcast queue.
    FocusedBackpressure,
    /// No eligible live subscriber was attached for this event.
    NoSubscribers,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubscriberSlot {
    pub active: bool,
    pub endpoint: u64,
    pub owner_pid: u32,
    /// Its number may serve again, this one never does.
    pub owner_identity: Option<u64>,
    pub owner_class: u8,
    pub wants_keyboard: bool,
    pub wants_mouse: bool,
}

impl SubscriberSlot {
    pub const fn empty() -> Self {
        Self {
            active: false,
            endpoint: 0,
            owner_pid: 0,
            owner_identity: None,
            owner_class: syscall::SVC_UNKNOWN,
            wants_keyboard: false,
            wants_mouse: false,
        }
    }

    #[inline]
    fn accepts_device(&self, device: u8) -> bool {
        match device {
            syscall::INPUT_DEVICE_KEYBOARD => self.wants_keyboard,
            syscall::INPUT_DEVICE_MOUSE => self.wants_mouse,
            _ => false,
        }
    }
}

#[inline]
fn is_dead_endpoint_errno(rc: i64) -> bool {
    rc == syscall::ESRCH || rc == syscall::ENOENT || rc == syscall::EBADF
}

#[inline]
fn is_confined_subscriber(restrictions: u32) -> bool {
    (restrictions
        & (syscall::EXO_RESTRICT_SANDBOX_FULL | syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC))
        != 0
}

pub struct SubscriberTable {
    slots: [SubscriberSlot; MAX_SUBSCRIBERS],
    kbd_focus_endpoint: u64,
    kbd_focus_owner_pid: u32,
    kbd_focus_identity: Option<u64>,
}

impl SubscriberTable {
    pub const fn new() -> Self {
        Self {
            slots: [SubscriberSlot::empty(); MAX_SUBSCRIBERS],
            kbd_focus_endpoint: 0,
            kbd_focus_owner_pid: 0,
            kbd_focus_identity: None,
        }
    }

    #[inline]
    pub fn kbd_focus_endpoint(&self) -> u64 {
        self.kbd_focus_endpoint
    }

    #[inline]
    pub fn kbd_focus_owner_pid(&self) -> u32 {
        self.kbd_focus_owner_pid
    }

    pub fn active_count(&self) -> u32 {
        let mut count = 0u32;
        let mut i = 0usize;
        while i < MAX_SUBSCRIBERS {
            if self.slots[i].active {
                count += 1;
            }
            i += 1;
        }
        count
    }

    pub fn pid_subscription_count(&self, owner_pid: u32) -> usize {
        let mut count = 0usize;
        let mut i = 0usize;
        while i < MAX_SUBSCRIBERS {
            if self.slots[i].active && self.slots[i].owner_pid == owner_pid {
                count += 1;
            }
            i += 1;
        }
        count
    }

    /// Registers an authenticated subscriber endpoint, deriving device filters from
    /// `owner_class` and enforcing `MAX_SUBSCRIBERS_PER_PID`.
    pub fn attach(
        &mut self,
        endpoint: u64,
        owner_pid: u32,
        owner_class: u8,
    ) -> Result<(), i64> {
        if endpoint == 0 || owner_pid == 0 {
            return Err(syscall::EINVAL);
        }
        let Some(caps) = subscriber_caps(owner_pid, owner_class) else {
            return Err(syscall::EPERM);
        };

        // 1. Idempotent refresh if endpoint is already subscribed by this PID.
        let mut i = 0usize;
        while i < MAX_SUBSCRIBERS {
            if self.slots[i].active && self.slots[i].endpoint == endpoint {
                if self.slots[i].owner_pid != owner_pid {
                    return Err(syscall::EPERM);
                }
                self.slots[i].owner_class = owner_class;
                self.slots[i].wants_keyboard = caps.wants_keyboard;
                self.slots[i].wants_mouse = caps.wants_mouse;
                return Ok(());
            }
            i += 1;
        }

        // 2. Enforce per-PID cap so one client cannot starve other seat services.
        if owner_pid != 1 && self.pid_subscription_count(owner_pid) >= MAX_SUBSCRIBERS_PER_PID {
            return Err(syscall::ENOMEM);
        }

        // 3. Allocate first free slot.
        let mut free_idx = None;
        let mut j = 0usize;
        while j < MAX_SUBSCRIBERS {
            if !self.slots[j].active {
                free_idx = Some(j);
                break;
            }
            j += 1;
        }
        let Some(idx) = free_idx else {
            return Err(syscall::ENOMEM);
        };
        self.slots[idx] = SubscriberSlot {
            active: true,
            endpoint,
            owner_pid,
            owner_identity: syscall::peer_identity(owner_pid),
            owner_class,
            wants_keyboard: caps.wants_keyboard,
            wants_mouse: caps.wants_mouse,
        };
        Ok(())
    }

    /// Detaches a single endpoint if owned by `caller_pid` (or when `is_supervisor` is true).
    pub fn detach(
        &mut self,
        endpoint: u64,
        caller_pid: u32,
        is_supervisor: bool,
    ) -> Result<bool, i64> {
        if endpoint == 0 {
            return Err(syscall::EINVAL);
        }
        let mut i = 0usize;
        while i < MAX_SUBSCRIBERS {
            if self.slots[i].active && self.slots[i].endpoint == endpoint {
                if !is_supervisor && self.slots[i].owner_pid != caller_pid {
                    return Err(syscall::EPERM);
                }
                self.slots[i] = SubscriberSlot::empty();
                if self.kbd_focus_endpoint == endpoint {
                    self.kbd_focus_endpoint = 0;
                    self.kbd_focus_owner_pid = 0;
                }
                return Ok(true);
            }
            i += 1;
        }
        if self.kbd_focus_endpoint == endpoint
            && (is_supervisor || self.kbd_focus_owner_pid == caller_pid)
        {
            self.kbd_focus_endpoint = 0;
            self.kbd_focus_owner_pid = 0;
            return Ok(true);
        }
        Ok(false)
    }

    /// Removes all subscriber slots and any keyboard focus held by `target_pid`.
    pub fn detach_pid(&mut self, target_pid: u32) -> usize {
        if target_pid == 0 {
            return 0;
        }
        let mut removed = 0usize;
        let mut i = 0usize;
        while i < MAX_SUBSCRIBERS {
            if self.slots[i].active && self.slots[i].owner_pid == target_pid {
                self.slots[i] = SubscriberSlot::empty();
                removed += 1;
            }
            i += 1;
        }
        if self.kbd_focus_owner_pid == target_pid
            || (self.kbd_focus_endpoint != 0
                && endpoint_owner_pid(self.kbd_focus_endpoint) == target_pid)
        {
            self.kbd_focus_endpoint = 0;
            self.kbd_focus_owner_pid = 0;
        }
        removed
    }

    /// Acquires or releases exclusive keyboard seat focus.
    ///
    /// - Grab (`grab == true`): requires non-zero `endpoint` owned by `caller_pid`.
    /// - Release (`grab == false`): succeeds only if focus is already clear, owned by
    ///   `caller_pid`, or released by a supervisor (`InitServer` / `ExoShield`).
    pub fn set_kbd_focus(
        &mut self,
        endpoint: u64,
        grab: bool,
        caller_pid: u32,
        is_supervisor: bool,
    ) -> Result<(), i64> {
        if grab {
            if endpoint == 0 {
                return Err(syscall::EINVAL);
            }
            self.kbd_focus_endpoint = endpoint;
            self.kbd_focus_owner_pid = caller_pid;
            self.kbd_focus_identity = syscall::peer_identity(caller_pid);
            Ok(())
        } else {
            if self.kbd_focus_endpoint == 0 {
                return Ok(());
            }
            if !is_supervisor && self.kbd_focus_owner_pid != caller_pid {
                return Err(syscall::EPERM);
            }
            if endpoint != 0 && endpoint != self.kbd_focus_endpoint && !is_supervisor {
                return Err(syscall::EPERM);
            }
            self.kbd_focus_endpoint = 0;
            self.kbd_focus_owner_pid = 0;
            Ok(())
        }
    }

    /// Routes `event` to the exclusive keyboard focus holder (if active) or broadcasts
    /// to all live, unconfined subscribers whose `ServiceClass` permits `event.device`.
    pub fn deliver_event<O: InputOps>(
        &mut self,
        ops: &mut O,
        event: syscall::InputEventWire,
        queue_depth: u32,
    ) -> DeliverOutcome {
        let reply = syscall::InputReply {
            status: 0,
            event,
            queue_depth,
            _pad: [0; 4],
        };

        if event.device == syscall::INPUT_DEVICE_KEYBOARD && self.kbd_focus_endpoint != 0 {
            let focus_ep = self.kbd_focus_endpoint;
            let focus_pid = if self.kbd_focus_owner_pid != 0 {
                self.kbd_focus_owner_pid
            } else {
                endpoint_owner_pid(focus_ep)
            };
            if is_confined_subscriber(ops.peer_restrictions(focus_pid)) {
                // Quarantined focus holder immediately loses keyboard focus and subscriptions.
                self.detach_pid(focus_pid);
            } else {
                let rc = ops.deliver_reply(focus_ep, &reply, IPC_DELIVER_TIMEOUT_MS);
                if rc >= 0 {
                    return DeliverOutcome::Delivered;
                }
                // The kernel refuses a message for a number that nobody has like any other that is not allowed: a program that
                // has ended with the keyboard would keep it for ever.
                let is_gone = self.kbd_focus_identity.is_some() && ops.peer_identity(focus_pid) != self.kbd_focus_identity;
                if is_dead_endpoint_errno(rc) || is_gone {
                    self.detach_pid(focus_pid);
                } else {
                    // Focus holder is alive and unconfined, merely experiencing temporary
                    // mailbox pressure (`EAGAIN` / `ETIMEDOUT` / `ENOBUFS`).
                    // NEVER leak focused keystrokes to background TTY/shell subscribers.
                    return DeliverOutcome::FocusedBackpressure;
                }
            }
        }

        let mut delivered = false;
        let mut i = 0usize;
        while i < MAX_SUBSCRIBERS {
            if !self.slots[i].active || !self.slots[i].accepts_device(event.device) {
                i += 1;
                continue;
            }
            let ep = self.slots[i].endpoint;
            let owner_pid = self.slots[i].owner_pid;

            if is_confined_subscriber(ops.peer_restrictions(owner_pid)) {
                // Never deliver keystrokes or pointer events to a quarantined process.
                self.slots[i] = SubscriberSlot::empty();
                if self.kbd_focus_endpoint == ep || self.kbd_focus_owner_pid == owner_pid {
                    self.kbd_focus_endpoint = 0;
                    self.kbd_focus_owner_pid = 0;
                }
                i += 1;
                continue;
            }

            let rc = ops.deliver_reply(ep, &reply, IPC_DELIVER_TIMEOUT_MS);
            if rc >= 0 {
                delivered = true;
            } else if is_dead_endpoint_errno(rc) || ops.peer_identity(owner_pid) != self.slots[i].owner_identity {
                // Only those that have ended, never one that is slow (`EAGAIN`).
                self.slots[i] = SubscriberSlot::empty();
                if self.kbd_focus_endpoint == ep {
                    self.kbd_focus_endpoint = 0;
                    self.kbd_focus_owner_pid = 0;
                }
            }
            i += 1;
        }

        if delivered {
            DeliverOutcome::Delivered
        } else {
            DeliverOutcome::NoSubscribers
        }
    }
}

impl Default for SubscriberTable {
    fn default() -> Self {
        Self::new()
    }
}
