//! # Process Profiler — Behavioral process profiling
//!
//! Tracks each process's behavior by PID (max 32 profiles):
//! - System call frequency (256 entries)
//! - Memory access patterns
//! - Network activity
//! - IPC call graph
//!
//! ## Rules
//! - NS-01: core::sync::atomic + spin only, no heap
//! - Zero stubs, zero TODOs, zero placeholders

use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

// ── Constants ────────────────────────────────────────────────────────────────

/// Maximum number of process profiles.
pub const MAX_PROFILES: usize = 32;

/// Number of entries in the syscall frequency table (covers Linux 0..=299 + Exo-OS native 300..=599).
pub const SYSCALL_FREQ_SIZE: usize = 600;

/// Maximum number of tracked memory regions per profile.
pub const MAX_MEMORY_REGIONS: usize = 8;

/// Maximum number of tracked network connections per profile.
pub const MAX_NETWORK_ENTRIES: usize = 8;

/// Maximum number of nodes in the IPC graph.
pub const MAX_IPC_NODES: usize = 16;

/// Maximum number of edges in the IPC graph.
pub const MAX_IPC_EDGES: usize = 32;

// ── Syscall types ────────────────────────────────────────────────────────────

/// System call category.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum SyscallCategory {
    File = 0,
    Memory = 1,
    Network = 2,
    Process = 3,
    Signal = 4,
    Ipc = 5,
    Time = 6,
    Other = 7,
}

impl SyscallCategory {
    /// Classifies a syscall number into its category (FIX-24: aligned with the Exo-OS / x86_64 ABI).
    pub fn from_syscall_nr(nr: u64) -> SyscallCategory {
        match nr {
            // File I/O: read(0), write(1), open(2), close(3), stat..lseek(4..8), pread/pwrite/readv/writev(17..22), openat..statx(257..332)
            0..=8 | 16..=22 | 32..=33 | 72..=94 | 257..=269 | 332 => SyscallCategory::File,
            // Memory: mmap(9), mprotect(10), munmap(11), brk(12), mremap(25), madvise(28)
            9..=12 | 25..=28 => SyscallCategory::Memory,
            // Signal: rt_sigaction(13), rt_sigprocmask(14), rt_sigreturn(15), kill(62), tkill(200), tgkill(234)
            13..=15 | 62 | 127..=131 | 200 | 234 => SyscallCategory::Signal,
            // Network: socket(41)..getsockopt(55), accept4(288)
            41..=55 | 288 => SyscallCategory::Network,
            // Process: getpid(39), clone(56), fork(57), vfork(58), execve(59), exit(60), wait4(61), ptrace(101), prctl(157), exit_group(231)
            39 | 56..=61 | 101..=112 | 157 | 231 => SyscallCategory::Process,
            // Time: nanosleep(35), gettimeofday(96), clock_gettime(228..230)
            35 | 96 | 228..=230 => SyscallCategory::Time,
            // Exo-OS native IPC, Capabilities, Ring 1 & ExoShield syscalls (350..=599)
            300..=599 => SyscallCategory::Ipc,
            _ => SyscallCategory::Other,
        }
    }
}

// ── Memory region ────────────────────────────────────────────────────────────

/// Memory region accessed by a process.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct MemoryRegion {
    /// Start address.
    pub start_addr: u64,
    /// Size in bytes.
    pub size: u64,
    /// Number of read accesses.
    pub read_count: u64,
    /// Number of write accesses.
    pub write_count: u64,
    /// Number of execute accesses.
    pub exec_count: u64,
    /// Protection flags (rwx).
    pub protection: u8,
    /// Whether the region is valid.
    pub valid: bool,
    /// Reserved.
    _reserved: [u8; 2],
}

impl MemoryRegion {
    pub const fn empty() -> Self {
        Self {
            start_addr: 0,
            size: 0,
            read_count: 0,
            write_count: 0,
            exec_count: 0,
            protection: 0,
            valid: false,
            _reserved: [0; 2],
        }
    }

    /// Computes the suspicion score for this region.
    /// A region with many write+execute accesses is suspicious.
    pub fn suspicion_score(&self) -> u32 {
        if !self.valid {
            return 0;
        }
        let mut score = 0u32;

        // Write + execute = very suspicious (possible shellcode)
        if self.write_count > 0 && self.exec_count > 0 {
            score += 100;
        }

        // Many executions from an RW region
        if self.protection & 0x7 == 0x7 && self.exec_count > 10 {
            score += 50;
        }

        // Unusual size (< 256 bytes with many accesses)
        if self.size < 256 && (self.read_count + self.write_count) > 1000 {
            score += 30;
        }

        score.min(200)
    }
}

// ── Network entry ────────────────────────────────────────────────────────────

/// Network activity of a process.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct NetworkEntry {
    /// Remote IP address (network byte order, big-endian).
    pub remote_ip: [u8; 4],
    /// Remote port.
    pub remote_port: u16,
    /// Local port.
    pub local_port: u16,
    /// Protocol (6 = TCP, 17 = UDP).
    pub protocol: u8,
    /// Bytes sent.
    pub bytes_sent: u64,
    /// Bytes received.
    pub bytes_received: u64,
    /// Number of connections.
    pub connection_count: u32,
    /// Whether the connection is active.
    pub active: bool,
    /// Reserved.
    _reserved: [u8; 3],
}

impl NetworkEntry {
    pub const fn empty() -> Self {
        Self {
            remote_ip: [0u8; 4],
            remote_port: 0,
            local_port: 0,
            protocol: 0,
            bytes_sent: 0,
            bytes_received: 0,
            connection_count: 0,
            active: false,
            _reserved: [0; 3],
        }
    }

    /// Computes the suspicion score for this network activity.
    pub fn suspicion_score(&self) -> u32 {
        if !self.active {
            return 0;
        }
        let mut score = 0u32;

        // Large amount of data sent (possible exfiltration)
        if self.bytes_sent > 10_000_000 {
            score += 50;
        } else if self.bytes_sent > 1_000_000 {
            score += 20;
        }

        // Suspicious sent/received ratio (including unidirectional UDP/raw exfiltration where bytes_received == 0).
        if self.bytes_received == 0 {
            if self.bytes_sent >= 1_000_000 {
                score += 40;
            }
        } else {
            let ratio = self.bytes_sent / self.bytes_received;
            if ratio > 100 {
                score += 40;
            }
        }

        // Multiple connections to the same host
        if self.connection_count > 100 {
            score += 30;
        }

        // Unusual port (< 1024 or > 49152 with high activity)
        if self.remote_port > 49152 && self.bytes_sent > 1_000_000 {
            score += 20;
        }

        score.min(200)
    }
}

// ── IPC graph node ───────────────────────────────────────────────────────────

/// IPC call graph node.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct IpcNode {
    /// Target process PID.
    pub target_pid: u32,
    /// Number of messages sent.
    pub msg_sent: u32,
    /// Number of messages received.
    pub msg_received: u32,
    /// Total bytes transferred.
    pub bytes_transferred: u64,
    /// Whether the node is valid.
    pub valid: bool,
    /// Reserved.
    _reserved: [u8; 3],
}

impl IpcNode {
    pub const fn empty() -> Self {
        Self {
            target_pid: 0,
            msg_sent: 0,
            msg_received: 0,
            bytes_transferred: 0,
            valid: false,
            _reserved: [0; 3],
        }
    }
}

/// IPC graph edge (connection between two PIDs).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct IpcEdge {
    /// Source PID.
    pub from_pid: u32,
    /// Destination PID.
    pub to_pid: u32,
    /// Call frequency (per second, averaged).
    pub frequency: u32,
    /// IPC message type.
    pub msg_type: u8,
    /// Whether the edge is valid.
    pub valid: bool,
    /// Reserved.
    _reserved: [u8; 2],
}

impl IpcEdge {
    pub const fn empty() -> Self {
        Self {
            from_pid: 0,
            to_pid: 0,
            frequency: 0,
            msg_type: 0,
            valid: false,
            _reserved: [0; 2],
        }
    }
}

// ── Process profile ──────────────────────────────────────────────────────────

/// Complete profile of a process.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ProcessProfile {
    /// Process PID.
    pub pid: u32,
    /// System call frequency (indexed by syscall number).
    pub syscall_frequency: [u64; SYSCALL_FREQ_SIZE],
    /// Accessed memory regions.
    pub memory_access_pattern: [MemoryRegion; MAX_MEMORY_REGIONS],
    /// Network activity.
    pub network_activity: [NetworkEntry; MAX_NETWORK_ENTRIES],
    /// IPC graph nodes.
    pub ipc_nodes: [IpcNode; MAX_IPC_NODES],
    /// IPC graph edges.
    pub ipc_edges: [IpcEdge; MAX_IPC_EDGES],
    /// Total number of syscalls.
    pub total_syscalls: u64,
    /// Number of valid memory entries.
    pub memory_region_count: u8,
    /// Number of valid network entries.
    pub network_entry_count: u8,
    /// Number of valid IPC nodes.
    pub ipc_node_count: u8,
    /// Number of valid IPC edges.
    pub ipc_edge_count: u8,
    /// Profile creation timestamp.
    pub created_tsc: u64,
    /// Last activity timestamp.
    pub last_activity_tsc: u64,
    /// Whether the profile is valid.
    pub valid: bool,
    /// Reserved.
    _reserved: [u8; 3],
}

impl ProcessProfile {
    pub const fn empty() -> Self {
        Self {
            pid: 0,
            syscall_frequency: [0u64; SYSCALL_FREQ_SIZE],
            memory_access_pattern: [MemoryRegion::empty(); MAX_MEMORY_REGIONS],
            network_activity: [NetworkEntry::empty(); MAX_NETWORK_ENTRIES],
            ipc_nodes: [IpcNode::empty(); MAX_IPC_NODES],
            ipc_edges: [IpcEdge::empty(); MAX_IPC_EDGES],
            total_syscalls: 0,
            memory_region_count: 0,
            network_entry_count: 0,
            ipc_node_count: 0,
            ipc_edge_count: 0,
            created_tsc: 0,
            last_activity_tsc: 0,
            valid: false,
            _reserved: [0; 3],
        }
    }

    /// Computes a summary of syscall frequencies by category.
    pub fn syscall_category_summary(&self) -> [u64; 8] {
        let mut summary = [0u64; 8];
        for i in 0..SYSCALL_FREQ_SIZE {
            let cat = SyscallCategory::from_syscall_nr(i as u64);
            summary[cat as usize] += self.syscall_frequency[i];
        }
        summary
    }

    /// Computes the overall suspicion score of the profile.
    pub fn suspicion_score(&self) -> u32 {
        let mut score = 0u32;

        // Memory score
        for i in 0..MAX_MEMORY_REGIONS {
            score = score.saturating_add(self.memory_access_pattern[i].suspicion_score());
        }

        // Network score
        for i in 0..MAX_NETWORK_ENTRIES {
            score = score.saturating_add(self.network_activity[i].suspicion_score());
        }

        // IPC score: many connections to different PIDs
        if self.ipc_node_count > 10 {
            score = score.saturating_add(30);
        }

        // Syscall score: unusual distribution
        let cat_summary = self.syscall_category_summary();
        let total = cat_summary.iter().sum::<u64>();
        if total > 0 {
            // High proportion of network calls relative to total
            let net_ratio = (cat_summary[2] * 100) / total.max(1);
            if net_ratio > 80 {
                score = score.saturating_add(40);
            }
            // High proportion of IPC calls
            let ipc_ratio = (cat_summary[5] * 100) / total.max(1);
            if ipc_ratio > 60 {
                score = score.saturating_add(20);
            }
        }

        score.min(1000)
    }
}

// ── Profiler ─────────────────────────────────────────────────────────────────

static PROFILER: Mutex<ProfilerInner> = Mutex::new(ProfilerInner::new());

static TOTAL_PROFILES_CREATED: AtomicU64 = AtomicU64::new(0);
static TOTAL_SYSCALLS_TRACKED: AtomicU64 = AtomicU64::new(0);
static TOTAL_NETWORK_EVENTS: AtomicU64 = AtomicU64::new(0);

struct ProfilerInner {
    profiles: [ProcessProfile; MAX_PROFILES],
    profile_count: usize,
}

impl ProfilerInner {
    const fn new() -> Self {
        Self {
            profiles: [ProcessProfile::empty(); MAX_PROFILES],
            profile_count: 0,
        }
    }
}

// ── Read TSC ─────────────────────────────────────────────────────────────────

#[inline(always)]
fn read_tsc() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: `rdtsc` is a read-only unprivileged x86_64 instruction with no memory side effects.
    unsafe {
        core::arch::asm!(
            "rdtsc",
            out("eax") lo,
            out("edx") hi,
            options(nostack, nomem),
        );
    }
    ((hi as u64) << 32) | lo as u64
}

fn get_or_create_profile_locked(profiler: &mut ProfilerInner, pid: u32) -> usize {
    // Look for an existing profile
    for i in 0..profiler.profile_count {
        if profiler.profiles[i].valid && profiler.profiles[i].pid == pid {
            return i;
        }
    }

    let now = read_tsc();

    // Look for a free slot
    for i in 0..profiler.profile_count {
        if !profiler.profiles[i].valid {
            profiler.profiles[i] = ProcessProfile {
                pid,
                valid: true,
                created_tsc: now,
                last_activity_tsc: now,
                ..ProcessProfile::empty()
            };
            TOTAL_PROFILES_CREATED.fetch_add(1, Ordering::Relaxed);
            return i;
        }
    }

    // Create a new slot
    if profiler.profile_count < MAX_PROFILES {
        let idx = profiler.profile_count;
        profiler.profiles[idx] = ProcessProfile {
            pid,
            valid: true,
            created_tsc: now,
            last_activity_tsc: now,
            ..ProcessProfile::empty()
        };
        profiler.profile_count += 1;
        TOTAL_PROFILES_CREATED.fetch_add(1, Ordering::Relaxed);
        return idx;
    }

    // Reuse the least recently active profile
    let mut oldest_tsc = u64::MAX;
    let mut oldest_idx = 0;
    for i in 0..profiler.profile_count {
        if profiler.profiles[i].last_activity_tsc <= oldest_tsc {
            oldest_tsc = profiler.profiles[i].last_activity_tsc;
            oldest_idx = i;
        }
    }
    profiler.profiles[oldest_idx] = ProcessProfile {
        pid,
        valid: true,
        created_tsc: now,
        last_activity_tsc: now,
        ..ProcessProfile::empty()
    };
    TOTAL_PROFILES_CREATED.fetch_add(1, Ordering::Relaxed);
    oldest_idx
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Creates or retrieves a profile for a PID.
///
/// # Returns
/// - The profile index, or MAX_PROFILES if full.
pub fn get_or_create_profile(pid: u32) -> usize {
    let mut profiler = PROFILER.lock();
    get_or_create_profile_locked(&mut profiler, pid)
}

/// Records a system call for a process (atomic single-lock lookup + update).
pub fn record_syscall(pid: u32, syscall_nr: u64) {
    let mut profiler = PROFILER.lock();
    let idx = get_or_create_profile_locked(&mut profiler, pid);
    let profile = &mut profiler.profiles[idx];

    let nr = syscall_nr as usize;
    if nr < SYSCALL_FREQ_SIZE {
        profile.syscall_frequency[nr] = profile.syscall_frequency[nr].saturating_add(1);
    }
    profile.total_syscalls = profile.total_syscalls.saturating_add(1);
    profile.last_activity_tsc = read_tsc();

    TOTAL_SYSCALLS_TRACKED.fetch_add(1, Ordering::Relaxed);
}

/// Records a memory access for a process (single-lock, overflow-safe, tracks mprotect escalation).
pub fn record_memory_access(pid: u32, addr: u64, size: u64, access_type: u8, protection: u8) {
    let mut profiler = PROFILER.lock();
    let idx = get_or_create_profile_locked(&mut profiler, pid);
    let profile = &mut profiler.profiles[idx];
    profile.last_activity_tsc = read_tsc();

    // Overflow-safe page-aligned bounds.
    let region_start = addr & !0xFFF;
    let effective_size = size.max(1);
    let raw_end = addr.saturating_add(effective_size);
    let region_end = raw_end.saturating_add(0xFFF) & !0xFFF;
    let region_size = region_end.saturating_sub(region_start).max(0x1000);
    let clamped_end = region_start.saturating_add(region_size);

    for i in 0..MAX_MEMORY_REGIONS {
        let region = &mut profile.memory_access_pattern[i];
        if !region.valid {
            // New region
            region.start_addr = region_start;
            region.size = region_size;
            region.protection = protection;
            region.valid = true;
            match access_type {
                0 => region.read_count = region.read_count.saturating_add(1),
                1 => region.write_count = region.write_count.saturating_add(1),
                2 => region.exec_count = region.exec_count.saturating_add(1),
                _ => region.read_count = region.read_count.saturating_add(1),
            }
            profile.memory_region_count = profile
                .memory_region_count
                .saturating_add(1)
                .min(MAX_MEMORY_REGIONS as u8);
            return;
        }

        // Check for overlap (overflow-safe)
        let existing_end = region.start_addr.saturating_add(region.size);
        if region_start < existing_end && clamped_end > region.start_addr {
            // Overlap: accumulate counters AND merge protection bits (catches RW -> RWX escalation).
            region.protection |= protection;
            match access_type {
                0 => region.read_count = region.read_count.saturating_add(1),
                1 => region.write_count = region.write_count.saturating_add(1),
                2 => region.exec_count = region.exec_count.saturating_add(1),
                _ => region.read_count = region.read_count.saturating_add(1),
            }
            let new_start = region.start_addr.min(region_start);
            let new_end = existing_end.max(clamped_end);
            region.start_addr = new_start;
            region.size = new_end.saturating_sub(new_start);
            return;
        }
    }

    // No free slot: replace the least accessed region
    let mut min_access = u64::MAX;
    let mut min_idx = 0;
    for i in 0..MAX_MEMORY_REGIONS {
        let r = &profile.memory_access_pattern[i];
        let total = r
            .read_count
            .saturating_add(r.write_count)
            .saturating_add(r.exec_count);
        if total < min_access {
            min_access = total;
            min_idx = i;
        }
    }
    profile.memory_access_pattern[min_idx] = MemoryRegion {
        start_addr: region_start,
        size: region_size,
        protection,
        valid: true,
        ..MemoryRegion::empty()
    };
    match access_type {
        0 => profile.memory_access_pattern[min_idx].read_count = 1,
        1 => profile.memory_access_pattern[min_idx].write_count = 1,
        2 => profile.memory_access_pattern[min_idx].exec_count = 1,
        _ => profile.memory_access_pattern[min_idx].read_count = 1,
    }
}

/// Records network activity for a process (atomic single-lock lookup + update).
pub fn record_network_activity(
    pid: u32,
    remote_ip: [u8; 4],
    remote_port: u16,
    local_port: u16,
    protocol: u8,
    bytes_sent: u64,
    bytes_received: u64,
) {
    let mut profiler = PROFILER.lock();
    let idx = get_or_create_profile_locked(&mut profiler, pid);
    let profile = &mut profiler.profiles[idx];
    profile.last_activity_tsc = read_tsc();

    // Look for an existing entry for this connection
    for i in 0..MAX_NETWORK_ENTRIES {
        let entry = &mut profile.network_activity[i];
        if !entry.active {
            // New entry
            entry.remote_ip = remote_ip;
            entry.remote_port = remote_port;
            entry.local_port = local_port;
            entry.protocol = protocol;
            entry.bytes_sent = bytes_sent;
            entry.bytes_received = bytes_received;
            entry.connection_count = 1;
            entry.active = true;
            profile.network_entry_count = profile
                .network_entry_count
                .saturating_add(1)
                .min(MAX_NETWORK_ENTRIES as u8);
            TOTAL_NETWORK_EVENTS.fetch_add(1, Ordering::Relaxed);
            return;
        }

        // Check if it is the same connection
        if entry.remote_port == remote_port
            && entry.local_port == local_port
            && entry.protocol == protocol
            && entry.remote_ip == remote_ip
        {
            entry.bytes_sent = entry.bytes_sent.saturating_add(bytes_sent);
            entry.bytes_received = entry.bytes_received.saturating_add(bytes_received);
            entry.connection_count = entry.connection_count.saturating_add(1);
            TOTAL_NETWORK_EVENTS.fetch_add(1, Ordering::Relaxed);
            return;
        }
    }

    // No free slot: replace the least active entry
    let mut min_bytes = u64::MAX;
    let mut min_idx = 0;
    for i in 0..MAX_NETWORK_ENTRIES {
        let e = &profile.network_activity[i];
        let total = e.bytes_sent.saturating_add(e.bytes_received);
        if total < min_bytes {
            min_bytes = total;
            min_idx = i;
        }
    }
    profile.network_activity[min_idx] = NetworkEntry {
        remote_ip,
        remote_port,
        local_port,
        protocol,
        bytes_sent,
        bytes_received,
        connection_count: 1,
        active: true,
        _reserved: [0; 3],
    };
    TOTAL_NETWORK_EVENTS.fetch_add(1, Ordering::Relaxed);
}

/// Records an IPC call for a process (atomic single-lock lookup + update).
pub fn record_ipc_call(pid: u32, target_pid: u32, msg_type: u8, bytes: u64) {
    let mut profiler = PROFILER.lock();
    let idx = get_or_create_profile_locked(&mut profiler, pid);
    let profile = &mut profiler.profiles[idx];
    profile.last_activity_tsc = read_tsc();

    // Update IPC nodes
    let mut node_found = false;
    for i in 0..MAX_IPC_NODES {
        let node = &mut profile.ipc_nodes[i];
        if node.valid && node.target_pid == target_pid {
            node.msg_sent += 1;
            node.bytes_transferred += bytes;
            node_found = true;
            break;
        }
        if !node.valid {
            node.target_pid = target_pid;
            node.msg_sent = 1;
            node.bytes_transferred = bytes;
            node.valid = true;
            profile.ipc_node_count = profile
                .ipc_node_count
                .saturating_add(1)
                .min(MAX_IPC_NODES as u8);
            node_found = true;
            break;
        }
    }

    if !node_found {
        // Replace the least active node
        let mut min_sent = u32::MAX;
        let mut min_idx = 0;
        for i in 0..MAX_IPC_NODES {
            if profile.ipc_nodes[i].msg_sent < min_sent {
                min_sent = profile.ipc_nodes[i].msg_sent;
                min_idx = i;
            }
        }
        profile.ipc_nodes[min_idx] = IpcNode {
            target_pid,
            msg_sent: 1,
            msg_received: 0,
            bytes_transferred: bytes,
            valid: true,
            _reserved: [0; 3],
        };
    }

    // Update IPC edges
    let mut edge_found = false;
    for i in 0..MAX_IPC_EDGES {
        let edge = &mut profile.ipc_edges[i];
        if edge.valid && edge.from_pid == pid && edge.to_pid == target_pid {
            edge.frequency += 1;
            edge_found = true;
            break;
        }
        if !edge.valid {
            edge.from_pid = pid;
            edge.to_pid = target_pid;
            edge.frequency = 1;
            edge.msg_type = msg_type;
            edge.valid = true;
            profile.ipc_edge_count = profile
                .ipc_edge_count
                .saturating_add(1)
                .min(MAX_IPC_EDGES as u8);
            edge_found = true;
            break;
        }
    }

    if !edge_found {
        let mut min_freq = u32::MAX;
        let mut min_idx = 0;
        for i in 0..MAX_IPC_EDGES {
            if profile.ipc_edges[i].frequency < min_freq {
                min_freq = profile.ipc_edges[i].frequency;
                min_idx = i;
            }
        }
        profile.ipc_edges[min_idx] = IpcEdge {
            from_pid: pid,
            to_pid: target_pid,
            frequency: 1,
            msg_type,
            valid: true,
            _reserved: [0; 2],
        };
    }
}

/// Removes a process profile.
pub fn remove_profile(pid: u32) -> bool {
    let mut profiler = PROFILER.lock();
    for i in 0..profiler.profile_count {
        if profiler.profiles[i].valid && profiler.profiles[i].pid == pid {
            profiler.profiles[i] = ProcessProfile::empty();
            return true;
        }
    }
    false
}

/// Retrieves a copy of a process profile.
pub fn get_profile(pid: u32) -> Option<ProcessProfile> {
    let profiler = PROFILER.lock();
    for i in 0..profiler.profile_count {
        if profiler.profiles[i].valid && profiler.profiles[i].pid == pid {
            return Some(profiler.profiles[i]);
        }
    }
    None
}

/// Retrieves syscall frequencies for a process.
pub fn get_syscall_frequency(pid: u32) -> Option<[u64; SYSCALL_FREQ_SIZE]> {
    let profiler = PROFILER.lock();
    for i in 0..profiler.profile_count {
        if profiler.profiles[i].valid && profiler.profiles[i].pid == pid {
            return Some(profiler.profiles[i].syscall_frequency);
        }
    }
    None
}

/// Retrieves the syscall category summary for a PID.
pub fn get_syscall_category_summary(pid: u32) -> Option<[u64; 8]> {
    let profiler = PROFILER.lock();
    for i in 0..profiler.profile_count {
        if profiler.profiles[i].valid && profiler.profiles[i].pid == pid {
            return Some(profiler.profiles[i].syscall_category_summary());
        }
    }
    None
}

/// Computes the suspicion score of a process.
pub fn get_suspicion_score(pid: u32) -> u32 {
    let profiler = PROFILER.lock();
    for i in 0..profiler.profile_count {
        if profiler.profiles[i].valid && profiler.profiles[i].pid == pid {
            return profiler.profiles[i].suspicion_score();
        }
    }
    0
}

/// Profiler statistics.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ProfilerStats {
    pub active_profiles: u32,
    pub total_profiles_created: u64,
    pub total_syscalls_tracked: u64,
    pub total_network_events: u64,
}

/// Returns the profiler statistics.
pub fn get_profiler_stats() -> ProfilerStats {
    let profiler = PROFILER.lock();
    let mut active = 0u32;
    for i in 0..profiler.profile_count {
        if profiler.profiles[i].valid {
            active += 1;
        }
    }
    ProfilerStats {
        active_profiles: active,
        total_profiles_created: TOTAL_PROFILES_CREATED.load(Ordering::Relaxed),
        total_syscalls_tracked: TOTAL_SYSCALLS_TRACKED.load(Ordering::Relaxed),
        total_network_events: TOTAL_NETWORK_EVENTS.load(Ordering::Relaxed),
    }
}

/// Initializes the profiler.
pub fn profiler_init() {
    let mut profiler = PROFILER.lock();
    for i in 0..MAX_PROFILES {
        profiler.profiles[i] = ProcessProfile::empty();
    }
    profiler.profile_count = 0;

    TOTAL_PROFILES_CREATED.store(0, Ordering::Release);
    TOTAL_SYSCALLS_TRACKED.store(0, Ordering::Release);
    TOTAL_NETWORK_EVENTS.store(0, Ordering::Release);
}
