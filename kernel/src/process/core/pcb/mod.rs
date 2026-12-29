//! # process/core/pcb/mod.rs — ProcessControlBlock (Exo-OS Layer 1.5)
//!
//! Module wiring + `ProcessControlBlock` struct definition.
//! Method implementations reside in `pcb_impl.rs`.

pub mod file_table;
pub mod limits;
mod pcb_impl;
pub mod types;

pub use file_table::{close_all_files, FileDescriptor, OpenFileTable};
pub use types::{ROOT_IS_A_USER,
    Groups,
    process_flags, Credentials, ProcessState, DEFAULT_UMASK, PROCESS_NAME_LEN,
};

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicPtr, AtomicU8, AtomicU32, AtomicU64, AtomicUsize};

use crate::process::core::pid::Pid;
use crate::process::signal::default::SigHandlerTable;
use crate::scheduler::core::task::ThreadId;
use crate::scheduler::sync::spinlock::SpinLock;
use crate::security::capability::table::{CapTable, TOKENS_OF_A_PROCESS};

/// Process Control Block — central per-process structure.
///
/// Shared between all threads of the process.
/// Protected by its own spinlock for non-atomic mutable fields.
pub struct ProcessControlBlock {
    // ── Identity ──────────────────────────────────────────────────────────────
    pub pid: Pid,
    /// Never given twice, unlike `pid`.
    pub unique_id: u64,
    pub name: SpinLock<[u8; PROCESS_NAME_LEN]>,
    /// BLAKE3 of the executable loaded by the last `execve` (inherited by `fork`).
    /// All zero before the first `execve`. Network policy subject.
    pub image_id: SpinLock<[u8; 32]>,
    pub ppid: AtomicU32,
    pub sid: AtomicU32,
    pub pgid: AtomicU32,

    // ── State ─────────────────────────────────────────────────────────────────
    pub state: AtomicU32, // ProcessState as u32
    pub flags: AtomicU32,
    pub exit_code: AtomicU32,
    /// What `wait` has not told yet to the parent: the signal that has stopped it, or `CONTINUED`. 0: nothing.
    pub stop_news: AtomicU32,
    pub umask: AtomicU32,
    /// Absolute path of the working directory. `None`: the root.
    pub working_directory: SpinLock<Option<Arc<Vec<u8>>>>,
    /// FIX-25: PR_SET_PDEATHSIG signal number (cleared on fork).
    pub pdeathsig: AtomicU32,

    // ── Threads ───────────────────────────────────────────────────────────────
    pub thread_count: AtomicU32,
    pub max_threads: AtomicU32,
    pub main_thread: ThreadId,
    pub threads: SpinLock<Vec<*mut crate::process::core::tcb::ProcessThread>>,

    // ── Resources ─────────────────────────────────────────────────────────────
    pub creds: SpinLock<Credentials>,
    pub euid_atomic: AtomicU32,
    pub files: Arc<SpinLock<OpenFileTable>>,
    /// `setrlimit`.
    pub limits: limits::Limits,

    // ── Virtual memory ────────────────────────────────────────────────────────
    pub address_space: AtomicUsize, // *mut opaque
    pub as_lock: SpinLock<()>,
    pub cr3: AtomicU64,
    pub brk_current: AtomicU64,
    pub brk_start: AtomicU64,

    // ── Time on the processors ────────────────────────────────────────────────
    /// That of the threads that have ended.
    pub past_ns: AtomicU64,
    /// That of the children that it has waited for, with theirs.
    pub children_ns: AtomicU64,

    // ── Signals ───────────────────────────────────────────────────────────────
    pub sig_handlers: SpinLock<SigHandlerTable>,
    pub signal_tcb_vaddr: AtomicU64,
    pub main_thread_rawptr: AtomicPtr<crate::process::core::tcb::ProcessThread>,

    // ── Service ──────────────────────────────────────────────────────────
    /// What the next program of this process will be, as announced by `init` (a `ServiceClass`).
    pub next_service: AtomicU8,

    // ── Capabilities (FIX-P2-A03) ─────────────────────────────────────────
    pub cap_table: Box<CapTable<TOKENS_OF_A_PROCESS>>,

    /// What it does is counted there, with all that the same command has started. A server has none.
    pub story: spin::Once<Arc<crate::security::activity::Story>>,
    /// The files of people that it was given. `None`: all those of its user.
    pub given_files: SpinLock<Option<Arc<crate::security::capability::files::Files>>>,
    /// The program that it is becoming (`execve`).
    pub next_program: SpinLock<Option<Box<crate::process::lifecycle::next_program::NextProgram>>>,
}

// SAFETY: ProcessControlBlock is shared among threads of the same process.
// All mutable fields are either atomic or protected by SpinLock.
unsafe impl Send for ProcessControlBlock {}
unsafe impl Sync for ProcessControlBlock {}
