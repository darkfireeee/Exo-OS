// ipc/channel/raw.rs — Raw IPC API for syscall layer (Exo-OS)
//
// Provides `send_raw` / `recv_raw`: bridge between u64 handles of syscall
// exo_ipc_send / exo_ipc_recv and internal IPC channels.
//
// Architecture: static table of MAX_RAW_SLOTS ring-buffer mailboxes.
// Each mailbox is identified by an EndpointId (u64) and contains a
// circular ring of inline messages (no-alloc).
//
// RULE NO-ALLOC: zero Vec/Box/Arc. Everything is static.
// RULE IPC-RAW-01: auto-open on first write (send_raw creates the slot).
// RULE IPC-RAW-02: ring overflow (full slot) increments drop_count.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::ipc::core::constants::MAX_MSG_SIZE;
use crate::ipc::core::types::{alloc_message_id, EndpointId, IpcError, MessageId};
use crate::ipc::stats::counters::{StatEvent, IPC_STATS};
use crate::scheduler::core::task::ThreadControlBlock;
use crate::scheduler::sync::spinlock::SpinLock;
use crate::security::capability::{CapTable, CapToken, Rights};

// ─────────────────────────────────────────────────────────────────────────────
// Sizing
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of concurrent raw mailboxes.
pub const MAX_RAW_SLOTS: usize = 128;

/// Ring depth per mailbox (power of 2).
pub const RAW_RING_DEPTH: usize = 64;

const RAW_RING_MASK: usize = RAW_RING_DEPTH - 1;

const _: () = assert!(
    RAW_RING_DEPTH.is_power_of_two(),
    "RAW_RING_DEPTH doit être une puissance de 2"
);

// ─────────────────────────────────────────────────────────────────────────────
// InnerMsg — a message in the ring (no-alloc)
// ─────────────────────────────────────────────────────────────────────────────

struct InnerMsg {
    len: usize,
    data: [u8; MAX_MSG_SIZE],
}

impl InnerMsg {
    const fn empty() -> Self {
        Self {
            len: 0,
            data: [0u8; MAX_MSG_SIZE],
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// InnerRing — circular ring (under SpinLock)
// ─────────────────────────────────────────────────────────────────────────────

struct InnerRing {
    head: usize,  // read (consumer)
    tail: usize,  // write (producer)
    count: usize, // present messages
    msgs: [InnerMsg; RAW_RING_DEPTH],
}

impl InnerRing {
    const fn empty() -> Self {
        Self {
            head: 0,
            tail: 0,
            count: 0,
            // NOTE: const array init with const function
            msgs: {
                let arr = [const { InnerMsg::empty() }; RAW_RING_DEPTH];
                arr
            },
        }
    }

    /// Enqueues a message. Returns `false` if ring is full.
    #[inline]
    fn enqueue(&mut self, data: &[u8]) -> bool {
        if self.count == RAW_RING_DEPTH {
            return false;
        }
        let len = data.len().min(MAX_MSG_SIZE);
        let slot = &mut self.msgs[self.tail & RAW_RING_MASK];
        slot.len = len;
        slot.data[..len].copy_from_slice(&data[..len]);
        self.tail = self.tail.wrapping_add(1);
        self.count += 1;
        true
    }

    /// Dequeues a message. Returns `None` if empty.
    ///
    /// If calling buffer is too small, message remains at queue head:
    /// no partial dequeue is allowed, avoiding IPC truncation.
    #[inline]
    fn dequeue(&mut self, buf: &mut [u8]) -> Result<Option<usize>, IpcError> {
        if self.count == 0 {
            return Ok(None);
        }
        let slot = &self.msgs[self.head & RAW_RING_MASK];
        if slot.len > buf.len() {
            return Err(IpcError::MessageTooLarge);
        }
        let len = slot.len;
        buf[..len].copy_from_slice(&slot.data[..len]);
        self.head = self.head.wrapping_add(1);
        self.count -= 1;
        Ok(Some(len))
    }

    #[inline(always)]
    #[allow(dead_code)]
    fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline(always)]
    fn is_full(&self) -> bool {
        self.count == RAW_RING_DEPTH
    }

    /// Resets ring (used during `mailbox_close`).
    fn reset(&mut self) {
        self.head = 0;
        self.tail = 0;
        self.count = 0;
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// RawSlot — a mailbox assigned to an endpoint
// ─────────────────────────────────────────────────────────────────────────────

struct RawSlot {
    /// 0 = free slot, >0 = owner endpoint_id.
    endpoint_id: AtomicU64,
    /// Message ring protected by spinlock.
    ring: SpinLock<InnerRing>,
    /// TCB of receiver blocked on this mailbox (0 = none).
    ///
    /// RULE IPC-RAW-03: read/written ONLY under locked `ring`. The
    /// receiver therefore cannot leave `recv_ipc_message` (and free its
    /// TCB) while a sender wakes it up.
    waiter: AtomicUsize,
    /// Statistical counters.
    send_count: AtomicU64,
    recv_count: AtomicU64,
    drop_count: AtomicU64,
}

impl RawSlot {
    const fn new() -> Self {
        Self {
            endpoint_id: AtomicU64::new(0),
            ring: SpinLock::new(InnerRing::empty()),
            waiter: AtomicUsize::new(0),
            send_count: AtomicU64::new(0),
            recv_count: AtomicU64::new(0),
            drop_count: AtomicU64::new(0),
        }
    }

    /// Extracts registered receiver, if any, for wake-up outside lock.
    ///
    /// Must be called with `ring` locked (RULE IPC-RAW-03).
    /// FIX-IPC-LOCKORD-01: former `wake_waiter_locked` acquired runqueue
    /// lock (Scheduler level = 2) while holding IPC lock (level 4),
    /// violating hierarchy documented in ipc/mod.rs (Memory->Scheduler->
    /// Security->IPC) and risking deadlock inversion. Wake-up is now
    /// performed AFTER releasing ring lock.
    #[inline]
    fn take_waiter_locked(&self) -> *mut ThreadControlBlock {
        self.waiter.swap(0, Ordering::AcqRel) as *mut ThreadControlBlock
    }

    /// Wakes up receiver extracted by `take_waiter_locked`.
    /// Call OUTSIDE ring lock. No-op if pointer is null
    /// (receiver was already served or no waiter was registered).
    #[inline]
    fn wake_waiter(waiter: *mut ThreadControlBlock) {
        if let Some(waiter) = core::ptr::NonNull::new(waiter) {
            // SAFETY: pointer was published by receiver under ring lock
            // and extracted atomically (swap) under the same lock: it
            // remains live until wake-up (receiver cannot free its TCB
            // without re-acquiring lock, and waiter has already been removed).
            unsafe { crate::scheduler::timer::wake_thread(waiter) };
        }
    }
}

// SAFETY: all mutations go through SpinLock or AtomicU64.
unsafe impl Sync for RawSlot {}
unsafe impl Send for RawSlot {}

// ─────────────────────────────────────────────────────────────────────────────
// Static global table
// ─────────────────────────────────────────────────────────────────────────────

static RAW_TABLE: [RawSlot; MAX_RAW_SLOTS] = [const { RawSlot::new() }; MAX_RAW_SLOTS];

/// Number of open mailboxes.
static OPEN_COUNT: AtomicUsize = AtomicUsize::new(0);

// ─────────────────────────────────────────────────────────────────────────────
// Internal functions
// ─────────────────────────────────────────────────────────────────────────────

/// How far from its ideal place a mailbox has ever been: a search stops there, instead of reading the whole table
/// to say that there is none, as for the reply of each call.
static FURTHEST: AtomicUsize = AtomicUsize::new(0);

/// Ideal place of a mailbox. All the bits count: the numbers of the servers only differ by their high half.
#[inline]
fn ideal_slot(ep_id: u64) -> usize {
    const _: () = assert!(MAX_RAW_SLOTS.is_power_of_two());
    let mixed = (ep_id ^ ep_id >> 32).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let mixed = (mixed ^ mixed >> 32).wrapping_mul(0x94D0_49BB_1331_11EB);
    (mixed >> (64 - MAX_RAW_SLOTS.trailing_zeros())) as usize
}

/// Internal lookup: returns slot index for `ep_id` or `None`.
#[inline]
fn find_slot(ep_id: u64) -> Option<usize> {
    let start = ideal_slot(ep_id);
    for i in 0..=FURTHEST.load(Ordering::Acquire) {
        let idx = (start + i) % MAX_RAW_SLOTS;
        if RAW_TABLE[idx].endpoint_id.load(Ordering::Acquire) == ep_id {
            return Some(idx);
        }
    }
    None
}

// ─────────────────────────────────────────────────────────────────────────────
// Mailbox management API
// ─────────────────────────────────────────────────────────────────────────────

/// Lifecycle serialization for `mailbox_open` and `mailbox_close` (prevents duplicate slots and reuse wipe races).
static MAILBOX_LIFECYCLE_LOCK: SpinLock<()> = SpinLock::new(());

/// Opens a mailbox for `ep_id`.
///
/// Idempotent: if a slot already exists for this `ep_id`, returns `true`.
/// Returns `false` if table is full.
pub fn mailbox_open(ep_id: EndpointId) -> bool {
    let id = ep_id.get();
    if id == 0 {
        return false;
    }
    let _irq = crate::scheduler::core::preempt::IrqGuard::new();
    let _guard = MAILBOX_LIFECYCLE_LOCK.lock();
    // Idempotence: already open?
    if find_slot(id).is_some() {
        return true;
    }
    // Find a free slot.
    let start = ideal_slot(id);
    for i in 0..MAX_RAW_SLOTS {
        let idx = (start + i) % MAX_RAW_SLOTS;
        if RAW_TABLE[idx].endpoint_id.load(Ordering::Acquire) != 0 {
            continue;
        }
        // Before the mailbox can be seen, so that no search stops short of it.
        FURTHEST.fetch_max(i, Ordering::AcqRel);
        match RAW_TABLE[idx]
            .endpoint_id
            .compare_exchange(0, id, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {
                OPEN_COUNT.fetch_add(1, Ordering::Relaxed);
                return true;
            }
            Err(existing) if existing == id => return true,
            Err(_) => {}
        }
    }
    false // table full
}

/// Closes mailbox associated with `ep_id` and empties its ring.
pub fn mailbox_close(ep_id: EndpointId) {
    let id = ep_id.get();
    if id == 0 {
        return;
    }
    let waiter = {
        let _irq = crate::scheduler::core::preempt::IrqGuard::new();
        let _guard = MAILBOX_LIFECYCLE_LOCK.lock();
        if let Some(idx) = find_slot(id) {
            let slot = &RAW_TABLE[idx];
            let mut ring = slot.ring.lock();
            if slot.endpoint_id.load(Ordering::Acquire) == id {
                let w = slot.take_waiter_locked();
                ring.reset();
                // Release endpoint_id only after ring has been reset under lock.
                slot.endpoint_id.store(0, Ordering::Release);
                OPEN_COUNT.fetch_sub(1, Ordering::Relaxed);
                w
            } else {
                core::ptr::null_mut()
            }
        } else {
            core::ptr::null_mut()
        }
    };
    wake_waiter_outside_lock(waiter);
}

/// Number of currently open mailboxes.
#[inline]
pub fn mailbox_open_count() -> usize {
    OPEN_COUNT.load(Ordering::Relaxed)
}

/// Returns `true` if a mailbox slot is currently open for `ep_id`.
#[inline]
pub fn has_mailbox(ep_id: EndpointId) -> bool {
    let id = ep_id.get();
    id != 0 && find_slot(id).is_some()
}

/// Counts open mailboxes whose packed high-32-bit owner PID equals `pid`.
pub fn count_mailboxes_for_pid(pid: u32) -> usize {
    if pid == 0 {
        return 0;
    }
    let mut count = 0usize;
    for slot in RAW_TABLE.iter() {
        let ep = slot.endpoint_id.load(Ordering::Acquire);
        if ep != 0 && (ep >> 32) as u32 == pid {
            count += 1;
        }
    }
    count
}

// ─────────────────────────────────────────────────────────────────────────────
// Main API — send_raw / recv_raw
// ─────────────────────────────────────────────────────────────────────────────

/// The sender sleeps as soon as the message has left, until the answer. The one that receives it is a server of a single
/// thread, and may answer on the same processor.
pub const SENDER_SLEEPS: u32 = 0x0002;

/// Sends `data` into mailbox of `ep_id`.
///
/// If slot does not exist yet, it is created automatically (auto-open).
/// Used by kernel-internal paths. Userspace syscall boundaries should use
/// `send_raw_no_auto_open` unless an explicit owner-bounded reply slot is authorized.
/// `flags`: bitmask
///   - `0x0001` (NOWAIT) — returns `Err(WouldBlock)` if ring is full.
///   - [`SENDER_SLEEPS`].
///
/// Returns unique kernel-allocated `MessageId`.
pub fn send_raw(ep_id: EndpointId, data: &[u8], flags: u32) -> Result<MessageId, IpcError> {
    send_raw_inner(ep_id, data, flags, true)
}

/// Sends `data` into an ALREADY-OPEN mailbox of `ep_id` (FIX-02: never auto-opens
/// new slots in `RAW_TABLE`, preventing 128-slot mailbox exhaustion DoS).
pub fn send_raw_no_auto_open(
    ep_id: EndpointId,
    data: &[u8],
    flags: u32,
) -> Result<MessageId, IpcError> {
    send_raw_inner(ep_id, data, flags, false)
}

fn send_raw_inner(
    ep_id: EndpointId,
    data: &[u8],
    flags: u32,
    allow_auto_open: bool,
) -> Result<MessageId, IpcError> {
    if data.len() > MAX_MSG_SIZE {
        return Err(IpcError::MessageTooLarge);
    }

    let id = ep_id.get();
    if id == 0 {
        return Err(IpcError::NullEndpoint);
    }

    // Auto-open only when explicitly allowed (kernel-internal or bounded owner reply).
    if find_slot(id).is_none() {
        if !allow_auto_open {
            return Err(IpcError::NotFound);
        }
        if !mailbox_open(ep_id) {
            return Err(IpcError::OutOfResources);
        }
    }

    let idx = find_slot(id).ok_or(IpcError::NotFound)?;
    let slot = &RAW_TABLE[idx];
    let nowait = flags & 0x0001 != 0;

    let waiter = {
        let _irq = crate::scheduler::core::preempt::IrqGuard::new();
        let mut ring = slot.ring.lock();
        // FIX-IPC-RAW-TOCTOU-01: re-verify slot ownership UNDER lock.
        // Without this guard, concurrent `mailbox_close` can free slot
        // (CAS endpoint_id->0) and `mailbox_open` can reassign it to ANOTHER
        // endpoint: message would be deposited in a third party's mailbox
        // (inter-endpoint leak).
        if slot.endpoint_id.load(Ordering::Acquire) != id {
            return Err(IpcError::NotFound);
        }
        if !ring.is_full() {
            ring.enqueue(data);
            slot.send_count.fetch_add(1, Ordering::Relaxed);
            IPC_STATS.record(StatEvent::MessageSent);
            Some(slot.take_waiter_locked())
        } else if nowait {
            slot.drop_count.fetch_add(1, Ordering::Relaxed);
            return Err(IpcError::WouldBlock);
        } else {
            None
        }
    };
    if let Some(w) = waiter {
        // Wake-up OUTSIDE lock & IRQ guard (FIX-IPC-LOCKORD-01).
        if let (true, Some(thread)) = (flags & SENDER_SLEEPS != 0, core::ptr::NonNull::new(w)) {
            // SAFETY: it waited for this message, so it is alive and asleep; the caller says that it is the only
            // thread of a server. A system call has the lock of the kernel, alone or not: no processor is in the
            // middle of a switch.
            unsafe { crate::scheduler::timer::sleep::wake_server_here(thread) };
            return Ok(alloc_message_id());
        }
        wake_waiter_outside_lock(w);
        return Ok(alloc_message_id());
    }

    // Short spin wait with lock release. It changes task, which is done alone.
    crate::arch::x86_64::smp::kernel_lock::be_alone();
    let mut spins: u32 = 0;
    loop {
        core::hint::spin_loop();
        spins = spins.saturating_add(1);
        let waiter = {
            let _irq = crate::scheduler::core::preempt::IrqGuard::new();
            let mut ring = slot.ring.lock();
            // FIX-IPC-RAW-TOCTOU-01: same guard in wait loop.
            if slot.endpoint_id.load(Ordering::Acquire) != id {
                return Err(IpcError::NotFound);
            }
            if ring.enqueue(data) {
                slot.send_count.fetch_add(1, Ordering::Relaxed);
                IPC_STATS.record(StatEvent::MessageSent);
                Some(slot.take_waiter_locked())
            } else {
                None
            }
        };
        if let Some(w) = waiter {
            wake_waiter_outside_lock(w);
            return Ok(alloc_message_id());
        }
        if (spins & 0x7F) == 0 {
            let switched = unsafe { crate::scheduler::core::switch::cooperative_reschedule() };
            if (!switched || (spins & 0x1FF) == 0)
                && crate::scheduler::core::preempt::PreemptGuard::depth() == 0
                && crate::scheduler::timer::sleep_ns(500_000)
            {
                spins = spins.saturating_add(512);
            }
        }
        if spins > 200_000 {
            slot.drop_count.fetch_add(1, Ordering::Relaxed);
            return Err(IpcError::Timeout);
        }
    }
}

/// Free wrapper to wake a waiter outside lock (FIX-IPC-LOCKORD-01).
#[inline]
fn wake_waiter_outside_lock(waiter: *mut ThreadControlBlock) {
    RawSlot::wake_waiter(waiter);
}

/// Strictly non-blocking variant of `send_raw`.
///
/// Constraints:
/// - never sleeps or blocks indefinitely on ring lock;
/// - all holders of `slot.ring` keep `IrqGuard`, so bounded `try_lock` spin only
///   bridges brief remote-CPU leaf critical sections without losing IRQ edges;
/// - returns `WouldBlock` if ring is full or still contended after bound.
pub fn try_send_raw_nowait(ep_id: EndpointId, data: &[u8]) -> Result<MessageId, IpcError> {
    if data.len() > MAX_MSG_SIZE {
        return Err(IpcError::MessageTooLarge);
    }

    let id = ep_id.get();
    if id == 0 {
        return Err(IpcError::NullEndpoint);
    }

    let _irq = crate::scheduler::core::preempt::IrqGuard::new();
    if find_slot(id).is_none() && !mailbox_open(ep_id) {
        return Err(IpcError::OutOfResources);
    }

    let idx = find_slot(id).ok_or(IpcError::NotFound)?;
    let slot = &RAW_TABLE[idx];
    let mut ring_guard = None;
    for _ in 0..4096 {
        if let Some(ring) = slot.ring.try_lock() {
            ring_guard = Some(ring);
            break;
        }
        core::hint::spin_loop();
    }
    let Some(mut ring) = ring_guard else {
        slot.drop_count.fetch_add(1, Ordering::Relaxed);
        return Err(IpcError::WouldBlock);
    };

    // FIX-IPC-RAW-TOCTOU-01: ownership re-verification under lock.
    if slot.endpoint_id.load(Ordering::Acquire) != id {
        return Err(IpcError::NotFound);
    }

    if !ring.is_full() {
        ring.enqueue(data);
        slot.send_count.fetch_add(1, Ordering::Relaxed);
        IPC_STATS.record(StatEvent::MessageSent);
        let waiter = slot.take_waiter_locked();
        drop(ring);
        drop(_irq);
        wake_waiter_outside_lock(waiter);
        return Ok(alloc_message_id());
    }

    slot.drop_count.fetch_add(1, Ordering::Relaxed);
    Err(IpcError::WouldBlock)
}

/// True if a message waits in this mailbox at this instant.
pub fn is_message_waiting(ep_id: EndpointId) -> bool {
    let id = ep_id.get();
    find_slot(id).is_some_and(|idx| {
        let slot = &RAW_TABLE[idx];
        let _irq = crate::scheduler::core::preempt::IrqGuard::new();
        let ring = slot.ring.lock();
        slot.endpoint_id.load(Ordering::Acquire) == id && !ring.is_empty()
    })
}

/// Attempts to receive a message; if ring is empty and TCB is provided,
/// atomically registers `waiter_tcb` as waiter under ring lock.
pub fn recv_raw_or_register_waiter(
    ep_id: EndpointId,
    buf: &mut [u8],
    waiter_tcb: *mut ThreadControlBlock,
) -> Result<Option<usize>, IpcError> {
    let id = ep_id.get();
    if id == 0 {
        return Err(IpcError::NullEndpoint);
    }
    if find_slot(id).is_none() && !mailbox_open(ep_id) {
        return Err(IpcError::OutOfResources);
    }
    let idx = find_slot(id).ok_or(IpcError::NotFound)?;
    let slot = &RAW_TABLE[idx];
    let _irq = crate::scheduler::core::preempt::IrqGuard::new();
    let mut ring = slot.ring.lock();
    // FIX-IPC-RAW-TOCTOU-01: ownership re-verification under lock
    // (avoids reading message from previous endpoint on a reassigned slot).
    if slot.endpoint_id.load(Ordering::Acquire) != id {
        return Err(IpcError::NotFound);
    }
    match ring.dequeue(buf) {
        Ok(Some(n)) => {
            slot.recv_count.fetch_add(1, Ordering::Relaxed);
            IPC_STATS.record(StatEvent::MessageReceived);
            slot.waiter.store(0, Ordering::Release);
            Ok(Some(n))
        }
        Ok(None) => {
            if !waiter_tcb.is_null() {
                slot.waiter.store(waiter_tcb as usize, Ordering::Release);
            }
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

/// Returns `true` if `waiter_tcb` is still registered on `ep_id` AND its ring is still empty.
pub fn has_registered_waiter(ep_id: EndpointId, waiter_tcb: *mut ThreadControlBlock) -> bool {
    if waiter_tcb.is_null() {
        return false;
    }
    let id = ep_id.get();
    let Some(idx) = find_slot(id) else {
        return false;
    };
    let slot = &RAW_TABLE[idx];
    let _irq = crate::scheduler::core::preempt::IrqGuard::new();
    let ring = slot.ring.lock();
    if slot.endpoint_id.load(Ordering::Acquire) != id {
        return false;
    }
    ring.is_empty() && slot.waiter.load(Ordering::Acquire) == waiter_tcb as usize
}

/// Clears registered waiter on mailbox if it matches `tcb`.
pub fn clear_waiter(ep_id: EndpointId, tcb: *mut ThreadControlBlock) {
    let id = ep_id.get();
    if let Some(idx) = find_slot(id) {
        let slot = &RAW_TABLE[idx];
        let _irq = crate::scheduler::core::preempt::IrqGuard::new();
        let mut _ring = slot.ring.lock();
        let _ = slot.waiter.compare_exchange(
            tcb as usize,
            0,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
    }
}

/// Receives a message from `ep_id` mailbox into `buf`.
///
/// `flags`:
///   - `0x0001` (NOWAIT) — returns `Err(WouldBlock)` if no message.
///
/// Returns number of bytes copied into `buf`.
pub fn recv_raw(ep_id: EndpointId, buf: &mut [u8], flags: u32) -> Result<usize, IpcError> {
    let id = ep_id.get();
    if id == 0 {
        return Err(IpcError::NullEndpoint);
    }

    let idx = find_slot(id).ok_or(IpcError::NotFound)?;
    let slot = &RAW_TABLE[idx];
    let nowait = flags & 0x0001 != 0;

    {
        let _irq = crate::scheduler::core::preempt::IrqGuard::new();
        let mut ring = slot.ring.lock();
        // FIX-IPC-RAW-TOCTOU-01: ownership re-verification under lock.
        if slot.endpoint_id.load(Ordering::Acquire) != id {
            return Err(IpcError::NotFound);
        }
        match ring.dequeue(buf) {
            Ok(Some(n)) => {
                slot.recv_count.fetch_add(1, Ordering::Relaxed);
                IPC_STATS.record(StatEvent::MessageReceived);
                return Ok(n);
            }
            Ok(None) => {}
            Err(err) => return Err(err),
        }
        if nowait {
            return Err(IpcError::WouldBlock);
        }
    }

    // Spin wait.
    let mut spins: u32 = 0;
    loop {
        core::hint::spin_loop();
        spins = spins.saturating_add(1);
        {
            let _irq = crate::scheduler::core::preempt::IrqGuard::new();
            let mut ring = slot.ring.lock();
            // FIX-IPC-RAW-TOCTOU-01: guard in wait loop as well.
            if slot.endpoint_id.load(Ordering::Acquire) != id {
                return Err(IpcError::NotFound);
            }
            match ring.dequeue(buf) {
                Ok(Some(n)) => {
                    slot.recv_count.fetch_add(1, Ordering::Relaxed);
                    IPC_STATS.record(StatEvent::MessageReceived);
                    return Ok(n);
                }
                Ok(None) => {}
                Err(err) => return Err(err),
            }
        }
        if (spins & 0x7F) == 0 {
            let switched = unsafe { crate::scheduler::core::switch::cooperative_reschedule() };
            if (!switched || (spins & 0x1FF) == 0)
                && crate::scheduler::core::preempt::PreemptGuard::depth() == 0
                && crate::scheduler::timer::sleep_ns(500_000)
            {
                spins = spins.saturating_add(512);
            }
        }
        if spins > 200_000 {
            return Err(IpcError::Timeout);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Statistics
// ─────────────────────────────────────────────────────────────────────────────

/// Statistics for an active mailbox.
#[derive(Copy, Clone, Debug, Default)]
pub struct RawSlotStats {
    pub endpoint_id: u64,
    pub send_count: u64,
    pub recv_count: u64,
    pub drop_count: u64,
}

/// Statistics snapshot of all active mailboxes.
/// Returns an array of `MAX_RAW_SLOTS` elements (`None` = free slot).
pub fn raw_stats_snapshot() -> [Option<RawSlotStats>; MAX_RAW_SLOTS] {
    let mut out = [None; MAX_RAW_SLOTS];
    for i in 0..MAX_RAW_SLOTS {
        let ep = RAW_TABLE[i].endpoint_id.load(Ordering::Relaxed);
        if ep != 0 {
            out[i] = Some(RawSlotStats {
                endpoint_id: ep,
                send_count: RAW_TABLE[i].send_count.load(Ordering::Relaxed),
                recv_count: RAW_TABLE[i].recv_count.load(Ordering::Relaxed),
                drop_count: RAW_TABLE[i].drop_count.load(Ordering::Relaxed),
            });
        }
    }
    out
}

// ─────────────────────────────────────────────────────────────────────────────
// Capability-checked API — IPC-04 (v6): direct security/access_control/ call
// ─────────────────────────────────────────────────────────────────────────────

/// Sends to `ep_id` mailbox with capability check (RULE IPC-04 v6).
///
/// Identical to `send_raw()` but checks `Rights::IPC_SEND` via
/// `security::access_control::check_access()` before any operation.
/// Used by syscall layer (calls from userspace).
/// Internal kernel calls can use `send_raw()` directly.
pub fn send_raw_checked(
    ep_id: EndpointId,
    data: &[u8],
    flags: u32,
    table: &CapTable,
    token: CapToken,
) -> Result<MessageId, IpcError> {
    crate::ipc::capability_bridge::check_channel_access(
        table,
        token,
        ep_id.get(),
        Rights::IPC_SEND,
    )?;
    send_raw(ep_id, data, flags)
}

/// Receives from `ep_id` mailbox with capability check (RULE IPC-04 v6).
///
/// # Required rights: `Rights::IPC_RECV`
pub fn recv_raw_checked(
    ep_id: EndpointId,
    buf: &mut [u8],
    flags: u32,
    table: &CapTable,
    token: CapToken,
) -> Result<usize, IpcError> {
    crate::ipc::capability_bridge::check_channel_access(
        table,
        token,
        ep_id.get(),
        Rights::IPC_RECV,
    )?;
    recv_raw(ep_id, buf, flags)
}

#[cfg(test)]
mod tests {
    use super::{find_slot, mailbox_close, mailbox_open, mailbox_open_count, recv_raw, send_raw, FURTHEST, MAX_RAW_SLOTS, RAW_TABLE};
    use core::sync::atomic::Ordering;
    use crate::ipc::core::types::EndpointId;

    /// Mailboxes come and go in a table that is often full: each one is found, and none that is closed.
    #[test]
    fn a_mailbox_is_found_wherever_it_is() {
        let mut open: Vec<u64> = Vec::new();
        let mut random = 0x9E37_79B9_7F4A_7C15u64;
        let (mut full, mut empty) = (0, 0);
        for turn in 0..40_000u64 {
            random = random.wrapping_mul(0xD1B5_4A32_D192_ED03).rotate_left(23);
            // Half of them as those of servers, that only differ by their high half.
            let id = if random & 1 == 0 { (random >> 40 << 32) | 1 } else { random | 1 << 63 };
            // Mostly opens, then mostly closes.
            if (random >> 8) % 8 < if turn / 1000 % 2 == 0 { 6 } else { 2 } {
                if !open.contains(&id) {
                    let is_open = mailbox_open(EndpointId::new(id).unwrap());
                    assert_eq!(is_open, open.len() < MAX_RAW_SLOTS);
                    if is_open { open.push(id) } else { full += 1 }
                }
            } else if !open.is_empty() {
                let id = open.swap_remove(random as usize / 512 % open.len());
                mailbox_close(EndpointId::new(id).unwrap());
                assert!(find_slot(id).is_none());
            } else {
                empty += 1;
            }
            if turn % 16 == 0 {
                assert!(open.iter().all(|&id| find_slot(id).is_some_and(|slot| RAW_TABLE[slot].endpoint_id.load(Ordering::Acquire) == id)));
                assert_eq!(mailbox_open_count(), open.len());
            }
        }
        assert!(full > 100 && empty > 100);
    }

    /// The table must not be read from end to end to find the servers.
    #[test]
    fn servers_do_not_pile_up() {
        let servers: Vec<u64> = (3..35u64).map(|pid| pid << 32 | 1).collect();
        assert!(servers.iter().all(|&id| mailbox_open(EndpointId::new(id).unwrap())));
        assert!(FURTHEST.load(Ordering::Acquire) < 8, "{}", FURTHEST.load(Ordering::Acquire));
    }

    #[test]
    fn test_raw_mailbox_open_send_recv_roundtrip() {
        let ep = EndpointId::new(5).unwrap();
        mailbox_close(ep);
        assert!(mailbox_open(ep));

        let payload = *b"exo-ipc";
        send_raw(ep, &payload, 0).expect("send raw");

        let mut out = [0u8; 32];
        let n = recv_raw(ep, &mut out, 0x0001).expect("recv raw");
        assert_eq!(&out[..n], &payload);

        mailbox_close(ep);
    }

    #[test]
    fn test_raw_mailbox_send_recv_stress() {
        let ep = EndpointId::new(9).unwrap();
        mailbox_close(ep);
        assert!(mailbox_open(ep));

        for round in 0..1024u16 {
            let payload = [
                (round & 0xFF) as u8,
                (round >> 8) as u8,
                (round as u8).wrapping_mul(3),
                (round as u8).wrapping_mul(7),
            ];
            send_raw(ep, &payload, 0).expect("send raw stress");

            let mut out = [0u8; 32];
            let n = recv_raw(ep, &mut out, 0x0001).expect("recv raw stress");
            assert_eq!(n, payload.len());
            assert_eq!(&out[..n], &payload);
        }

        mailbox_close(ep);
    }

    #[test]
    fn test_raw_recv_too_small_preserves_message() {
        let ep = EndpointId::new(10).unwrap();
        mailbox_close(ep);
        assert!(mailbox_open(ep));

        let payload = *b"oversized-for-small-buffer";
        send_raw(ep, &payload, 0).expect("send raw");

        let mut tiny = [0u8; 4];
        assert_eq!(
            recv_raw(ep, &mut tiny, 0x0001),
            Err(crate::ipc::core::types::IpcError::MessageTooLarge)
        );

        let mut out = [0u8; 64];
        let n = recv_raw(ep, &mut out, 0x0001).expect("recv preserved raw");
        assert_eq!(&out[..n], &payload);

        mailbox_close(ep);
    }

    #[test]
    fn test_fix02_no_auto_open_prevents_raw_table_dos() {
        use super::{has_mailbox, send_raw_no_auto_open};
        for i in 1u64..=130 {
            let bogus = EndpointId::new((1u64 << 63) | (0x9000 + i)).unwrap();
            assert_eq!(
                send_raw_no_auto_open(bogus, b"flood", 0x0001),
                Err(crate::ipc::core::types::IpcError::NotFound)
            );
            assert!(!has_mailbox(bogus));
        }
        // Legitimate mailbox remains allocatable after 130 rejected attempts.
        let legit = EndpointId::new(0x7777).unwrap();
        mailbox_close(legit);
        assert!(mailbox_open(legit));
        assert!(send_raw_no_auto_open(legit, b"ok", 0x0001).is_ok());
        mailbox_close(legit);
    }
}
