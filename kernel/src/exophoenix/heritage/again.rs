//! The programs that the kernel before has left, made again by this one.
//!
//! Their pages and their tables are where they were: `memory.rs` has kept them. Only the top table is new, since it leads to this
//! kernel as well. They get the numbers that they had, before anybody else can have them, and go on once the servers are there.
//! What several of them had in common they have in common again: files, pipes, connections, pages.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ptr::NonNull;
use core::sync::atomic::Ordering;

use super::letter::{each_page, Reader};
use super::maker::Maker;
use super::place;
use super::record::{blob_of, unpack, Channel, Ended, Object, Part, Program};
use crate::arch::x86_64::terminal::debug_write;
use crate::exophoenix::spare;
use crate::fs::exofs::core::BlobId;
use crate::memory::core::{Frame, PhysAddr};
use crate::memory::virt::vma::SharedPages;
use crate::process::core::pcb::{Credentials, ProcessControlBlock, ProcessState};
use crate::process::core::pid::{Pid, PID_ALLOCATOR};
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::process::lifecycle::exit::tell_parent_of_the_end;
use crate::process::signal::default::Signal;
use crate::scheduler::core::task::{CpuId, ThreadControlBlock, ThreadId};
use crate::scheduler::smp::placement;
use crate::scheduler::sync::spinlock::SpinLock;
use crate::security::shares;
use crate::syscall::fs_bridge::{byte_queue, cleanup_closed_blob, pseudo_blob, unix_socket};

struct Waiting(Vec<NonNull<ThreadControlBlock>>);

// SAFETY: threads that nobody runs yet, and that only this list knows.
unsafe impl Send for Waiting {}

/// Threads that go on once the servers are there.
static WAITING: SpinLock<Waiting> = SpinLock::new(Waiting(Vec::new()));

/// Makes the programs of the letter again. Called once `init` exists and before it runs: nobody else has a number yet.
pub fn make_programs() {
    let first = spare::left_programs();
    if first == 0 {
        return;
    }
    let Letter { programs, mut ended, channels, common } = read(first);
    // Whatever becomes of them, they are only made once.
    spare::leave_programs(0);
    let numbers: Vec<u64> = programs.iter().map(|program| program.process.pid).collect();
    let mut maker = Maker { numbers, common, files: BTreeMap::new() };
    let mut count = 0;
    for program in &programs {
        // SAFETY: this kernel has not started any program: the letter says who has these pages.
        match unsafe { maker.make(program) } {
            Ok(threads) => {
                WAITING.lock().0.extend(threads);
                count += 1;
            }
            Err(why) => {
                debug_write(alloc::format!("\n[ExoPhoenix] le programme {} est perdu : {why}\n", program.process.pid).as_bytes());
                ended.push(killed(program));
            }
        }
    }
    // Those that nobody has any more: the other end sees it.
    channels.into_iter().for_each(cleanup_closed_blob);
    ended.iter().for_each(bury);
    let _is_whole = each_page(first, &place::is_kept, &mut |page| {
        if place::is_somebodys(page) {
            place::give_back(page);
        }
    });
    debug_write(alloc::format!("\n[ExoPhoenix] {count} programmes repris du noyau précédent\n").as_bytes());
}

#[derive(Default)]
struct Letter {
    programs: Vec<Program>,
    ended: Vec<Ended>,
    channels: Vec<BlobId>,
    /// Objects, by their numbers.
    common: BTreeMap<u64, Arc<SharedPages>>,
}

fn read(first: u64) -> Letter {
    let mut letter = Letter::default();
    let Some(mut text) = Reader::new(first, &place::is_kept) else { return letter };
    while let Some(Some(part)) = Part::read(&mut text) {
        match part {
            Part::Object(object) => _ = letter.common.insert(object.number, pages_of(&object)),
            Part::Channel(channel) => letter.channels.extend(take_back(&channel)),
            Part::Program(program) => letter.programs.push(program),
            Part::Ended(ended) => letter.ended.push(ended),
        }
    }
    letter
}

/// The last area that shows them gives them back, as any others.
fn pages_of(object: &Object) -> Arc<SharedPages> {
    let pages = object.pages.iter().inspect(|page| _ = place::is_somebodys(page[1]));
    Arc::new(SharedPages::from_pages(pages.map(|&[index, page]| (index, Frame::containing(PhysAddr::new(page))))))
}

/// A pipe, or one end of a connection. `None`: whoever has it is lost as well, for want of it.
fn take_back(channel: &Channel) -> Option<BlobId> {
    let ends = &channel.ends;
    let (blob, peer) = (blob_of(&ends.blob), blob_of(&ends.peer));
    // Nobody else gets one of these numbers, even that of an end that has gone.
    pseudo_blob::is_taken(&blob);
    pseudo_blob::is_taken(&peer);
    let bytes = unpack(&channel.bytes)?;
    byte_queue::take_back(&blob, (peer, ends.room as usize, &bytes), shares::account_of(ends.user as u32)).ok()?;
    if !channel.socket.is_empty() {
        unix_socket::kept::take_back(blob, &channel.socket).ok()?;
    }
    Some(blob)
}

/// The end of a program that this kernel could not make again.
fn killed(program: &Program) -> Ended {
    let process = &program.process;
    Ended {
        pid: process.pid,
        ppid: process.ppid,
        sid: process.sid,
        pgid: process.pgid,
        code: 0x8000_0000 | u64::from(Signal::SIGKILL.number()),
        user: process.users[2],
        time_ns: process.past_ns,
        children_ns: process.children_ns,
        is_told: 0,
    }
}

/// Leaves what a parent asks for (`wait4`) of a program that has ended.
fn bury(ended: &Ended) {
    let (pid, parent) = (Pid(ended.pid as u32), Pid(ended.ppid as u32));
    let has_a_parent = parent != Pid::INIT && PROCESS_REGISTRY.find_by_pid(parent).is_some_and(|parent| parent.state() != ProcessState::Zombie);
    // Its number may be taken already, by what was left of it.
    if !has_a_parent || PROCESS_REGISTRY.find_by_pid(pid).is_some() {
        return;
    }
    let _was_free = PID_ALLOCATOR.take(pid.0);
    let users = Credentials::new(ended.user as u32, u32::MAX);
    let Some(pcb) = ProcessControlBlock::try_new(pid, parent, ThreadId(0), users, 1, 0, 0) else { return };
    pcb.dec_threads();
    pcb.set_session_id(ended.sid as u32);
    pcb.set_pgroup_id(ended.pgid as u32);
    pcb.exit_code.store(ended.code as u32, Ordering::Release);
    pcb.past_ns.store(ended.time_ns, Ordering::Release);
    pcb.children_ns.store(ended.children_ns, Ordering::Release);
    pcb.set_exiting();
    if ended.is_told == 0 {
        tell_parent_of_the_end(&pcb);
        if pcb.ppid() != parent {
            // It has asked not to know.
            PID_ALLOCATOR.free(pid.0);
            return;
        }
    }
    pcb.set_state(ProcessState::Zombie);
    // Full: its parent finds that it has no such child.
    let _is_there = PROCESS_REGISTRY.insert(pcb).is_ok();
}

/// The servers are there: the programs go on.
pub fn go_on() {
    let threads = core::mem::take(&mut WAITING.lock().0);
    for thread in threads {
        // SAFETY: made by `make`, given to nobody yet, and no queue is locked.
        unsafe {
            let cpu = placement::for_new_thread(false, CpuId(0), &thread.as_ref().cpu_affinity_mask());
            crate::scheduler::core::switch::start_thread(cpu, thread);
        }
    }
}
