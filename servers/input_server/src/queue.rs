//! Bounded FIFO input event ring buffer (`INPUT_QUEUE_LEN = 128`) with
//! device-filtered popping so keyboard-only and mouse-only consumers never steal
//! each other's queued events.

use exo_syscall_abi as syscall;

pub const INPUT_QUEUE_LEN: usize = 128;

const EMPTY_EVENT: syscall::InputEventWire = syscall::InputEventWire {
    device: 0,
    state: 0,
    code: 0,
    value: 0,
    ascii: 0,
    modifiers: 0,
    _pad: [0; 4],
};

#[inline]
fn event_matches_caps(ev: &syscall::InputEventWire, wants_keyboard: bool, wants_mouse: bool) -> bool {
    match ev.device {
        syscall::INPUT_DEVICE_KEYBOARD => wants_keyboard,
        syscall::INPUT_DEVICE_MOUSE => wants_mouse,
        _ => false,
    }
}

pub struct InputQueue {
    events: [syscall::InputEventWire; INPUT_QUEUE_LEN],
    head: usize,
    tail: usize,
    len: usize,
    dropped_events: u64,
}

impl InputQueue {
    pub const fn new() -> Self {
        Self {
            events: [EMPTY_EVENT; INPUT_QUEUE_LEN],
            head: 0,
            tail: 0,
            len: 0,
            dropped_events: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn dropped_events(&self) -> u64 {
        self.dropped_events
    }

    #[inline]
    pub fn record_drop(&mut self) {
        self.dropped_events = self.dropped_events.saturating_add(1);
    }

    pub fn push(&mut self, event: syscall::InputEventWire) -> Result<(), i64> {
        if self.len == INPUT_QUEUE_LEN {
            self.record_drop();
            return Err(syscall::ENOBUFS);
        }
        self.events[self.tail] = event;
        self.tail = (self.tail + 1) % INPUT_QUEUE_LEN;
        self.len += 1;
        Ok(())
    }

    pub fn pop(&mut self) -> Option<syscall::InputEventWire> {
        if self.len == 0 {
            return None;
        }
        let event = self.events[self.head];
        self.events[self.head] = EMPTY_EVENT;
        self.head = (self.head + 1) % INPUT_QUEUE_LEN;
        self.len -= 1;
        Some(event)
    }

    /// Pops the oldest event matching `(wants_keyboard, wants_mouse)` while preserving
    /// strict FIFO ordering of all remaining events in the ring.
    pub fn pop_matching(
        &mut self,
        wants_keyboard: bool,
        wants_mouse: bool,
    ) -> Option<syscall::InputEventWire> {
        if self.len == 0 || (!wants_keyboard && !wants_mouse) {
            return None;
        }
        if wants_keyboard && wants_mouse {
            return self.pop();
        }
        let mut offset = 0usize;
        while offset < self.len {
            let idx = (self.head + offset) % INPUT_QUEUE_LEN;
            if event_matches_caps(&self.events[idx], wants_keyboard, wants_mouse) {
                let matched = self.events[idx];
                // Compact elements after `offset` down by one slot to preserve FIFO order.
                let mut cur = offset;
                while cur + 1 < self.len {
                    let dst = (self.head + cur) % INPUT_QUEUE_LEN;
                    let src = (self.head + cur + 1) % INPUT_QUEUE_LEN;
                    self.events[dst] = self.events[src];
                    cur += 1;
                }
                let last = (self.head + self.len - 1) % INPUT_QUEUE_LEN;
                self.events[last] = EMPTY_EVENT;
                self.tail = last;
                self.len -= 1;
                return Some(matched);
            }
            offset += 1;
        }
        None
    }
}

impl Default for InputQueue {
    fn default() -> Self {
        Self::new()
    }
}
