// kernel/src/scheduler/core/task.rs
//
// File: kernel/src/scheduler/core/task.rs
// Role: ThreadControlBlock — Canonical 256B Layout — GI-01 Step 9.
//
// DEPENDENCIES:
//   - No external dependencies (self-contained types)
//   - switch_asm.s uses offsets [8] kstack_ptr and [56] cr3_phys
//
// INVARIANTS:
//   - TCB = EXACTLY 256 bytes (#[repr(C, align(64))]) — verified compile-time
//   - kstack_ptr  at offset [8]   — HARDCODED in switch_asm.s
//   - cr3_phys    at offset [56]  — HARDCODED in switch_asm.s (KPTI)
//   - fpu_state_ptr at offset [232] — read by ExoPhoenix/Kernel B
//   - rq_next     at offset [240] — intrusive runqueue
//   - rq_prev     at offset [248] — intrusive runqueue
//
// SCHED_STATE (AtomicU64 at offset [24]) — compact encoding:
//   bits [7:0]  = TaskState value (u8)
//   bit  [8]    = signal_pending flag
//   bit  [9]    = KTHREAD flag
//   bit  [10]   = FPU_LOADED flag
//   bit  [11]   = NEED_RESCHED flag
//   bit  [12]   = EXITING
//   bit  [13]   = IDLE
//   bit  [14]   = IN_RECLAIM
//   bit  [15]   = QUEUED in a scheduler run queue
//   bits [31:16]= extended scheduler flags (reserved)
//   bits [63:32]= reserved; pid is direct field `pid` at offset [92]
//
// ISR SAFETY:
//   - sched_state: AtomicU64 — atomic access [ISR-SAFE]
//   - fpu_state_ptr, kstack_ptr, cr3_phys: u64 [THREAD-ONLY for write]
//   - rq_next/rq_prev: written under RunQueue spinlock [THREAD-ONLY]
//
// SOURCE OF TRUTH:
//   ExoOS_Architecture_v7.md §3.2, ExoOS_Kernel_Types_v10.md,
//   ExoOS_Corrections_01 CORR-01, GI-01_Types_TCB_SSR.md §7,
//   ExoPhoenix_Spec_v6.md §3 (offsets aligned to v7 — CORR-01)

use core::sync::atomic::{AtomicU64, Ordering};
// NOTE: AtomicBool/AtomicU32/AtomicU8 imports removed — replaced by
// encoding in sched_state (AtomicU64). See SCHED_*_BIT constants.

// ─── Auxiliary Types ────────────────────────────────────────────────────────

/// Thread identifier — system-wide unique (64 bits).
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
#[repr(transparent)]
pub struct ThreadId(pub u64);

/// Process identifier (32 bits, POSIX ABI compatible).
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
#[repr(transparent)]
pub struct ProcessId(pub u32);

/// Logical CPU identifier.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
#[repr(transparent)]
pub struct CpuId(pub u32);

/// Scheduling priority (0 = RT_MAX, 139 = NORMAL_MIN, 140 = IDLE).
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
#[repr(transparent)]
pub struct Priority(pub u8);

impl Priority {
    pub const RT_MAX: Self = Self(0);
    pub const RT_MIN: Self = Self(99);
    pub const NORMAL_MAX: Self = Self(100);
    pub const NORMAL_DEFAULT: Self = Self(120);
    pub const NORMAL_MIN: Self = Self(139);
    pub const IDLE: Self = Self(140);

    /// `nice` Linux-compatible (-20..+19) → priority 100..139.
    #[inline(always)]
    pub fn from_nice(nice: i8) -> Self {
        Self((120i16 + nice.clamp(-20, 19) as i16) as u8)
    }

    #[inline(always)]
    pub fn is_realtime(self) -> bool {
        self.0 <= 99
    }

    /// Converts priority back to Linux `nice` (-20..+19).
    #[inline(always)]
    pub const fn to_nice(self) -> i8 {
        if self.0 < 100 {
            -20
        } else if self.0 > 139 {
            19
        } else {
            (self.0 as i16 - 120) as i8
        }
    }

    /// Linux-compatible CFS weight (prio_to_weight[40]).
    #[inline(always)]
    pub fn cfs_weight(self) -> u32 {
        const W: [u32; 40] = [
            88761, 71755, 56483, 46273, 36291, 29154, 23254, 18705, 14949, 11916, 9548, 7620, 6100,
            4904, 3906, 3121, 2501, 1991, 1586, 1277, 1024, 820, 655, 526, 423, 335, 272, 215, 172,
            137, 110, 87, 70, 56, 45, 36, 29, 23, 18, 15,
        ];
        if self.0 < 100 {
            return 1024;
        }
        W[(self.0 as i32 - 120 + 20).clamp(0, 39) as usize]
    }
}

/// Scheduling policy.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
#[repr(u8)]
pub enum SchedPolicy {
    #[default]
    Normal = 0,
    Batch = 1,
    Fifo = 2,
    RoundRobin = 3,
    Deadline = 4,
    Idle = 5,
}

impl SchedPolicy {
    /// Converts POSIX `SCHED_*` constant (`0=OTHER, 1=FIFO, 2=RR, 3=BATCH, 5=IDLE, 6=DEADLINE`)
    /// into internal `SchedPolicy`.
    #[inline(always)]
    pub const fn from_posix(policy: u32) -> Option<Self> {
        match policy {
            0 => Some(Self::Normal),
            1 => Some(Self::Fifo),
            2 => Some(Self::RoundRobin),
            3 => Some(Self::Batch),
            5 => Some(Self::Idle),
            6 => Some(Self::Deadline),
            _ => None,
        }
    }

    /// Converts internal `SchedPolicy` to POSIX `SCHED_*` constant.
    #[inline(always)]
    pub const fn as_posix(self) -> u32 {
        match self {
            Self::Normal => 0,
            Self::Fifo => 1,
            Self::RoundRobin => 2,
            Self::Batch => 3,
            Self::Idle => 5,
            Self::Deadline => 6,
        }
    }
}

/// Thread state in state machine.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum TaskState {
    Runnable = 0,
    Running = 1,
    Sleeping = 2,
    Uninterruptible = 3,
    Stopped = 4,
    Zombie = 5,
    Dead = 6,
}

impl TaskState {
    /// Converts from u8 — `Dead` for any unknown value.
    #[inline(always)]
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Runnable,
            1 => Self::Running,
            2 => Self::Sleeping,
            3 => Self::Uninterruptible,
            4 => Self::Stopped,
            5 => Self::Zombie,
            _ => Self::Dead,
        }
    }
}

/// EDF parameters (preserved for compat; not embedded in canonical TCB).
#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct DeadlineParams {
    pub runtime_ns: u64,
    pub deadline_ns: u64,
    pub period_ns: u64,
}

/// CPU context (preserved for compat; not embedded in canonical TCB).
#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct CpuContext {
    pub gpr: [u64; 8],
    pub rip: u64,
    pub rsp_usr: u64,
    pub rflags: u64,
    pub cs_ss: u64,
    pub cr2: u64,
}

impl Default for CpuContext {
    #[inline]
    fn default() -> Self {
        Self {
            gpr: [0u64; 8],
            rip: 0,
            rsp_usr: 0,
            rflags: 0,
            cs_ss: 0,
            cr2: 0,
        }
    }
}

// ─── sched_state Constants ───────────────────────────────────────────────────
//
// sched_state (AtomicU64, offset [24]) — compact encoding:
//   bits  [7:0]  = TaskState value
//   bit   [8]    = signal_pending
//   bit   [9]    = KTHREAD
//   bit   [10]   = FPU_LOADED
//   bit   [11]   = NEED_RESCHED
//   bit   [12]   = EXITING
//   bits [31:13] = reserved
//   NOTE: pid is NOT encoded in sched_state — direct field `pid: ProcessId` at [92]

const SCHED_STATE_MASK: u64 = 0xFF;
/// Pending signal (bit 8).
pub const SCHED_SIGNAL_BIT: u64 = 1 << 8;
/// Kernel thread, never userspace (bit 9).
pub const SCHED_KTHREAD_BIT: u64 = 1 << 9;
/// FPU loaded into physical registers (bit 10).
pub const SCHED_FPU_LOADED_BIT: u64 = 1 << 10;
/// Preemption requested — TIF_NEED_RESCHED (bit 11).
pub const SCHED_NEED_RESCHED_BIT: u64 = 1 << 11;
/// Thread currently exiting (bit 12).
pub const SCHED_EXITING_BIT: u64 = 1 << 12;
/// Idle thread (bit 13).
pub const SCHED_IDLE_BIT: u64 = 1 << 13;
/// Thread in memory reclaim — FPU allocation forbidden (bit 14).
pub const SCHED_IN_RECLAIM_BIT: u64 = 1 << 14;
/// Thread present in scheduler run queue (bit 15).
pub const SCHED_QUEUED_BIT: u64 = 1 << 15;
/// Thread of a server: what it wakes waits until it has finished (bit 16).
pub const SCHED_SERVER_BIT: u64 = 1 << 16;

/// Compat flags for legacy code using `task_flags::*`.
/// These constants are NOT used by the canonical TCB (sched_state encoding).
pub mod task_flags {
    pub const KTHREAD: u32 = 1 << 0;
    pub const FPU_LOADED: u32 = 1 << 1;
    pub const EXITING: u32 = 1 << 2;
    pub const WAKEUP_SPURIOUS: u32 = 1 << 3;
    pub const NEED_RESCHED: u32 = 1 << 4;
    pub const IN_RECLAIM: u32 = 1 << 5;
    pub const MIGRATED: u32 = 1 << 6;
    pub const PTRACE: u32 = 1 << 7;
    pub const IN_WAIT_QUEUE: u32 = 1 << 8;
    pub const IS_IDLE: u32 = 1 << 9;
}

// ─── ThreadControlBlock ──────────────────────────────────────────────────────
//
// Layout exact 256 bytes, align(64).
//
// Cache-line 1 [0..64]   — hot path pick_next_task()
//   [0]  tid:          u64        thread identifier
//   [8]  kstack_ptr:   u64        RSP kernel  <- switch_asm.s HARDCODED OFFSET
//   [16] priority:     u8
//   [17] policy:       u8
//   [18] _pad0:        [u8; 6]
//   [24] sched_state:  AtomicU64  flags|signal|state (direct PID at [92])
//   [32] vruntime:     AtomicU64  CFS vruntime (ns)
//   [40] deadline_abs: u64        absolute EDF deadline (ns since boot)
//   [48] cpu_affinity: AtomicU64  CPU affinity bitmask
//   [56] cr3_phys:     u64        address space CR3  <- switch_asm.s HARDCODED OFFSET
//
// Cache-line 2 [64..128]  — warm (context switch)
//   [64]  cpu_id:      AtomicU64  current CPU
//   [72]  fs_base:     u64        FS base (TLS)
//   [80]  user_gs_base:u64        userspace GS base
//   [88]  pkrs:        u32        PKRS
//   [92]  pid:         ProcessId  direct PID (compat process/signal)
//   [96]  signal_mask: AtomicU64  blocked signals bitmask
//   [104] dl_runtime:  u64        EDF budget (ns/period)
//   [112] dl_period:   u64        EDF period (ns)
//   [120] _pad2:       [u8; 8]
//
// Cache-lines 3-4 [128..256] — cold
//   [128] run_time_acc:  u64
//   [136] switch_count:  u64
//   [144] _cold_reserve: [u8; 88]  (144+88=232)
//     ExoShield v1.0 extensions within _cold_reserve:
//       [144] shadow_stack_token : u64   (PKS domain TcbHot)
//       [152] cet_flags          : u8    (bit 0=CET_EN, bit 1=IBT, bit 2=TOKEN_VALID)
//       [153] threat_score_u8    : u8    (0..=100)
//       [160] pt_buffer_phys     : u64   (Phase 4, future LBR/PT)
//       [168] creation_tsc       : u64   (PID reuse prevention / audit)
//       [176] kstack_top         : u64   (stable kernel stack top)
//       [184] kpti_user_cr3      : u64   (per-thread user shadow PML4)
//       [192] pl0_ssp            : u64   (CET Shadow Stack Pointer)
//       [200] affinity_hi[0]     : u64   (CPUs 64..127)
//       [208] affinity_hi[1]     : u64   (CPUs 128..191)
//       [216] affinity_hi[2]     : u64   (CPUs 192..255)
//       [224] sleep_timer        : u64   (place of its timer, timer/hrtimer.rs)
//   [232] fpu_state_ptr: u64       <- ExoPhoenix HARDCODED OFFSET
//   [240] rq_next:       u64       intrusive RunQueue
//   [248] rq_prev:       u64       intrusive RunQueue

#[repr(C, align(64))]
pub struct ThreadControlBlock {
    // ═══ Cache-line 1 [0..64] ═══════════════════════════════════════════════
    pub tid: u64,                // [0]
    pub kstack_ptr: u64,         // [8]   switch_asm.s HARDCODED
    pub priority: Priority,      // [16]
    pub policy: SchedPolicy,     // [17]
    _pad0: [u8; 6],              // [18]
    pub sched_state: AtomicU64,  // [24]
    pub vruntime: AtomicU64,     // [32]
    pub deadline_abs: AtomicU64, // [40]  absolute EDF deadline (ns since boot)
    pub cpu_affinity: AtomicU64, // [48]
    pub cr3_phys: u64,           // [56]  switch_asm.s HARDCODED
    // ═══ Cache-line 2 [64..128] ══════════════════════════════════════════════
    pub cpu_id: AtomicU64,      // [64]
    pub fs_base: u64,           // [72]
    pub user_gs_base: u64,      // [80]
    pub pkrs: u32,              // [88]
    pub pid: ProcessId,         // [92]  direct field (compat)
    pub signal_mask: AtomicU64, // [96]
    pub dl_runtime: u64,        // [104]
    pub dl_period: u64,         // [112]
    pub dl_remaining: AtomicU64,// [120] remaining EDF runtime budget (ns)
    // ═══ Cache-lines 3-4 [128..256] ══════════════════════════════════════════
    pub run_time_acc: u64,              // [128]
    pub switch_count: u64,              // [136]
    pub(crate) _cold_reserve: [u8; 88], // [144]  (144+88=232)
    pub fpu_state_ptr: u64,             // [232]  ExoPhoenix HARDCODED
    pub rq_next: u64,                   // [240]  intrusive runqueue
    pub rq_prev: u64,                   // [248]  intrusive runqueue
} // total = 256B ✓

// ─── Static layout assertions ──────────────────────────────────────────────
use core::mem::{offset_of, size_of};

const _: () = assert!(
    size_of::<ThreadControlBlock>() == 256,
    "TCB: taille doit être exactement 256 bytes"
);
const _: () = assert!(
    core::mem::align_of::<ThreadControlBlock>() == 64,
    "TCB: alignement doit être 64 bytes"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, kstack_ptr) == 8,
    "TCB: kstack_ptr doit être à l'offset 8 (switch_asm.s)"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, sched_state) == 24,
    "TCB: sched_state doit être à l'offset 24"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, cr3_phys) == 56,
    "TCB: cr3_phys doit être à l'offset 56 (switch_asm.s)"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, pid) == 92,
    "TCB: pid doit être à l'offset 92 (process/signal compat)"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, fpu_state_ptr) == 232,
    "TCB: fpu_state_ptr doit être à l'offset 232 (ExoPhoenix)"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, rq_next) == 240,
    "TCB: rq_next doit être à l'offset 240"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, rq_prev) == 248,
    "TCB: rq_prev doit être à l'offset 248"
);

// ─── ExoShield v1.0 layout assertions — _cold_reserve extensions ─────────
//
// ExoShield fields in _cold_reserve use offsets relative to the
// start of the _cold_reserve field (TCB offset 144). Access occurs via
// unsafe helpers tcb_write_cold_u64 / tcb_read_cold_u64 in exocage.rs.
//
// These assertions guarantee that:
// 1. _cold_reserve starts at offset 144
// 2. shadow_stack_token subfield (_cold_reserve[0..7]) = TCB offset 144
// 3. cet_flags subfield          (_cold_reserve[8])    = TCB offset 152
// 4. threat_score_u8 subfield    (_cold_reserve[9])    = TCB offset 153
// 4b. held_locks subfield        (_cold_reserve[12..15])= TCB offset 156 (sync/held.rs)
// 5. pt_buffer_phys subfield     (_cold_reserve[16..23])= TCB offset 160
// 6. Hardcoded TCB offsets remain unchanged

const _: () = assert!(
    offset_of!(ThreadControlBlock, _cold_reserve) == 144,
    "TCB: _cold_reserve doit commencer à l'offset 144 (ExoShield shadow_stack_token)"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, _cold_reserve) == 144,
    "TCB ExoShield: shadow_stack_token doit être à l'offset absolu 144"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, _cold_reserve) + 8 == 152,
    "TCB ExoShield: cet_flags doit être à l'offset absolu 152"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, _cold_reserve) + 9 == 153,
    "TCB ExoShield: threat_score_u8 doit être à l'offset absolu 153"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, _cold_reserve) + 16 == 160,
    "TCB ExoShield: pt_buffer_phys doit être à l'offset absolu 160"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, _cold_reserve) + 24 == 168,
    "TCB audit: creation_tsc doit être à l'offset absolu 168"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, _cold_reserve) + 32 == 176,
    "TCB scheduler: kstack_top doit être à l'offset absolu 176"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, _cold_reserve) + 32 + 8 <= 232,
    "TCB scheduler: kstack_top doit rester avant fpu_state_ptr (232)"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, _cold_reserve) + 40 + 8 <= 232,
    "TCB KPTI: kpti_user_cr3 doit tenir dans _cold_reserve avant fpu_state_ptr (232)"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, _cold_reserve) + 56 == 200,
    "TCB scheduler: affinity_hi[0] doit être à l'offset absolu 200"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, _cold_reserve) + 64 == 208,
    "TCB scheduler: affinity_hi[1] doit être à l'offset absolu 208"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, _cold_reserve) + 72 == 216,
    "TCB scheduler: affinity_hi[2] doit être à l'offset absolu 216"
);
const _: () = assert!(
    offset_of!(ThreadControlBlock, _cold_reserve) + 88 == 232,
    "TCB ExoShield: _cold_reserve se termine à l'offset 232 (fpu_state_ptr)"
);
const _: () = assert!(
    size_of::<ThreadControlBlock>() == 256,
    "TCB: taille doit rester 256 bytes (ExoShield extensions ne dépassent pas)"
);

// FIX-CET-01: pl0_ssp utilise _cold_reserve[48..56] = offset absolu 192..200 < 232.
const _: () = assert!(
    offset_of!(ThreadControlBlock, _cold_reserve) + 48 + 8 <= 232,
    "FIX-CET-01: pl0_ssp doit tenir dans _cold_reserve avant fpu_state_ptr (232)"
);

// ─── impl ThreadControlBlock ─────────────────────────────────────────────────

impl ThreadControlBlock {
    const KSTACK_TOP_COLD_OFFSET: usize = 32;
    const KPTI_USER_CR3_COLD_OFFSET: usize = 40;

    /// Creates a new user TCB.
    pub fn new(
        tid: ThreadId,
        pid: ProcessId,
        policy: SchedPolicy,
        prio: Priority,
        cr3_phys: u64,
        kernel_stack_top: u64,
    ) -> Self {
        let mut cold_reserve = [0u8; 88];
        let creation_tsc = crate::arch::x86_64::cpu::tsc::read_tsc();
        cold_reserve[24..32].copy_from_slice(&creation_tsc.to_le_bytes());
        cold_reserve[Self::KSTACK_TOP_COLD_OFFSET..Self::KSTACK_TOP_COLD_OFFSET + 8]
            .copy_from_slice(&kernel_stack_top.to_le_bytes());
        cold_reserve[56..64].copy_from_slice(&u64::MAX.to_le_bytes());
        cold_reserve[64..72].copy_from_slice(&u64::MAX.to_le_bytes());
        cold_reserve[72..80].copy_from_slice(&u64::MAX.to_le_bytes());
        Self {
            tid: tid.0,
            kstack_ptr: kernel_stack_top,
            priority: prio,
            policy,
            _pad0: [0u8; 6],
            sched_state: AtomicU64::new(TaskState::Runnable as u64),
            vruntime: AtomicU64::new(0),
            deadline_abs: AtomicU64::new(0),
            cpu_affinity: AtomicU64::new(!0u64),
            cr3_phys,
            cpu_id: AtomicU64::new(0),
            fs_base: 0,
            user_gs_base: 0,
            pkrs: 0,
            pid,
            signal_mask: AtomicU64::new(0),
            dl_runtime: 0,
            dl_period: 0,
            dl_remaining: AtomicU64::new(0),
            run_time_acc: 0,
            switch_count: 0,
            _cold_reserve: cold_reserve,
            fpu_state_ptr: 0,
            rq_next: 0,
            rq_prev: 0,
        }
    }

    /// Kernel thread (pid=0, KTHREAD flag in sched_state).
    pub fn new_kthread(tid: ThreadId, cr3_phys: u64, kernel_stack_top: u64) -> Self {
        let tcb = Self::new(
            tid,
            ProcessId(0),
            SchedPolicy::Normal,
            Priority::NORMAL_DEFAULT,
            cr3_phys,
            kernel_stack_top,
        );
        tcb.sched_state
            .fetch_or(SCHED_KTHREAD_BIT, Ordering::Relaxed);
        tcb
    }

    // ─── sched_state Accessors ────────────────────────────────────────────────

    /// Reads current thread state.
    #[inline(always)]
    pub fn task_state(&self) -> TaskState {
        TaskState::from_u8((self.sched_state.load(Ordering::Acquire) & SCHED_STATE_MASK) as u8)
    }

    /// Backward-compat alias.
    #[inline(always)]
    pub fn state(&self) -> TaskState {
        self.task_state()
    }

    /// Sets thread state (Release).
    #[inline(always)]
    pub fn set_task_state(&self, s: TaskState) {
        loop {
            let cur = self.sched_state.load(Ordering::Relaxed);
            let new = (cur & !SCHED_STATE_MASK) | (s as u64);
            if self
                .sched_state
                .compare_exchange(cur, new, Ordering::Release, Ordering::Relaxed)
                .is_ok()
            {
                break;
            }
        }
    }

    /// Backward-compat alias.
    #[inline(always)]
    pub fn set_state(&self, s: TaskState) {
        self.set_task_state(s);
    }

    /// CAS transition — returns `true` on success.
    #[inline(always)]
    pub fn try_transition(&self, from: TaskState, to: TaskState) -> bool {
        loop {
            let cur = self.sched_state.load(Ordering::Acquire);
            if (cur & SCHED_STATE_MASK) as u8 != from as u8 {
                return false;
            }
            let next = (cur & !SCHED_STATE_MASK) | (to as u64);
            match self
                .sched_state
                .compare_exchange(cur, next, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(_) => continue,
            }
        }
    }

    /// Forced transition — used when caller knows expected state.
    ///
    /// In debug, the `from -> to` invariant is verified via CAS. In release, the
    /// transition proceeds while preserving `sched_state` flags.
    #[inline(always)]
    pub fn force_transition(&self, from: TaskState, to: TaskState) {
        debug_assert!(
            self.try_transition(from, to),
            "force_transition: état attendu {:?}, trouvé {:?}",
            from,
            self.task_state()
        );
        #[cfg(not(debug_assertions))]
        {
            let _ = from;
            let old = self.sched_state.load(Ordering::Acquire);
            let new = (old & !SCHED_STATE_MASK) | to as u64;
            self.sched_state.store(new, Ordering::Release);
        }
    }

    /// Reads thread PID (direct field).
    #[inline(always)]
    pub fn pid_val(&self) -> ProcessId {
        self.pid
    }

    /// Backward-compat alias for callers using method syntax.
    #[inline(always)]
    pub fn get_pid(&self) -> ProcessId {
        self.pid
    }

    /// True if a signal is pending.
    #[inline(always)]
    pub fn has_signal_pending(&self) -> bool {
        self.sched_state.load(Ordering::Relaxed) & SCHED_SIGNAL_BIT != 0
    }

    /// Backward-compat alias.
    #[inline(always)]
    pub fn signal_pending(&self) -> bool {
        self.has_signal_pending()
    }

    /// Sets signal_pending (called ONLY from process/signal/).
    #[inline(always)]
    pub fn set_signal_pending(&self) {
        self.sched_state
            .fetch_or(SCHED_SIGNAL_BIT, Ordering::Release);
    }

    /// Clears signal_pending after delivery.
    #[inline(always)]
    pub fn clear_signal_pending(&self) {
        self.sched_state
            .fetch_and(!SCHED_SIGNAL_BIT, Ordering::Release);
    }

    // ─── Flags ────────────────────────────────────────────────────────────────

    #[inline(always)]
    pub fn is_kthread(&self) -> bool {
        self.sched_state.load(Ordering::Relaxed) & SCHED_KTHREAD_BIT != 0
    }
    #[inline(always)]
    pub fn fpu_loaded(&self) -> bool {
        self.sched_state.load(Ordering::Relaxed) & SCHED_FPU_LOADED_BIT != 0
    }
    #[inline(always)]
    pub fn need_resched(&self) -> bool {
        self.sched_state.load(Ordering::Relaxed) & SCHED_NEED_RESCHED_BIT != 0
    }
    #[inline(always)]
    pub fn is_server(&self) -> bool {
        self.sched_state.load(Ordering::Relaxed) & SCHED_SERVER_BIT != 0
    }
    pub fn set_server(&self) {
        self.sched_state.fetch_or(SCHED_SERVER_BIT, Ordering::Relaxed);
    }
    #[inline(always)]
    pub fn is_exiting(&self) -> bool {
        self.sched_state.load(Ordering::Relaxed) & SCHED_EXITING_BIT != 0
    }

    #[inline(always)]
    pub fn mark_exiting(&self) {
        self.sched_state.fetch_or(
            SCHED_EXITING_BIT | SCHED_NEED_RESCHED_BIT,
            Ordering::Release,
        );
    }

    #[inline(always)]
    pub fn is_idle(&self) -> bool {
        self.sched_state.load(Ordering::Relaxed) & SCHED_IDLE_BIT != 0
    }

    /// True if TCB is currently present in a run queue.
    #[inline(always)]
    pub fn is_queued(&self) -> bool {
        self.sched_state.load(Ordering::Acquire) & SCHED_QUEUED_BIT != 0
    }

    /// Atomically marks TCB as queued.
    ///
    /// Returns false if bit was already set. This bit is the global invariant
    /// against double-enqueue: without it, a concurrent timer/IPC wakeup may leave
    /// a runqueue entry pointing to an already executing thread, causing the
    /// scheduler to reload a stack lacking a `context_switch` frame.
    #[inline(always)]
    pub fn try_mark_queued(&self) -> bool {
        loop {
            let cur = self.sched_state.load(Ordering::Acquire);
            if cur & SCHED_QUEUED_BIT != 0 {
                return false;
            }
            let next = cur | SCHED_QUEUED_BIT;
            match self
                .sched_state
                .compare_exchange(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(_) => continue,
            }
        }
    }

    /// Clears runqueue bit after dequeue or explicit removal.
    #[inline(always)]
    pub fn clear_queued(&self) {
        self.sched_state
            .fetch_and(!SCHED_QUEUED_BIT, Ordering::AcqRel);
    }

    #[inline(always)]
    pub fn set_fpu_loaded(&self, loaded: bool) {
        if loaded {
            self.sched_state
                .fetch_or(SCHED_FPU_LOADED_BIT, Ordering::Relaxed);
        } else {
            self.sched_state
                .fetch_and(!SCHED_FPU_LOADED_BIT, Ordering::Relaxed);
        }
    }

    /// Requests preemption (thread-safe from any CPU).
    #[inline(always)]
    pub fn request_preemption(&self) {
        self.sched_state
            .fetch_or(SCHED_NEED_RESCHED_BIT, Ordering::Release);
    }

    // ── FIX-CET-01: Per-thread CET Shadow Stack Pointer ──────────────────────
    //
    // Uses _cold_reserve[48..56] (absolute TCB offset = 144 + 48 = 192).
    // Non-overlapping with documented ExoShield fields (0..48).
    // Initial value = 0 (CET not enabled for this thread).

    /// Reads MSR_IA32_PL0_SSP saved in this TCB.
    #[inline(always)]
    pub fn pl0_ssp(&self) -> u64 {
        // SAFETY: _cold_reserve is [u8; 88], offset 48..56 < 88.
        unsafe { core::ptr::read_unaligned(self._cold_reserve.as_ptr().add(48) as *const u64) }
    }

    /// Saves MSR_IA32_PL0_SSP in this TCB (_cold_reserve[48..56]).
    #[inline(always)]
    pub fn set_pl0_ssp(&mut self, ssp: u64) {
        // SAFETY: offset 48..56 in _cold_reserve[88], non-overlapping ExoShield (0..48).
        unsafe {
            core::ptr::write_unaligned(self._cold_reserve.as_mut_ptr().add(48) as *mut u64, ssp)
        }
    }

    /// Stable kernel stack top of thread (`_cold_reserve[32..40]`).
    #[inline(always)]
    pub fn kstack_top(&self) -> u64 {
        unsafe {
            core::ptr::read_unaligned(
                self._cold_reserve
                    .as_ptr()
                    .add(Self::KSTACK_TOP_COLD_OFFSET) as *const u64,
            )
        }
    }

    /// Initializes/refreshes stable kernel stack top.
    #[inline(always)]
    pub fn init_kstack_top(&mut self, kernel_stack_top: u64) {
        unsafe {
            core::ptr::write_unaligned(
                self._cold_reserve
                    .as_mut_ptr()
                    .add(Self::KSTACK_TOP_COLD_OFFSET) as *mut u64,
                kernel_stack_top,
            )
        }
    }

    /// Cached KPTI user CR3 for this thread's address space.
    #[inline(always)]
    pub fn kpti_user_cr3(&self) -> u64 {
        unsafe {
            core::ptr::read_unaligned(
                self._cold_reserve
                    .as_ptr()
                    .add(Self::KPTI_USER_CR3_COLD_OFFSET) as *const u64,
            )
        }
    }

    /// Remembers KPTI user CR3 built for this thread.
    #[inline(always)]
    pub fn set_kpti_user_cr3(&mut self, cr3: u64) {
        unsafe {
            core::ptr::write_unaligned(
                self._cold_reserve
                    .as_mut_ptr()
                    .add(Self::KPTI_USER_CR3_COLD_OFFSET) as *mut u64,
                cr3,
            )
        }
    }

    /// Thread creation TSC, stored in `_cold_reserve[24..32]`.
    #[inline(always)]
    pub fn creation_tsc(&self) -> u64 {
        unsafe { core::ptr::read_unaligned(self._cold_reserve.as_ptr().add(24) as *const u64) }
    }

    /// Updates thread creation TSC.
    #[inline(always)]
    pub fn set_creation_tsc(&mut self, creation_tsc: u64) {
        unsafe {
            core::ptr::write_unaligned(
                self._cold_reserve.as_mut_ptr().add(24) as *mut u64,
                creation_tsc,
            )
        }
    }

    /// Place of the timer of this thread, 0 if none: owned by `timer/hrtimer.rs`
    /// (`_cold_reserve[80..88]`, offset 224).
    #[inline(always)]
    pub fn sleep_timer(&self) -> &AtomicU64 {
        // SAFETY: 8 bytes of the reserve that nothing else uses, aligned (224 = 28 * 8).
        unsafe { &*self._cold_reserve.as_ptr().add(80).cast::<AtomicU64>() }
    }

    /// Reads and clears NEED_RESCHED atomically.
    #[inline(always)]
    pub fn take_need_resched(&self) -> bool {
        self.sched_state
            .fetch_and(!SCHED_NEED_RESCHED_BIT, Ordering::AcqRel)
            & SCHED_NEED_RESCHED_BIT
            != 0
    }

    // ─── Scheduling ───────────────────────────────────────────────────────────

    #[inline(always)]
    pub fn current_cpu(&self) -> CpuId {
        CpuId(self.cpu_id.load(Ordering::Acquire) as u32)
    }

    #[inline(always)]
    pub fn assign_cpu(&self, cpu: CpuId) {
        self.cpu_id.store(cpu.0 as u64, Ordering::Release);
    }

    /// True if thread is allowed to run on given CPU.
    #[inline(always)]
    pub fn allowed_on(&self, cpu: CpuId) -> bool {
        self.cpu_affinity_mask().contains(cpu)
    }

    #[inline(always)]
    fn affinity_ext_word(&self, word_index: usize) -> Option<&AtomicU64> {
        let offset = match word_index {
            1 => 56,
            2 => 64,
            3 => 72,
            _ => return None,
        };
        // SAFETY: these 8-aligned offsets of `_cold_reserve` are reserved for
        // the three additional CPU affinity words of the scheduler.
        Some(unsafe { &*(self._cold_reserve.as_ptr().add(offset) as *const AtomicU64) })
    }

    #[inline(always)]
    fn affinity_ext_load(&self, word_index: usize) -> u64 {
        match self.affinity_ext_word(word_index) {
            Some(word) => word.load(Ordering::Acquire),
            None => 0,
        }
    }

    #[inline(always)]
    pub fn cpu_affinity_mask(&self) -> crate::scheduler::smp::affinity::CpuSet {
        crate::scheduler::smp::affinity::CpuSet::new([
            self.cpu_affinity.load(Ordering::Acquire),
            self.affinity_ext_load(1),
            self.affinity_ext_load(2),
            self.affinity_ext_load(3),
        ])
    }

    #[inline(always)]
    pub fn set_cpu_affinity_mask(&self, mask: crate::scheduler::smp::affinity::CpuSet) {
        self.cpu_affinity.store(mask.bits[0], Ordering::Release);
        if let Some(word) = self.affinity_ext_word(1) {
            word.store(mask.bits[1], Ordering::Release);
        }
        if let Some(word) = self.affinity_ext_word(2) {
            word.store(mask.bits[2], Ordering::Release);
        }
        if let Some(word) = self.affinity_ext_word(3) {
            word.store(mask.bits[3], Ordering::Release);
        }
    }

    #[inline(always)]
    pub fn set_cpu_affinity_single(&self, cpu: CpuId) {
        self.set_cpu_affinity_mask(crate::scheduler::smp::affinity::CpuSet::single(cpu));
    }

    /// Advances CFS vruntime (delta_ns, weight = priority.cfs_weight()).
    #[inline(always)]
    pub fn advance_vruntime(&self, delta_ns: u64, weight: u32) {
        const NICE_0_LOAD: u64 = 1024;
        let weighted = if weight == 0 {
            delta_ns
        } else {
            delta_ns.saturating_mul(NICE_0_LOAD) / weight as u64
        };
        self.vruntime.fetch_add(weighted, Ordering::Release);
    }
}

// SAFETY: mutable fields managed atomically; kstack_ptr/cr3_phys/fpu_state_ptr
// modified only by owning CPU (scheduler invariants).
unsafe impl Send for ThreadControlBlock {}
unsafe impl Sync for ThreadControlBlock {}

#[cfg(test)]
pub(crate) fn test_thread() -> ThreadControlBlock {
    ThreadControlBlock::new(ThreadId(1), ProcessId(1), SchedPolicy::Normal, Priority::NORMAL_DEFAULT, 0, 0x8000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_tcb() -> ThreadControlBlock {
        ThreadControlBlock::new(
            ThreadId(1),
            ProcessId(1),
            SchedPolicy::Normal,
            Priority::NORMAL_DEFAULT,
            0,
            0x8000,
        )
    }

    #[test]
    fn force_transition_checks_from_and_preserves_sched_flags() {
        let task = test_tcb();
        task.set_signal_pending();

        task.force_transition(TaskState::Runnable, TaskState::Running);

        assert_eq!(task.task_state(), TaskState::Running);
        assert!(task.has_signal_pending());
    }

    #[test]
    fn try_transition_rejects_unexpected_state() {
        let task = test_tcb();

        assert!(!task.try_transition(TaskState::Sleeping, TaskState::Running));
        assert_eq!(task.task_state(), TaskState::Runnable);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Per-thread statistics — separate from TCB.
// ─────────────────────────────────────────────────────────────────────────────

/// Per-thread performance counters — allocated separately from TCB (TCB = 256B).
#[repr(C, align(64))]
pub struct TaskStats {
    /// Voluntary context switches (sleep, yield, mutex wait...).
    pub voluntary_switches: AtomicU64,
    /// Involuntary context switches (timer + IPI preemptions).
    pub involuntary_switches: AtomicU64,
    /// Total time in Running (ns).
    pub run_time_ns: AtomicU64,
    /// Total blocked time (sleep + uninterruptible, ns).
    pub blocked_time_ns: AtomicU64,
    /// Inter-CPU migrations.
    pub migrations: AtomicU64,
    /// User page faults.
    pub page_faults: AtomicU64,
    /// Last CPU start timestamp (monotonic ns).
    pub last_start_ns: AtomicU64,
    /// Priority inversions detected by kernel mutex.
    pub priority_inversions: AtomicU64,
}

impl Default for TaskStats {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskStats {
    pub const fn new() -> Self {
        Self {
            voluntary_switches: AtomicU64::new(0),
            involuntary_switches: AtomicU64::new(0),
            run_time_ns: AtomicU64::new(0),
            blocked_time_ns: AtomicU64::new(0),
            migrations: AtomicU64::new(0),
            page_faults: AtomicU64::new(0),
            last_start_ns: AtomicU64::new(0),
            priority_inversions: AtomicU64::new(0),
        }
    }

    #[inline(always)]
    pub fn record_run_start(&self, now_ns: u64) {
        self.last_start_ns.store(now_ns, Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn record_run_end(&self, now_ns: u64) {
        let start = self.last_start_ns.load(Ordering::Relaxed);
        if now_ns > start {
            self.run_time_ns
                .fetch_add(now_ns - start, Ordering::Relaxed);
        }
    }

    #[inline(always)]
    pub fn record_switch(&self, voluntary: bool) {
        if voluntary {
            self.voluntary_switches.fetch_add(1, Ordering::Relaxed);
        } else {
            self.involuntary_switches.fetch_add(1, Ordering::Relaxed);
        }
    }
}
