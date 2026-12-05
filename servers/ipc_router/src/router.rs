//! # router — Advanced IPC Routing Engine (ipc_router PID 2)
//!
//! Routing system with priorities, statistics, dead-route detection,
//! and routing policies based on the ExoCordon DAG.
//!
//! ## Rules
//! - IPC-01: all routes must obey the ExoCordon DAG
//! - IPC-04: no inline payload > MAX_INLINE_PAYLOAD (use SHM beyond that)
//! - NS-01: only core::sync::atomic + spin
//!
//! ## Fixes
//! - FIX-ROUTER-01: the syscall number was hardcoded to 302 (SYS_EXO_IPC_RECV_NB)
//!   instead of SYS_IPC_SEND (300). All forwards silently failed.

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use exo_syscall_abi as syscall_abi;

// ── Constants ────────────────────────────────────────────────────────────────

/// Maximum number of routes in the table.
const MAX_ROUTES: usize = 128;

/// Number of missed heartbeats before declaring a route dead.
const DEAD_THRESHOLD: u32 = 3;

/// Heartbeat timeout (in TSC cycles, ~5 seconds at 3 GHz).
const HEARTBEAT_TIMEOUT_TSC: u64 = 15_000_000_000;

// ── Routing Policy ───────────────────────────────────────────────────────────

/// Routing policy for a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RoutePolicy {
    /// Direct routing (same server).
    Direct = 0,
    /// Forwarded routing (intermediate server).
    Forwarded = 1,
    /// Broadcast to all services of a given type.
    Broadcast = 2,
    /// Load balancing across instances.
    LoadBalanced = 3,
}

impl RoutePolicy {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Direct),
            1 => Some(Self::Forwarded),
            2 => Some(Self::Broadcast),
            3 => Some(Self::LoadBalanced),
            _ => None,
        }
    }
}

// ── Route Entry ──────────────────────────────────────────────────────────────

/// Entry in the routing table.
#[repr(C)]
struct RouteEntry {
    /// Destination service PID.
    dest_service_id: u32,
    /// Route priority (higher = preferred).
    priority: u8,
    /// Next-hop PID (0 = direct).
    next_hop_pid: u32,
    /// Cost metric (lower = better).
    metric: u32,
    /// Status flags.
    flags: AtomicU8,
    /// Routing policy.
    policy: u8,
    /// Missed heartbeat counter.
    missed_heartbeats: AtomicU32,
    /// TSC of the last successful heartbeat.
    last_heartbeat_tsc: AtomicU64,
    /// Statistics.
    messages_routed: AtomicU64,
    messages_dropped: AtomicU64,
    bytes_forwarded: AtomicU64,
}

/// Route status flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RouteFlags {
    /// Inactive route.
    Inactive = 0,
    /// Active route.
    Active = 1,
    /// Dead route (too many missed heartbeats).
    Dead = 2,
}

impl RouteFlags {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Inactive),
            1 => Some(Self::Active),
            2 => Some(Self::Dead),
            _ => None,
        }
    }
}

impl RouteEntry {
    const fn new() -> Self {
        Self {
            dest_service_id: 0,
            priority: 0,
            next_hop_pid: 0,
            metric: u32::MAX,
            flags: AtomicU8::new(RouteFlags::Inactive as u8),
            policy: RoutePolicy::Direct as u8,
            missed_heartbeats: AtomicU32::new(0),
            last_heartbeat_tsc: AtomicU64::new(0),
            messages_routed: AtomicU64::new(0),
            messages_dropped: AtomicU64::new(0),
            bytes_forwarded: AtomicU64::new(0),
        }
    }

    fn is_active(&self) -> bool {
        self.flags.load(Ordering::Acquire) == RouteFlags::Active as u8
    }
}

// ── Routing Table ────────────────────────────────────────────────────────────

/// Static routing table.
static ROUTE_TABLE: spin::Mutex<[RouteEntry; MAX_ROUTES]> = spin::Mutex::new({
    const ENTRY: RouteEntry = RouteEntry::new();
    [ENTRY; MAX_ROUTES]
});

static ROUTE_COUNT: AtomicU32 = AtomicU32::new(0);

// ── TSC Read ─────────────────────────────────────────────────────────────────

#[inline(always)]
fn read_tsc() -> u64 {
    let lo: u32;
    let hi: u32;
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

// ── Public API ───────────────────────────────────────────────────────────────

/// Adds a route to the table.
pub fn add_route(
    dest_service_id: u32,
    priority: u8,
    next_hop_pid: u32,
    metric: u32,
    policy: RoutePolicy,
) -> bool {
    let mut table = ROUTE_TABLE.lock();
    let count = ROUTE_COUNT.load(Ordering::Acquire) as usize;

    // Check if a route to this destination already exists
    for i in 0..count.min(MAX_ROUTES) {
        if table[i].dest_service_id == dest_service_id && table[i].is_active() {
            // Update the existing route if the new one is better
            if (priority as u32) > table[i].priority as u32 ||
               ((priority as u32) == table[i].priority as u32 && metric < table[i].metric) {
                table[i].priority = priority;
                table[i].next_hop_pid = next_hop_pid;
                table[i].metric = metric;
                table[i].policy = policy as u8;
                return true;
            }
            return false;
        }
    }

    // Add a new route
    let appended = count < MAX_ROUTES;
    let slot = if appended {
        count
    } else {
        // Search for an inactive slot without exceeding MAX_ROUTES
        let mut found = None;
        for i in 0..MAX_ROUTES {
            if !table[i].is_active() {
                found = Some(i);
                break;
            }
        }
        match found {
            Some(s) => s,
            None => return false,
        }
    };

    table[slot].dest_service_id = dest_service_id;
    table[slot].priority = priority;
    table[slot].next_hop_pid = next_hop_pid;
    table[slot].metric = metric;
    table[slot].flags.store(RouteFlags::Active as u8, Ordering::Release);
    table[slot].policy = policy as u8;
    table[slot].missed_heartbeats.store(0, Ordering::Release);
    table[slot].last_heartbeat_tsc.store(read_tsc(), Ordering::Release);
    table[slot].messages_routed.store(0, Ordering::Release);
    table[slot].messages_dropped.store(0, Ordering::Release);
    table[slot].bytes_forwarded.store(0, Ordering::Release);

    if appended {
        ROUTE_COUNT.fetch_add(1, Ordering::Release);
    }
    true
}

/// Removes a route from the table with O(1) compaction to preserve contiguity.
pub fn remove_route(dest_service_id: u32) -> bool {
    let mut table = ROUTE_TABLE.lock();
    let count = (ROUTE_COUNT.load(Ordering::Acquire) as usize).min(MAX_ROUTES);
    if count == 0 {
        return false;
    }

    for i in 0..count {
        if table[i].dest_service_id == dest_service_id && table[i].is_active() {
            let last = count - 1;
            if i != last {
                table[i].dest_service_id = table[last].dest_service_id;
                table[i].priority = table[last].priority;
                table[i].next_hop_pid = table[last].next_hop_pid;
                table[i].metric = table[last].metric;
                table[i].flags.store(table[last].flags.load(Ordering::Relaxed), Ordering::Release);
                table[i].policy = table[last].policy;
                table[i].missed_heartbeats.store(table[last].missed_heartbeats.load(Ordering::Relaxed), Ordering::Release);
                table[i].last_heartbeat_tsc.store(table[last].last_heartbeat_tsc.load(Ordering::Relaxed), Ordering::Release);
                table[i].messages_routed.store(table[last].messages_routed.load(Ordering::Relaxed), Ordering::Release);
                table[i].messages_dropped.store(table[last].messages_dropped.load(Ordering::Relaxed), Ordering::Release);
                table[i].bytes_forwarded.store(table[last].bytes_forwarded.load(Ordering::Relaxed), Ordering::Release);
            }
            table[last].flags.store(RouteFlags::Inactive as u8, Ordering::Release);
            ROUTE_COUNT.fetch_sub(1, Ordering::Release);
            return true;
        }
    }
    false
}

/// Resolves the best route for a destination.
/// Returns (next_hop_pid, policy) if found, None otherwise.
pub fn resolve_route(dest_service_id: u32) -> Option<(u32, RoutePolicy)> {
    let table = ROUTE_TABLE.lock();
    let count = ROUTE_COUNT.load(Ordering::Acquire) as usize;

    let mut best_idx: Option<usize> = None;
    let mut best_priority: u8 = 0;
    let mut best_metric: u32 = u32::MAX;

    for i in 0..count.min(MAX_ROUTES) {
        if table[i].dest_service_id == dest_service_id && table[i].is_active() {
            let p = table[i].priority;
            let m = table[i].metric;
            if p > best_priority || (p == best_priority && m < best_metric) {
                best_priority = p;
                best_metric = m;
                best_idx = Some(i);
            }
        }
    }

    match best_idx {
        Some(idx) => {
            let hop = if table[idx].next_hop_pid != 0 {
                table[idx].next_hop_pid
            } else {
                table[idx].dest_service_id
            };
            let policy = RoutePolicy::from_u8(table[idx].policy).unwrap_or(RoutePolicy::Direct);
            Some((hop, policy))
        }
        None => None,
    }
}

/// Determines the routing policy based on the ExoCordon DAG.
/// Returns `None` if communication `src -> dst` is forbidden.
pub fn apply_policy(src_pid: u32, dst_pid: u32) -> Option<RoutePolicy> {
    // Check ExoCordon first
    if crate::exocordon::check_ipc(src_pid, dst_pid).is_err() {
        return None;
    }

    // If a route exists, use its policy
    if let Some((_, policy)) = resolve_route(dst_pid) {
        return Some(policy);
    }

    // Default: direct routing
    Some(RoutePolicy::Direct)
}

#[inline]
fn send_ipc(dest_pid: u32, payload: &[u8], payload_len: usize) -> i64 {
    unsafe {
        syscall_abi::syscall6(
            syscall_abi::SYS_IPC_SEND,
            dest_pid as u64,
            payload.as_ptr() as u64,
            payload_len as u64,
            0,
            0,
            0,
        )
    }
}

fn record_route_stat(dst_pid: u32, ok: bool, payload_len: usize) {
    let table = ROUTE_TABLE.lock();
    let count = ROUTE_COUNT.load(Ordering::Acquire) as usize;
    for i in 0..count.min(MAX_ROUTES) {
        if table[i].dest_service_id == dst_pid && table[i].is_active() {
            if ok {
                table[i].messages_routed.fetch_add(1, Ordering::Relaxed);
                table[i]
                    .bytes_forwarded
                    .fetch_add(payload_len as u64, Ordering::Relaxed);
            } else {
                table[i].messages_dropped.fetch_add(1, Ordering::Relaxed);
            }
            break;
        }
    }
}

/// FIX-01 (Anti-spoofing): prepares the routed payload by unconditionally
/// overwriting the first 4 bytes (`sender_pid`) with the kernel-authenticated
/// PID (`msg.sender_pid`). Rejects any `sender_pid == 0`.
pub fn stamp_routed_payload(
    authenticated_sender_pid: u32,
    src_payload: &[u8],
    dst_buf: &mut [u8],
) -> Option<usize> {
    if authenticated_sender_pid == 0 || src_payload.len() > dst_buf.len() {
        return None;
    }
    let len = src_payload.len();
    dst_buf[..len].copy_from_slice(src_payload);
    if len >= 4 {
        dst_buf[..4].copy_from_slice(&authenticated_sender_pid.to_le_bytes());
    }
    Some(len)
}

/// Forwards an IPC message according to the routing policy.
/// Returns true if the message was transmitted successfully.
pub fn forward_message(src_pid: u32, dst_pid: u32, payload: &[u8], payload_len: usize) -> bool {
    if src_pid == 0 || payload_len > payload.len() || payload_len > syscall_abi::IPC_INLINE_PAYLOAD_SIZE {
        return false;
    }
    let Some(policy) = apply_policy(src_pid, dst_pid) else {
        return false;
    };
    let mut stamped = [0u8; syscall_abi::IPC_INLINE_PAYLOAD_SIZE];
    let Some(stamped_len) = stamp_routed_payload(src_pid, &payload[..payload_len], &mut stamped) else {
        return false;
    };
    let payload = &stamped[..stamped_len];

    match policy {
        RoutePolicy::Direct | RoutePolicy::Forwarded => {
            let (dest, _) = resolve_route(dst_pid).unwrap_or((dst_pid, RoutePolicy::Direct));
            let result = send_ipc(dest, payload, stamped_len);
            record_route_stat(dst_pid, result >= 0, stamped_len);
            result >= 0
        }
        RoutePolicy::Broadcast => {
            // Collect active destinations without keeping ROUTE_TABLE locked during IPC.
            let mut targets = [0u32; MAX_ROUTES];
            let mut target_count = 0usize;
            {
                let table = ROUTE_TABLE.lock();
                let count = ROUTE_COUNT.load(Ordering::Acquire) as usize;
                for i in 0..count.min(MAX_ROUTES) {
                    if table[i].is_active() {
                        let dest = if table[i].next_hop_pid != 0 {
                            table[i].next_hop_pid
                        } else {
                            table[i].dest_service_id
                        };
                        if dest != 2 && target_count < MAX_ROUTES {
                            targets[target_count] = dest;
                            target_count += 1;
                        }
                    }
                }
            }

            let mut sent = 0u32;
            for &dest in &targets[..target_count] {
                if crate::exocordon::check_ipc(src_pid, dest).is_ok()
                    && send_ipc(dest, payload, stamped_len) >= 0
                {
                    sent += 1;
                }
            }
            sent > 0
        }
        RoutePolicy::LoadBalanced => {
            let dest = crate::load_balancer::select_instance(dst_pid)
                .or_else(|| resolve_route(dst_pid).map(|(d, _)| d))
                .unwrap_or(dst_pid);
            let result = send_ipc(dest, payload, stamped_len);
            record_route_stat(dst_pid, result >= 0, stamped_len);
            result >= 0
        }
    }
}

/// Forwards a batch of messages efficiently.
pub fn batch_forward(messages: &[(u32, u32, &[u8])]) -> u32 {
    let mut sent = 0u32;
    for &(src_pid, dst_pid, payload) in messages {
        if forward_message(src_pid, dst_pid, payload, payload.len()) {
            sent += 1;
        }
    }
    sent
}

/// Checks whether a route is alive.
pub fn is_route_alive(dest_service_id: u32) -> bool {
    let table = ROUTE_TABLE.lock();
    let count = ROUTE_COUNT.load(Ordering::Acquire) as usize;

    for i in 0..count.min(MAX_ROUTES) {
        if table[i].dest_service_id == dest_service_id {
            return table[i].is_active() && table[i].missed_heartbeats.load(Ordering::Acquire) < DEAD_THRESHOLD;
        }
    }
    false
}

/// Records a successful heartbeat for a route.
pub fn record_heartbeat(service_id: u32) {
    let table = ROUTE_TABLE.lock();
    let count = ROUTE_COUNT.load(Ordering::Acquire) as usize;

    for i in 0..count.min(MAX_ROUTES) {
        if table[i].dest_service_id == service_id {
            table[i].missed_heartbeats.store(0, Ordering::Release);
            table[i].last_heartbeat_tsc.store(read_tsc(), Ordering::Release);
            // If the route was dead, reactivate it
            if table[i].flags.load(Ordering::Acquire) == RouteFlags::Dead as u8 {
                table[i].flags.store(RouteFlags::Active as u8, Ordering::Release);
            }
            return;
        }
    }
}

/// Records a missed heartbeat.
pub fn record_missed_heartbeat(service_id: u32) {
    let table = ROUTE_TABLE.lock();
    let count = ROUTE_COUNT.load(Ordering::Acquire) as usize;

    for i in 0..count.min(MAX_ROUTES) {
        if table[i].dest_service_id == service_id {
            let missed = table[i].missed_heartbeats.fetch_add(1, Ordering::AcqRel) + 1;
            if missed >= DEAD_THRESHOLD {
                table[i].flags.store(RouteFlags::Dead as u8, Ordering::Release);
            }
            return;
        }
    }
}

/// Checks for expired routes (heartbeat timeout).
/// Returns the number of routes newly declared dead.
pub fn check_dead_routes() -> u32 {
    let now = read_tsc();
    let mut dead_count = 0u32;
    let table = ROUTE_TABLE.lock();
    let count = ROUTE_COUNT.load(Ordering::Acquire) as usize;

    for i in 0..count.min(MAX_ROUTES) {
        if !table[i].is_active() {
            continue;
        }
        let last = table[i].last_heartbeat_tsc.load(Ordering::Acquire);
        if now.wrapping_sub(last) > HEARTBEAT_TIMEOUT_TSC {
            let missed = table[i].missed_heartbeats.fetch_add(1, Ordering::AcqRel) + 1;
            if missed >= DEAD_THRESHOLD {
                table[i].flags.store(RouteFlags::Dead as u8, Ordering::Release);
                dead_count += 1;
            }
        }
    }

    dead_count
}

/// Routing statistics for a destination.
#[repr(C)]
pub struct RouteStats {
    pub messages_routed: u64,
    pub messages_dropped: u64,
    pub bytes_forwarded: u64,
    pub missed_heartbeats: u32,
    pub is_alive: bool,
}

/// Returns statistics for a route.
pub fn get_route_stats(dest_service_id: u32) -> Option<RouteStats> {
    let table = ROUTE_TABLE.lock();
    let count = ROUTE_COUNT.load(Ordering::Acquire) as usize;

    for i in 0..count.min(MAX_ROUTES) {
        if table[i].dest_service_id == dest_service_id {
            return Some(RouteStats {
                messages_routed: table[i].messages_routed.load(Ordering::Acquire),
                messages_dropped: table[i].messages_dropped.load(Ordering::Acquire),
                bytes_forwarded: table[i].bytes_forwarded.load(Ordering::Acquire),
                missed_heartbeats: table[i].missed_heartbeats.load(Ordering::Acquire),
                is_alive: table[i].is_active() && table[i].missed_heartbeats.load(Ordering::Acquire) < DEAD_THRESHOLD,
            });
        }
    }
    None
}

/// Initializes the routing table with the default static routes.
pub fn router_init() {
    let mut table = ROUTE_TABLE.lock();

    // Default routes for Ring 1 services
    // (PID, priority, next_hop, metric, policy)
    let default_routes: [(u32, u8, u32, u32, RoutePolicy); 10] = [
        (1, 10, 0, 1, RoutePolicy::Direct),   // init_server
        (2, 20, 0, 1, RoutePolicy::Direct),   // ipc_router (self)
        (3, 10, 0, 1, RoutePolicy::Direct),   // memory_server
        (4, 10, 0, 1, RoutePolicy::Direct),   // vfs_server
        (5, 15, 0, 1, RoutePolicy::Direct),   // crypto_server
        (6, 10, 0, 2, RoutePolicy::Direct),   // device_server
        (7, 10, 0, 2, RoutePolicy::Direct),   // network_server
        (8, 5,  0, 3, RoutePolicy::Direct),   // scheduler_server
        (9, 5,  0, 3, RoutePolicy::Direct),   // virtio drivers
        (10, 20, 0, 1, RoutePolicy::Direct),  // exo_shield
    ];

    for (idx, &(dest, priority, next_hop, metric, policy)) in default_routes.iter().enumerate() {
        if idx >= MAX_ROUTES { break; }
        table[idx].dest_service_id = dest;
        table[idx].priority = priority;
        table[idx].next_hop_pid = next_hop;
        table[idx].metric = metric;
        table[idx].flags.store(RouteFlags::Active as u8, Ordering::Release);
        table[idx].policy = policy as u8;
        table[idx].missed_heartbeats.store(0, Ordering::Release);
        table[idx].last_heartbeat_tsc.store(read_tsc(), Ordering::Release);
    }

    ROUTE_COUNT.store(default_routes.len() as u32, Ordering::Release);
}
