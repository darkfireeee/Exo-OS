//! # arch/x86_64/smp/kernel_lock.rs — One processor at a time in the kernel, or several that share it
//!
//! Programs run on every processor, but the kernel was written for one: its system calls expect
//! that nothing else happens in the kernel until they sleep or yield. This lock keeps that true.
//!
//! Some pieces of work were made for several processors at once ([`share`]). They are together in
//! the kernel, but never with one that wants it alone. So each of them only has to get on with the
//! others of the list: `arch/x86_64/together.rs`, `syscall/together`, the copy of the memory of a program
//! by `fork` and its release at the end ([`with_others`]). Before it sleeps, it goes on
//! alone ([`be_alone`]): a change of task or a request to forget addresses never happens otherwise, which
//! [`must_be_alone`] checks. A tick of the clock only comes in if it has something to do there (`scheduler/timer/tick.rs`).
//!
//! - It belongs to a processor, not to a task. It is taken on the way in, from user mode or from
//!   `hlt`, and given back on the way out. A switch between two tasks keeps it.
//! - It is fair: processors enter in the order in which they came, those that share one after the
//!   other without waiting for each other.
//! - A system call takes it once it has been checked, and only if it needs more than its own program
//!   and the clock (`syscall/dispatch`).
//! - A processor that waits has its interrupts off, so it does here what the others need from it:
//!   forgetting address translations, and stopping for ExoPhoenix.
//! - Handlers of those same requests, and of errors of the machine, never take it (`stubs.rs`).
//!
//! What a program may run at the same time as another one is in `scheduler/smp/placement.rs`.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::percpu;
use crate::arch::x86_64::cpu::tsc;
use crate::exophoenix::{interrupts, stall_watch, vote};
use crate::memory::virt::address_space::tlb;

const NOBODY: u32 = u32::MAX;

/// False while a single processor runs tasks: there is then nothing to protect.
#[link_section = ".data.settled"]
static IS_USED: AtomicBool = AtomicBool::new(false);
static DOOR: Door = Door::new();
/// The processor that is alone in the kernel.
static OWNER: AtomicU32 = AtomicU32::new(NOBODY);
/// The processors that share it.
static SHARES: [Share; percpu::MAX_CPUS] = [const { Share(Flag(AtomicU64::new(0)), Step(AtomicU64::new(0), AtomicU64::new(!0))) }; percpu::MAX_CPUS];

/// Who may enter, in the order in which they came.
struct Door {
    next: AtomicU32,
    /// Tickets that have left: one that wants to be alone waits for all those before it.
    served: AtomicU32,
    /// The ticket that may enter now if it shares. Moves on as soon as it has, or once one that was alone leaves.
    sharing: AtomicU32,
}

impl Door {
    const fn new() -> Self {
        Self { next: AtomicU32::new(0), served: AtomicU32::new(0), sharing: AtomicU32::new(0) }
    }

    /// The next ticket. `note` gets its number before it is taken.
    fn take_ticket(&self, note: impl Fn(u32)) -> u32 {
        let mut ticket = self.next.load(Ordering::Relaxed);
        loop {
            note(ticket);
            match self.next.compare_exchange_weak(ticket, ticket.wrapping_add(1), Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return ticket,
                Err(now) => ticket = now,
            }
        }
    }

    /// Takes a ticket, and comes back when it is its turn: when `counter` has its value. `wait` waits for that, and is not believed:
    /// one damaged instruction in it would let two processors in together, and nobody would know. It says which ticket it has waited
    /// for: what is here may have changed since.
    #[inline(always)]
    fn come(&self, counter: &AtomicU32, note: impl Fn(u32), wait: impl Fn(&AtomicU32, u32) -> u32) -> u32 {
        let mut ticket = self.take_ticket(&note);
        loop {
            ticket = wait(counter, ticket);
            match counter.load(Ordering::Acquire).wrapping_sub(ticket) as i32 {
                0 => return ticket,
                // Its turn has gone by, without a word: another one was let in too early.
                1.. => ticket = self.take_ticket(&note),
                _ => vote::repair_quietly(),
            }
        }
    }

    fn enter_alone(&self, note: impl Fn(u32), wait: impl Fn(&AtomicU32, u32) -> u32) {
        self.come(&self.served, note, wait);
    }

    fn leave_alone(&self) {
        // Both have the ticket of the one that leaves, and nobody else is inside. One that shares may enter, and
        // leave, between the two: it adds to the second as well.
        self.sharing.store(self.served.load(Ordering::Relaxed).wrapping_add(1), Ordering::Release);
        self.served.fetch_add(1, Ordering::Release);
    }

    /// `inside` runs before the next one may enter.
    fn enter_shared(&self, note: impl Fn(u32), wait: impl Fn(&AtomicU32, u32) -> u32, inside: impl FnOnce()) {
        let ticket = self.come(&self.sharing, note, wait);
        inside();
        self.sharing.store(ticket.wrapping_add(1), Ordering::Release);
    }

    fn leave_shared(&self) {
        self.served.fetch_add(1, Ordering::Release);
    }

    /// The one that is alone lets those that share come in, and is one of them from now on.
    fn go_on_shared(&self) {
        self.sharing.store(self.served.load(Ordering::Relaxed).wrapping_add(1), Ordering::Release);
    }

    /// Lets in the first of those that wait with one of these tickets. Nobody is inside.
    fn reopen(&self, waiting: impl Iterator<Item = u32>) {
        let served = self.served.load(Ordering::Acquire);
        // One that is behind `served` was forgotten: it comes after the others.
        if let Some(first) = waiting.min_by_key(|ticket| ticket.wrapping_sub(served)) {
            // Those who come later have a ticket that is still to come, whatever has become of the counters.
            let mut next = self.next.load(Ordering::Relaxed);
            while (next.wrapping_sub(first) as i32) <= 0 {
                match self.next.compare_exchange(next, first.wrapping_add(1), Ordering::Relaxed, Ordering::Relaxed) {
                    Ok(_) => break,
                    Err(now) => next = now,
                }
            }
            self.sharing.store(first, Ordering::Release);
            // Another one that waits may do the same at the same time.
            let _ = self.served.compare_exchange(served, first, Ordering::AcqRel, Ordering::Relaxed);
        }
    }

    /// Whether one that waits for this ticket is still inside, alone or as one that shares, from before: a fault has made it
    /// ask again, and it would wait for itself.
    fn is_still_inside(&self, ticket: u32, wants_to_share: bool, (is_alone, shares): (bool, bool)) -> (bool, bool) {
        let is_to_come = |counter: &AtomicU32| (counter.load(Ordering::Acquire).wrapping_sub(ticket) as i32) < 0;
        (is_alone && (wants_to_share || is_to_come(&self.served)), shares && (!wants_to_share || is_to_come(&self.sharing)))
    }

    /// Asked by one that is alone inside.
    fn has_others(&self) -> bool {
        self.next.load(Ordering::Relaxed) != self.served.load(Ordering::Relaxed).wrapping_add(1)
    }
}

/// Alone in its cache line: only its own processor writes it, at every entry.
#[repr(align(64))]
struct Share(Flag, Step);

/// Whether a processor shares the kernel. One that has only one bit for this would believe that it is inside, and run with
/// everybody else, as soon as something changes this bit: anything but [`Flag::YES`] is no.
struct Flag(AtomicU64);

impl Flag {
    const YES: u64 = 0x9E37_79B9_7F4A_7C15;

    #[inline(always)]
    fn load(&self, ordering: Ordering) -> bool {
        self.0.load(ordering) == Self::YES
    }

    #[inline(always)]
    fn store(&self, shares: bool, ordering: Ordering) {
        self.0.store(if shares { Self::YES } else { 0 }, ordering);
    }
}

/// What a processor is about to do at the door, and with which number: a fault may come in the middle ([`settle`]). Then, for one that
/// waits, the same with all its bits the other way round: with a wrong number, it would wait for ever.
struct Step(AtomicU64, AtomicU64);

/// It takes this ticket, to be alone.
const COMES_ALONE: u64 = 1 << 32;
/// It takes this ticket, to share.
const COMES_SHARED: u64 = 2 << 32;
/// It was alone, with this ticket.
const LEAVES_ALONE: u64 = 3 << 32;
const LEAVES_SHARED: u64 = 4 << 32;
/// It was alone, with this ticket, and shares from now on.
const LETS_OTHERS_IN: u64 = 5 << 32;

impl Step {
    #[inline(always)]
    fn begin(&self, step: u64, ticket: u32) {
        self.0.store(step | u64::from(ticket), Ordering::Release);
    }

    #[inline(always)]
    fn end(&self) {
        self.0.store(0, Ordering::Release);
    }

    #[inline(always)]
    fn note(&self, now: u64) {
        self.0.store(now, Ordering::Release);
        self.1.store(!now, Ordering::Release);
    }

    /// What the one that waits is doing, `own` for itself: one of the three may be damaged. Both others are then put right.
    #[inline(always)]
    fn agreed(&self, own: u64) -> u64 {
        let (noted, again) = (self.0.load(Ordering::Relaxed), !self.1.load(Ordering::Relaxed));
        if own == noted && own == again {
            return own;
        }
        // Both may also say that somebody has ended this step.
        let right = if noted == again && is_waiting(noted) { noted } else { own };
        self.note(right);
        right
    }
}

/// Whether this step is that of one that waits.
fn is_waiting(step: u64) -> bool {
    matches!(step & !u64::from(u32::MAX), COMES_ALONE | COMES_SHARED)
}

fn step_of(cpu: u32) -> &'static Step {
    &SHARES[cpu as usize].1
}

/// Last time (TSC) the owner showed that it was not stuck.
static LAST_SIGN: AtomicU64 = AtomicU64::new(0);

/// Starts the use of the lock. The calling processor has it from then on.
///
/// # Safety
/// Once, by the only processor that runs tasks, with its interrupts off.
pub unsafe fn start() {
    DOOR.enter_alone(|_| (), |_, ticket| ticket);
    OWNER.store(percpu::current_cpu_id(), Ordering::Relaxed);
    sign_of_life();
    IS_USED.store(true, Ordering::Release);
}

/// The other processors are stopped for good, wherever they were: the calling one is alone in the kernel from now on.
pub fn take_for_good() {
    for Share(shares, step) in &SHARES {
        shares.store(false, Ordering::Release);
        step.end();
    }
    let ticket = DOOR.next.load(Ordering::Acquire);
    DOOR.served.store(ticket, Ordering::Release);
    DOOR.sharing.store(ticket, Ordering::Release);
    DOOR.next.store(ticket.wrapping_add(1), Ordering::Release);
    OWNER.store(percpu::current_cpu_id(), Ordering::Release);
    sign_of_life();
}

/// True once every processor may run tasks.
pub fn is_used() -> bool {
    IS_USED.load(Ordering::Acquire)
}

/// The processor that is alone in the kernel. A number that no processor has is as nobody.
pub fn owner() -> Option<u32> {
    Some(OWNER.load(Ordering::Acquire)).filter(|&cpu| cpu < percpu::MAX_CPUS as u32)
}

/// True if `cpu` shares the kernel with others.
pub fn is_sharing(cpu: u32) -> bool {
    SHARES[cpu as usize].0.load(Ordering::Acquire)
}

/// True if the calling processor shares the kernel with others.
#[cfg(not(test))]
#[inline]
pub fn shares_now() -> bool {
    is_used() && is_sharing(percpu::current_cpu_id())
}

#[cfg(test)]
std::thread_local!(static SHARES_IN_TEST: core::cell::Cell<bool> = const { core::cell::Cell::new(false) });

#[cfg(test)]
pub fn shares_now() -> bool {
    SHARES_IN_TEST.get()
}

/// Runs `work` as a processor that shares the kernel does.
#[cfg(test)]
pub fn as_one_that_shares<T>(work: impl FnOnce() -> T) -> T {
    SHARES_IN_TEST.set(true);
    let result = work();
    SHARES_IN_TEST.set(false);
    result
}

/// True if the calling processor is in the kernel, alone or not.
#[inline]
pub fn is_inside() -> bool {
    let me = percpu::current_cpu_id();
    is_used() && (OWNER.load(Ordering::Acquire) == me || is_sharing(me))
}

/// True if `cpu` waits for its turn to enter the kernel.
pub fn is_at_the_door(cpu: u32) -> bool {
    is_waiting(step_of(cpu).0.load(Ordering::Acquire))
}

/// A processor that keeps the others out.
pub fn who_is_inside() -> Option<u32> {
    owner().or_else(|| (0..percpu::MAX_CPUS as u32).find(|&cpu| is_sharing(cpu)))
}

/// To be called by what changes task, or anything that those that share the kernel rely on.
#[inline]
#[track_caller]
pub fn must_be_alone() {
    assert!(!shares_now(), "a processor that shares the kernel wants it alone");
}

/// Called by the owner when its clock ticks: it works, even if this takes long.
pub fn sign_of_life() {
    LAST_SIGN.store(tsc::read_tsc(), Ordering::Release);
}

/// Time (TSC cycles) since the owner showed that it was not stuck, for one that waits since `since`: those that share
/// the kernel give no sign.
pub fn silence(since: u64) -> u64 {
    tsc::read_tsc().saturating_sub(LAST_SIGN.load(Ordering::Acquire).max(since))
}

/// Waits until `counter` has come to `ticket`, or is past it.
fn wait_for(counter: &AtomicU32, ticket: u32, me: u32) -> u32 {
    let is_to_come = |counter: &AtomicU32, ticket: u32| (counter.load(Ordering::Acquire).wrapping_sub(ticket) as i32) < 0;
    if !is_to_come(counter, ticket) {
        return ticket;
    }
    assert!(OWNER.load(Ordering::Acquire) != me && !is_sharing(me), "a processor waits for itself");
    let since = tsc::read_tsc();
    let mut step = u64::from(ticket) | if core::ptr::eq(counter, &DOOR.served) { COMES_ALONE } else { COMES_SHARED };
    step_of(me).note(step);
    loop {
        // What this loop keeps may be damaged as well: where to look comes from what three places say, and who asks from the processor.
        // The others only know what is noted: it must be what this one waits for.
        let me = percpu::current_cpu_id();
        step = step_of(me).agreed(step);
        let counter = if step & !u64::from(u32::MAX) == COMES_ALONE { &DOOR.served } else { &DOOR.sharing };
        if !is_to_come(counter, step as u32) {
            return step as u32;
        }
        answer_others(me, since);
        core::hint::spin_loop();
    }
}

/// The kernel, shared with other processors, until it is dropped.
#[must_use]
pub struct Together {
    /// Not if the processor was already in the kernel, or if there is a single one.
    has_entered: bool,
    _not_send: core::marker::PhantomData<*mut ()>,
}

/// Enters the kernel with the other processors that share it. For work that is on the list above.
///
/// Interrupts must be off, and stay so until this is dropped.
#[inline]
pub fn share() -> Together {
    let me = percpu::current_cpu_id();
    end_former_step(me);
    let has_entered = is_used() && OWNER.load(Ordering::Acquire) != me && !is_sharing(me);
    if has_entered {
        let come_in = || SHARES[me as usize].0.store(true, Ordering::Release);
        DOOR.enter_shared(|ticket| step_of(me).begin(COMES_SHARED, ticket), |counter, ticket| wait_for(counter, ticket, me), come_in);
        step_of(me).end();
    }
    Together { has_entered, _not_send: core::marker::PhantomData }
}

impl Drop for Together {
    fn drop(&mut self) {
        if self.has_entered {
            stop_sharing();
        }
    }
}

fn stop_sharing() {
    let me = percpu::current_cpu_id();
    // Already done if the task was stopped meanwhile: see `be_alone`.
    if SHARES[me as usize].0.load(Ordering::Acquire) {
        step_of(me).begin(LEAVES_SHARED, 0);
        SHARES[me as usize].0.store(false, Ordering::Release);
        DOOR.leave_shared();
        step_of(me).end();
    }
}

/// Ends what this processor was doing at the door when a fault came: the others would wait for it for ever. It is then in the
/// kernel, or not, as if nothing had happened.
///
/// Interrupts must be off, and the thread that runs here has no lock.
pub fn settle() {
    if !is_used() {
        return;
    }
    let me = percpu::current_cpu_id();
    let state = step_of(me).0.load(Ordering::Acquire);
    let (step, ticket) = (state & !0xFFFF_FFFF, state as u32);
    let share = &SHARES[me as usize].0;
    // It had no ticket yet, or somebody else has taken this one.
    let has_ticket = || DOOR.next.load(Ordering::Acquire) != ticket;
    if matches!(step, COMES_ALONE | COMES_SHARED) && has_ticket() {
        let inside = (OWNER.load(Ordering::Acquire) == me, share.load(Ordering::Acquire));
        let (was_alone, was_sharing) = DOOR.is_still_inside(ticket, step == COMES_SHARED, inside);
        if was_alone {
            OWNER.store(NOBODY, Ordering::Release);
            DOOR.leave_alone();
        }
        if was_sharing {
            share.store(false, Ordering::Release);
            DOOR.leave_shared();
        }
    }
    match step {
        COMES_ALONE if has_ticket() && wait_at_least(&DOOR.served, ticket, me) => OWNER.store(me, Ordering::Release),
        COMES_SHARED if has_ticket() && wait_at_least(&DOOR.sharing, ticket, me) => {
            share.store(true, Ordering::Release);
            DOOR.sharing.store(ticket.wrapping_add(1), Ordering::Release);
        }
        LEAVES_ALONE => {
            OWNER.store(NOBODY, Ordering::Release);
            if DOOR.served.load(Ordering::Acquire) == ticket {
                DOOR.leave_alone();
            }
        }
        LEAVES_SHARED => {
            share.store(false, Ordering::Release);
            DOOR.leave_shared();
        }
        LETS_OTHERS_IN => {
            share.store(true, Ordering::Release);
            OWNER.store(NOBODY, Ordering::Release);
            if DOOR.sharing.load(Ordering::Acquire) == ticket {
                DOOR.sharing.store(ticket.wrapping_add(1), Ordering::Release);
            }
        }
        _ => {}
    }
    step_of(me).end();
}

/// For one that has waited for long, although nobody is in the kernel: somebody has left without a word. A fault has changed
/// what it knew, and not where it was.
pub fn reopen() {
    if who_is_inside().is_none() {
        let waiting = (0..percpu::MAX_CPUS as u32).filter(|&cpu| is_at_the_door(cpu)).map(|cpu| step_of(cpu).0.load(Ordering::Acquire) as u32);
        DOOR.reopen(waiting);
    }
}

/// This processor runs a program, and the others believe that it is in the kernel.
pub fn say_goodbye() {
    stop_sharing();
    kernel_lock_leave();
}

/// For whoever comes in: this may be the handler of a fault that has come while this processor was at the door.
#[inline(always)]
fn end_former_step(me: u32) {
    if step_of(me).0.load(Ordering::Relaxed) != 0 {
        settle();
    }
}

/// Waits until `counter` has come to `ticket`. `false` if it is past it.
fn wait_at_least(counter: &AtomicU32, ticket: u32, me: u32) -> bool {
    let since = tsc::read_tsc();
    loop {
        match counter.load(Ordering::Acquire).wrapping_sub(ticket) as i32 {
            0 => return true,
            1.. => return false,
            _ => answer_others(me, since),
        }
        core::hint::spin_loop();
    }
}

/// Changes each time that somebody leaves the kernel.
pub fn stay() -> u32 {
    DOOR.served.load(Ordering::Acquire)
}

/// Goes on alone, if the kernel was shared: to sleep, or to deal with an error. The caller has no lock.
///
/// Others may have done anything meanwhile: what the caller was about to wait for may be there already.
pub fn be_alone() {
    #[cfg(test)]
    SHARES_IN_TEST.set(false);
    if shares_now() {
        stop_sharing();
        kernel_lock_enter();
    }
}

/// Does a piece of work with the others that share the kernel, for one that is alone: work that is on the list above. It is
/// alone again afterwards.
///
/// To be called only where another task could run: the others may have done anything meanwhile.
pub fn with_others<T>(work: impl FnOnce() -> T) -> T {
    let me = percpu::current_cpu_id();
    if !is_used() || owner() != Some(me) {
        return work();
    }
    let _interrupts_off = crate::arch::x86_64::irqs_off();
    step_of(me).begin(LETS_OTHERS_IN, DOOR.served.load(Ordering::Relaxed));
    SHARES[me as usize].0.store(true, Ordering::Release);
    OWNER.store(NOBODY, Ordering::Release);
    DOOR.go_on_shared();
    step_of(me).end();
    let result = work();
    be_alone();
    result
}

/// Enters the kernel alone. Returns true if [`kernel_lock_leave`] must be called on the way out, and
/// false if this processor was already in the kernel.
///
/// Interrupts must be off.
#[no_mangle]
pub extern "C" fn kernel_lock_enter() -> bool {
    if !is_used() {
        return false;
    }
    let me = percpu::current_cpu_id();
    end_former_step(me);
    if OWNER.load(Ordering::Acquire) == me || is_sharing(me) {
        return false;
    }
    DOOR.enter_alone(|ticket| step_of(me).begin(COMES_ALONE, ticket), |counter, ticket| wait_for(counter, ticket, me));
    // It may have waited for long.
    let me = percpu::current_cpu_id();
    OWNER.store(me, Ordering::Release);
    step_of(me).end();
    sign_of_life();
    true
}

/// Leaves the kernel, if this processor is in it.
///
/// Interrupts must be off, and stay so until user mode or `hlt`.
#[no_mangle]
pub extern "C" fn kernel_lock_leave() {
    let me = percpu::current_cpu_id();
    if is_used() && OWNER.load(Ordering::Acquire) == me {
        step_of(me).begin(LEAVES_ALONE, DOOR.served.load(Ordering::Relaxed));
        OWNER.store(NOBODY, Ordering::Release);
        DOOR.leave_alone();
        step_of(me).end();
    }
}

/// Lets the other processors in, if one waits. For a task that waits for something while it stays
/// in the kernel: what it waits for may have to come from another processor.
///
/// To be called only where another task could run: what the kernel keeps may change here.
pub fn let_others_in() {
    if !is_used() || owner() != Some(percpu::current_cpu_id()) || !DOOR.has_others() {
        return;
    }
    let _interrupts_off = crate::arch::x86_64::irqs_off();
    kernel_lock_leave();
    kernel_lock_enter();
}

/// What the owner may be waiting for, done without the interrupt that asks for it.
#[inline]
fn answer_others(me: u32, since: u64) {
    tlb::answer_pending(me);
    interrupts::answer_pending_freeze();
    stall_watch::check_owner(since);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_used_before_the_start() {
        assert!(!kernel_lock_enter());
        kernel_lock_leave();
        let_others_in();
        drop(share());
        must_be_alone();
        assert_eq!((owner(), who_is_inside()), (None, None));
    }

    #[test]
    fn one_wrong_bit_lets_nobody_in() {
        let flag = Flag(AtomicU64::new(0));
        for bit in 0..64 {
            flag.0.store(1 << bit, Ordering::Relaxed);
            assert!(!flag.load(Ordering::Relaxed));
        }
        flag.store(true, Ordering::Relaxed);
        assert!(flag.load(Ordering::Relaxed));
        flag.store(false, Ordering::Relaxed);
        assert!(!flag.load(Ordering::Relaxed));
    }

    fn wait(counter: &AtomicU32, ticket: u32) -> u32 {
        while counter.load(Ordering::Acquire) != ticket {
            std::thread::yield_now();
        }
        ticket
    }

    fn is_there(counter: &AtomicU32, ticket: u32) -> u32 {
        assert_eq!(counter.load(Ordering::Relaxed), ticket, "it would wait");
        ticket
    }

    /// Any bit of any of the three: what it does and its number are the same, and all three are right again.
    #[test]
    fn a_damaged_ticket_is_found_again() {
        let step = Step(AtomicU64::new(0), AtomicU64::new(!0));
        let is_right = |expected: u64| step.0.load(Ordering::Relaxed) == expected && step.0.load(Ordering::Relaxed) == !step.1.load(Ordering::Relaxed);
        for does in [COMES_ALONE, COMES_SHARED] {
            for own in [0, 7, u32::MAX, 0x8000_0000].map(|ticket| does | u64::from(ticket)) {
                for bit in 0..64 {
                    step.note(own);
                    assert!(step.agreed(own ^ 1 << bit) == own && is_right(own));
                    for damaged in [&step.0, &step.1] {
                        damaged.fetch_xor(1 << bit, Ordering::Relaxed);
                        assert!(step.agreed(own) == own && is_right(own));
                    }
                }
                // The recovery has ended it, or somebody else has had this place.
                step.note(0);
                assert!(step.agreed(own) == own && is_right(own));
            }
        }
        // One whose own number is damaged still comes in, with the right one.
        let door = Door { next: AtomicU32::new(9), served: AtomicU32::new(9), sharing: AtomicU32::new(9) };
        door.enter_alone(|ticket| step.note(COMES_ALONE | u64::from(ticket)), |counter, ticket| is_there(counter, step.agreed(COMES_ALONE | u64::from(ticket ^ 1 << 30)) as u32));
        door.leave_alone();
        assert_eq!((door.served.load(Ordering::Relaxed), door.sharing.load(Ordering::Relaxed)), (10, 10));
    }

    /// One that is alone changes two numbers that must stay equal, without any other protection. Those that share add
    /// to a counter that one alone must never see move.
    #[test]
    fn one_alone_is_really_alone() {
        struct Numbers(core::cell::UnsafeCell<(u64, u64)>);
        // SAFETY: what this test checks.
        unsafe impl Sync for Numbers {}
        /// Some go on with the others: they only read from then on.
        const LET_IN: u32 = 5;
        const TURNS: u32 = 20_000;
        // The numbers of the tickets start again from zero on the way.
        let start = u32::MAX - 3 * TURNS;
        let door = Door { next: AtomicU32::new(start), served: AtomicU32::new(start), sharing: AtomicU32::new(start) };
        let (numbers, together) = (Numbers(Default::default()), AtomicU32::new(0));
        let (door, shared_numbers, inside) = (&door, &numbers, &together);
        std::thread::scope(|scope| {
            for who in 0..4u32 {
                scope.spawn(move || {
                    for turn in 0..TURNS {
                        let numbers = shared_numbers.0.get();
                        if (turn + who) % 4 == 0 {
                            door.enter_alone(|_| (), wait);
                            assert_eq!(inside.load(Ordering::Relaxed), 0, "somebody else is there");
                            // SAFETY: nobody else is inside, if the lock works.
                            unsafe {
                                (*numbers).0 += 1;
                                core::hint::spin_loop();
                                (*numbers).1 += 1;
                            }
                            assert_eq!(inside.load(Ordering::Relaxed), 0, "somebody else has come");
                            if turn % LET_IN == 0 {
                                inside.fetch_add(1, Ordering::Relaxed);
                                door.go_on_shared();
                                // SAFETY: as below.
                                let (a, b) = unsafe { *numbers };
                                assert_eq!(a, b);
                                inside.fetch_sub(1, Ordering::Relaxed);
                                door.leave_shared();
                            } else {
                                door.leave_alone();
                            }
                        } else {
                            door.enter_shared(|_| (), wait, || {
                                inside.fetch_add(1, Ordering::Relaxed);
                            });
                            // SAFETY: nobody writes while somebody shares, if the lock works.
                            let (a, b) = unsafe { *numbers };
                            assert_eq!(a, b);
                            inside.fetch_sub(1, Ordering::Relaxed);
                            door.leave_shared();
                        }
                    }
                });
            }
        });
        assert_eq!(numbers.0.into_inner(), (u64::from(TURNS), u64::from(TURNS)));
    }

    /// Whoever waits is told that it may come in, and it is not true. Then nobody has called it, and its turn is over.
    #[test]
    fn nobody_comes_in_before_its_turn() {
        for start in [0, u32::MAX - 3] {
            let new = |at| AtomicU32::new(at);
            let door = Door { next: new(start), served: new(start), sharing: new(start) };
            for shares in [false, true] {
                let first = door.next.load(Ordering::Relaxed);
                door.enter_alone(|_| (), wait);
                let (times, seen) = (core::cell::Cell::new(0), core::cell::RefCell::new(std::vec::Vec::new()));
                let lies = |_: &AtomicU32, ticket| {
                    seen.borrow_mut().push(ticket);
                    times.set(times.get() + 1);
                    if times.get() == 4 {
                        // The one inside leaves, and then another one that was never there.
                        door.leave_alone();
                        door.leave_alone();
                    }
                    ticket
                };
                if shares { door.enter_shared(|_| (), lies, || ()) } else { door.enter_alone(|_| (), lies) }
                let at = |i| first.wrapping_add(i);
                assert_eq!(*seen.borrow(), [at(1), at(1), at(1), at(1), at(2)]);
                if shares { door.leave_shared() } else { door.leave_alone() }
                assert_eq!(door.served.load(Ordering::Relaxed), at(3));
                assert_eq!(door.sharing.load(Ordering::Relaxed), at(3));
            }
        }
    }

    /// One has gone without giving its ticket back. The others come in all the same, in their order.
    #[test]
    fn a_door_that_nobody_keeps_opens_again() {
        let new = |at| AtomicU32::new(at);
        for start in [0, u32::MAX - 1] {
            let ticket = |i: u32| start.wrapping_add(i);
            // The first one is lost. One that wants to be alone and two that share wait.
            let door = Door { next: new(ticket(4)), served: new(start), sharing: new(ticket(1)) };
            let mut waiting = std::vec![ticket(3), ticket(1), ticket(2)];
            for i in 1..4 {
                door.reopen(waiting.iter().copied());
                assert_eq!((door.served.load(Ordering::Relaxed), door.sharing.load(Ordering::Relaxed)), (ticket(i), ticket(i)));
                waiting.retain(|&own| own != ticket(i));
                door.leave_alone();
            }
            // One that the door has passed.
            door.reopen([ticket(2)].into_iter());
            assert_eq!(door.served.load(Ordering::Relaxed), ticket(2));
            // One bit has changed in a ticket: it comes in, and so do all those after it.
            let far = ticket(5) ^ 1 << 20;
            door.reopen([far].into_iter());
            door.leave_alone();
            let next = door.take_ticket(|_| ());
            assert_eq!((next, door.served.load(Ordering::Relaxed)), (far.wrapping_add(1), far.wrapping_add(1)));
        }
    }

    /// One that is inside asks to come in: only then it is told to leave first, never when it has just come in.
    #[test]
    fn nobody_waits_for_itself() {
        let door = Door { next: AtomicU32::new(8), served: AtomicU32::new(5), sharing: AtomicU32::new(6) };
        let (alone, sharing, neither) = ((true, false), (false, true), (false, false));
        for (ticket, wants_to_share, inside, expected) in [
            (7, false, alone, alone),
            (7, true, alone, alone),
            (7, false, sharing, sharing),
            (7, true, sharing, sharing),
            // Its turn has come.
            (5, false, alone, neither),
            (6, true, sharing, neither),
            (7, false, neither, neither),
            (7, true, neither, neither),
        ] {
            assert_eq!(door.is_still_inside(ticket, wants_to_share, inside), expected, "{ticket} {wants_to_share} {inside:?}");
        }
    }

    /// One that was alone lets the others in for a while. Nobody who wants to be alone comes in before it has left.
    #[test]
    fn one_alone_goes_on_with_the_others() {
        let door = Door::new();
        let must_wait = |counter: &AtomicU32, ticket| assert_ne!(counter.load(Ordering::Relaxed), ticket, "it would come in");
        door.enter_alone(|_| (), is_there);
        door.go_on_shared();
        door.enter_shared(|_| (), is_there, || {});
        let last = door.take_ticket(|_| ());
        must_wait(&door.served, last);
        door.leave_shared();
        must_wait(&door.served, last);
        door.leave_shared();
        is_there(&door.served, last);
        door.leave_alone();
        door.enter_shared(|_| (), is_there, || {});
        door.leave_shared();
        door.enter_alone(|_| (), is_there);
    }

    #[test]
    fn those_that_share_do_not_wait_for_each_other() {
        let door = Door::new();
        for _ in 0..3 {
            door.enter_shared(|_| (), is_there, || {});
        }
        // One that wants to be alone waits for the three, and those behind it wait for it.
        let ticket = door.take_ticket(|_| ());
        assert_eq!((ticket, door.served.load(Ordering::Relaxed)), (3, 0));
        door.next.fetch_add(1, Ordering::Relaxed);
        for _ in 0..3 {
            assert_ne!(door.served.load(Ordering::Relaxed), ticket);
            door.leave_shared();
        }
        assert_eq!(door.served.load(Ordering::Relaxed), ticket);
        assert_ne!(door.sharing.load(Ordering::Relaxed), 4);
        assert!(door.has_others());
        door.leave_alone();
        assert_eq!(door.sharing.load(Ordering::Relaxed), 4);
    }

    /// The number is known before the ticket is taken: after a fault, whoever has it can still use it.
    #[test]
    fn a_ticket_is_noted_before_it_is_taken() {
        let door = Door::new();
        let noted = core::cell::Cell::new(None);
        for expected in 0..3 {
            let ticket = door.take_ticket(|ticket| {
                assert_eq!(door.next.load(Ordering::Relaxed), ticket, "it was taken already");
                noted.set(Some(ticket));
            });
            assert_eq!((ticket, noted.take()), (expected, Some(expected)));
        }
        assert!(wait_at_least(&AtomicU32::new(7), 7, 0));
        assert!(!wait_at_least(&AtomicU32::new(8), 7, 0), "it was that of somebody else");
        assert!(wait_at_least(&AtomicU32::new(0), 0, 0) && !wait_at_least(&AtomicU32::new(0), u32::MAX, 0));
    }
}
