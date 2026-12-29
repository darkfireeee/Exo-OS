//! One program of the letter, made again.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ptr::NonNull;
use core::sync::atomic::Ordering;

use super::record::{blob_of, shows, unpack, Area, File, Program, ThreadAsAWhole};
use super::start::prepare_stack;
use super::tables;
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::memory::core::{PageFlags, PhysAddr, VirtAddr};
use crate::memory::virt::address_space::fork_impl::KERNEL_AS_CLONER;
use crate::memory::virt::address_space::UserAddressSpace;
use crate::memory::virt::vma::{SharedPages, VmaBacking, VmaDescriptor, VmaFlags};
use crate::process::alarms;
use crate::process::core::pcb::{close_all_files, Credentials, Groups, ProcessControlBlock, ProcessState};
use crate::process::core::pid::{Pid, Tid, PID_ALLOCATOR, TID_ALLOCATOR};
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::process::core::tcb::{ProcessThread, ThreadAddress};
use crate::process::lifecycle::fork::AddressSpaceCloner;
use crate::process::signal::default::{SigAction, SigActionKind, Signal};
use crate::process::signal::queue::SigInfo;
use crate::scheduler::core::task::{Priority, SchedPolicy, ThreadControlBlock, ThreadId};
use crate::scheduler::smp::CpuSet;
use crate::security::zero_trust;
use crate::syscall::fs_bridge::{byte_queue, is_device, shown_again, tty_handle, KernelFdKind};

type Threads = Vec<NonNull<ThreadControlBlock>>;

/// What the programs that are made have with those that are to come.
pub(super) struct Maker {
    /// The numbers of all of them.
    pub numbers: Vec<u64>,
    /// Objects, by their numbers.
    pub common: BTreeMap<u64, Arc<SharedPages>>,
    /// Open files, by `File::open`: a descriptor of the first program that has it.
    pub files: BTreeMap<u64, u32>,
}

impl Maker {
    /// Nothing is left of a program that cannot be made as it was.
    ///
    /// # Safety
    /// The pages that `program` names are its own, and nobody has used them since.
    pub unsafe fn make(&mut self, program: &Program) -> Result<Threads, &'static str> {
        let process = &program.process;
        let pid = Pid(process.pid as u32);
        let main = program.threads.first().ok_or("il n'a rien à faire")?;
        let users = Credentials {
            uid: process.users[0] as u32,
            gid: process.users[1] as u32,
            euid: process.users[2] as u32,
            egid: process.users[3] as u32,
            suid: process.users[4] as u32,
            sgid: process.users[5] as u32,
            groups: Groups::new(&program.groups.iter().map(|&group| group as u32).collect::<Vec<_>>()).ok_or("ses groupes")?,
        };
        if !PID_ALLOCATOR.take(pid.0) {
            return Err("son numéro est pris");
        }
        // SAFETY: caller's contract.
        let memory = unsafe { tables::new_top(process.root) }.map(|root| Box::new(UserAddressSpace::new(PhysAddr::new(root), process.pid)));
        let memory = memory.ok_or("plus de mémoire")?;
        // A parent that was not kept: `init` collects the end of this one.
        let parent = if self.numbers.contains(&process.ppid) { process.ppid as u32 } else { Pid::INIT.0 };
        let most = program.files.iter().map(|file| file.number + 1).max().unwrap_or(0).max(1024) as usize;
        let root = memory.pml4_phys().as_u64();
        let pcb = ProcessControlBlock::try_new(pid, Pid(parent), ThreadId(main.thread.tid), users, most, root, Box::into_raw(memory) as usize);
        PROCESS_REGISTRY.insert(pcb.ok_or("plus de mémoire")?).map_err(|_| "la liste des programmes est pleine")?;
        let pcb = PROCESS_REGISTRY.find_by_pid(pid).ok_or("la liste des programmes")?;
        self.equip(pcb, program).inspect_err(|_| self.take_away(pcb))
    }

    /// All that it had. From here on, it is counted for its own user.
    fn equip(&mut self, pcb: &ProcessControlBlock, program: &Program) -> Result<Threads, &'static str> {
        let process = &program.process;
        // SAFETY: its memory stays as long as it does.
        let memory = unsafe { pcb.address_space_ptr().cast::<UserAddressSpace>().as_ref() }.ok_or("sa mémoire")?;
        for area in &program.areas {
            let area = Box::into_raw(Box::new(self.area_of(area, pcb.pid)?));
            // SAFETY: a new area, that the tree has from now on.
            if !unsafe { memory.insert_vma(area) } {
                // SAFETY: the tree did not take it.
                drop(unsafe { Box::from_raw(area) });
                return Err("sa mémoire");
            }
        }
        memory.heap_start.store(process.heap[2], Ordering::Release);
        memory.heap_end.store(process.heap[3], Ordering::Release);
        tell(pcb, program).ok_or("ses réglages")?;
        self.open_files(pcb, &program.files)?;
        let threads = program.threads.iter().map(|thread| make_thread(pcb, thread).ok_or("un de ses fils")).collect::<Result<Threads, _>>()?;
        if !alarms::take_back(pcb.pid.0, &program.alarms) {
            return Err("ses minuteries");
        }
        zero_trust::take_back_restrictions(pcb.pid.0, process.restrictions);
        crate::security::activity::started_a_program(pcb);
        // SAFETY: made just now, and given to nobody.
        if let Some(main) = unsafe { pcb.main_thread_ptr().as_ref() }.filter(|_| process.is_stopped != 0) {
            // It stops before it does anything.
            let _is_there = main.sig_queue.enqueue(SigInfo::kernel(Signal::SIGSTOP.number()));
            main.raise_signal_pending();
        }
        Ok(threads)
    }

    fn area_of(&self, area: &Area, pid: Pid) -> Result<VmaDescriptor, &'static str> {
        // What came from a file, and is not shared, is there as a whole: it is memory like any other from now on.
        let backing = if area.shows == shows::ITS_OWN { VmaBacking::Anonymous } else { VmaBacking::Shared };
        let mut made = VmaDescriptor::new(
            VirtAddr::new(area.start), VirtAddr::new(area.end), VmaFlags::from_bits(area.flags as u32), PageFlags::from_bits(area.page_flags), backing,
        );
        made.file_offset = area.from;
        match area.shows {
            shows::ITS_OWN => {}
            shows::OBJECT => made.pages = Some(self.common.get(&area.what[0]).ok_or("la mémoire qu'il partage")?.clone()),
            _ => {
                let blob = blob_of(&area.what);
                size_of_file(&blob).ok_or("un fichier qu'il a en mémoire n'est plus là")?;
                made.file = Some(shown_again(blob, area.shows == shows::FILE_TO_WRITE, pid.0));
            }
        }
        Ok(made)
    }

    fn open_files(&mut self, pcb: &ProcessControlBlock, files: &[File]) -> Result<(), &'static str> {
        const WHY: &str = "ses fichiers ouverts";
        let owner = u64::from(pcb.pid.0);
        for file in files {
            let handle = if file.open == 0 {
                tty_handle()
            } else if let Some(&first) = self.files.get(&file.open) {
                // Those that share a place in the file share it again.
                OBJECT_TABLE.dup_for_another(first, owner).map_err(|_| WHY)?
            } else {
                let blob = blob_of(&file.blob);
                let size = size_of_file(&blob).ok_or("un de ses fichiers n'est plus là")?;
                let handle = OBJECT_TABLE.open(blob, file.flags as u32, size, owner).map_err(|_| WHY)?;
                let place = OBJECT_TABLE.set_cursor(handle, file.cursor);
                let is_as_before = place.and_then(|()| if file.is_folder != 0 { OBJECT_TABLE.set_folder(handle) } else { Ok(()) });
                if is_as_before.is_err() {
                    let _is_closed = OBJECT_TABLE.close(handle);
                    return Err(WHY);
                }
                self.files.insert(file.open, handle);
                handle
            };
            if !pcb.files.lock().install_at(file.number as i32, handle.into(), file.number_flags as u32) {
                let _was_open = u32::try_from(handle).is_ok_and(|handle| OBJECT_TABLE.close(handle));
                return Err(WHY);
            }
        }
        Ok(())
    }

    /// Takes away what there is of a program that could not be made.
    fn take_away(&mut self, pcb: &ProcessControlBlock) {
        let pid = pcb.pid;
        close_all_files(pid.0, &pcb.files);
        self.files.retain(|_, handle| OBJECT_TABLE.look_at(*handle).is_some());
        alarms::forget(pid.0, true);
        zero_trust::clear_process_restrictions(pid.0);
        let Ok(pcb) = PROCESS_REGISTRY.remove(pid) else { return };
        let memory = pcb.address_space_ptr() as usize;
        drop(pcb);
        KERNEL_AS_CLONER.leave_addr_space(memory, None);
        PID_ALLOCATOR.free(pid.0);
    }
}

fn size_of_file(blob: &BlobId) -> Option<u64> {
    if is_device(blob) {
        return Some(0);
    }
    if matches!(KernelFdKind::classify(*blob), KernelFdKind::Pipe(_) | KernelFdKind::UnixSocket(_)) {
        return byte_queue::exists(blob).then_some(0);
    }
    if crate::fs::exofs::syscall::blob_load::is_there(blob) != Ok(true) {
        return None;
    }
    crate::fs::exofs::cache::BLOB_CACHE.len(blob).map(|size| size as u64)
}

/// What a `fork` would copy from the parent.
fn tell(pcb: &ProcessControlBlock, program: &Program) -> Option<()> {
    let process = &program.process;
    let bytes = |words: &[u64]| -> Vec<u8> { words.iter().flat_map(|word| word.to_le_bytes()).collect() };
    pcb.set_name_bytes(&bytes(&process.name));
    pcb.set_image_id(bytes(&process.image).try_into().ok()?);
    pcb.set_pgroup_id(process.pgid as u32);
    pcb.set_session_id(process.sid as u32);
    pcb.flags.fetch_or(process.flags as u32, Ordering::Release);
    pcb.swap_umask(process.umask as u32);
    pcb.set_pdeathsig(process.pdeathsig as u32);
    pcb.brk_start.store(process.heap[0], Ordering::Release);
    pcb.brk_current.store(process.heap[1], Ordering::Release);
    pcb.signal_tcb_vaddr.store(process.signal_page, Ordering::Release);
    pcb.past_ns.store(process.past_ns, Ordering::Release);
    pcb.children_ns.store(process.children_ns, Ordering::Release);
    pcb.limits.set_all(&program.limits);
    let folder = unpack(&program.folder)?;
    *pcb.working_directory.lock() = (!folder.is_empty()).then(|| Arc::new(folder));
    let mut handlers = pcb.sig_handlers.lock();
    for told in &program.handlers {
        let kind = if told.kind == SigActionKind::User as u64 { SigActionKind::User } else { SigActionKind::Ignore };
        handlers.set(told.signal as u8, SigAction { kind, handler: told.handler, flags: told.flags as u32, mask: told.mask, restorer: told.restorer });
    }
    drop(handlers);
    if process.is_limited != 0 {
        crate::security::capability::files::take_back(pcb, &program.given);
    }
    pcb.set_state(ProcessState::Running);
    Some(())
}

fn make_thread(pcb: &ProcessControlBlock, told: &ThreadAsAWhole) -> Option<NonNull<ThreadControlBlock>> {
    let ThreadAsAWhole { thread: told, floating, signals } = told;
    let tid = Tid(told.tid as u32);
    if !TID_ALLOCATOR.take(tid.0) {
        return None;
    }
    let policy = SchedPolicy::from_posix(told.policy as u32)?;
    let mut thread = ProcessThread::new(tid, pcb.pid, pcb.cr3.load(Ordering::Acquire), policy, Priority(told.priority as u8))?;
    let [entry_point, initial_rsp, tls_base, entry_arg0, sigaltstack_base, sigaltstack_size] = told.addresses;
    thread.addresses = ThreadAddress { entry_point, initial_rsp, tls_base, entry_arg0, sigaltstack_base, sigaltstack_size };
    thread.tls_gs_base.store(told.fs_base, Ordering::Release);
    thread.clear_child_tid.store(told.clear_child_tid, Ordering::Release);
    *thread.new_file.lock() = blob_of(&told.new_file);
    thread.name.lock().as_chunks_mut().0.iter_mut().zip(told.name).for_each(|(part, word)| *part = word.to_le_bytes());
    let task = thread.tcb_mut();
    (task.fs_base, task.user_gs_base) = (told.fs_base, told.gs_base);
    task.signal_mask.store(told.signal_mask, Ordering::Release);
    // The first ones, and all the others or none of them: programs do not count that far.
    let others = if told.processors == u64::MAX { CpuSet::ALL } else { CpuSet::EMPTY };
    task.set_cpu_affinity_mask(others);
    task.cpu_affinity.store(told.processors, Ordering::Release);
    // SAFETY: the area of this new thread.
    unsafe { crate::scheduler::fpu::save_restore::take_words(task, floating) };
    // SAFETY: a new stack, that nobody uses yet.
    unsafe { prepare_stack(task, &told.registers) };
    // More than the queue can have were never there.
    signals.iter().for_each(|&words| _ = thread.sig_queue.enqueue(SigInfo::from_words(words)));
    if thread.sig_queue.pending() & !told.signal_mask != 0 {
        thread.raise_signal_pending();
    }
    let thread = Box::into_raw(thread);
    if pcb.main_thread_ptr().is_null() {
        pcb.set_main_thread_ptr(thread);
    } else if pcb.register_thread_ptr(thread) {
        // The process counts the main one from the start. It ends with its last thread, and not before.
        pcb.inc_threads();
    } else {
        // SAFETY: given to nobody.
        drop(unsafe { Box::from_raw(thread) });
        return None;
    }
    // SAFETY: it stays there as long as the process does.
    NonNull::new(unsafe { (*thread).tcb_ptr() })
}
