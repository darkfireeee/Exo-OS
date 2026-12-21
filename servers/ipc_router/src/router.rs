//! # router — IPC Routing Engine (`ipc_router` PID 2)
//!
//! Priority/metric routing table with heartbeat liveness tracking, dead-route
//! compaction, anti-spoofing PID stamping, and integration with `exocordon`
//! and `load_balancer`.
//!
//! ## Rules
//! - IPC-01: all routes obey the ExoCordon DAG (kernel `ipc_policy.rs` mirror)
//! - IPC-04: inline payload strictly bounded to `IPC_INLINE_PAYLOAD_SIZE` (192 bytes)
//! - NS-01: only `core::sync::atomic` + `spin`

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use exo_syscall_abi as syscall_abi;

// ── Constants ────────────────────────────────────────────────────────────────

/// Maximum number of routes in the routing table.
pub const MAX_ROUTES: usize = 128;

/// Number of missed heartbeats before declaring a tracked route dead.
pub const DEAD_THRESHOLD: u32 = 3;

/// Heartbeat timeout in monotonic nanoseconds (5 seconds).
pub const HEARTBEAT_TIMEOUT_NS: u64 = 5_000_000_000;

/// Bounded send timeout for forwarded IPC messages (12 ms, bits 0..=1 clear).
const FORWARD_SEND_TIMEOUT_MS: u64 = 12;

// ── Routing Policy ───────────────────────────────────────────────────────────

/// Routing policy for a destination endpoint/service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RoutePolicy {
    /// Direct routing to the destination endpoint.
    Direct = 0,
    /// Forwarded routing via `next_hop_pid`.
    Forwarded = 1,
    /// Broadcast to all active destinations allowed by ExoCordon.
    Broadcast = 2,
    /// Load balancing across instances via `load_balancer`.
    LoadBalanced = 3,
}

impl RoutePolicy {
    pub const fn from_u8(v: u8) -> Option<Self> {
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
    /// Destination endpoint / service ID.
    dest_service_id: u32,
    /// Route priority (higher = preferred).
    priority: u8,
    /// Next-hop endpoint/PID (`0` = direct to `dest_service_id`).
    next_hop_pid: u32,
    /// Cost metric (lower = better).
    metric: u32,
    /// Status flags (`RouteFlags`).
    flags: AtomicU8,
    /// Routing policy (`RoutePolicy`).
    policy: u8,
    /// `1` if this route participates in heartbeat timeout expiration, `0` for static well-known routes.
    heartbeat_tracked: AtomicU8,
    /// Missed heartbeat counter.
    missed_heartbeats: AtomicU32,
    /// Monotonic timestamp (ns) of the last successful heartbeat.
    last_heartbeat_ns: AtomicU64,
    /// Statistics.
    messages_routed: AtomicU64,
    messages_dropped: AtomicU64,
    bytes_forwarded: AtomicU64,
}

/// Route status flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RouteFlags {
    /// Unused slot.
    Inactive = 0,
    /// Active routable entry.
    Active = 1,
    /// Dead route (missed >= `DEAD_THRESHOLD` heartbeats).
    Dead = 2,
}

impl RouteFlags {
    pub const fn from_u8(v: u8) -> Option<Self> {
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
            heartbeat_tracked: AtomicU8::new(0),
            missed_heartbeats: AtomicU32::new(0),
            last_heartbeat_ns: AtomicU64::new(0),
            messages_routed: AtomicU64::new(0),
            messages_dropped: AtomicU64::new(0),
            bytes_forwarded: AtomicU64::new(0),
        }
    }

    #[inline]
    fn is_active(&self) -> bool {
        self.flags.load(Ordering::Acquire) == RouteFlags::Active as u8
    }

    #[inline]
    fn is_dead(&self) -> bool {
        self.flags.load(Ordering::Acquire) == RouteFlags::Dead as u8
    }

    #[inline]
    fn is_occupied(&self) -> bool {
        self.flags.load(Ordering::Acquire) != RouteFlags::Inactive as u8
    }
}

// ── Routing Table ────────────────────────────────────────────────────────────

static ROUTE_TABLE: spin::Mutex<[RouteEntry; MAX_ROUTES]> = spin::Mutex::new({
    const ENTRY: RouteEntry = RouteEntry::new();
    [ENTRY; MAX_ROUTES]
});

static ROUTE_COUNT: AtomicU32 = AtomicU32::new(0);

// ── Public API ───────────────────────────────────────────────────────────────

/// Adds, updates, or reactivates a route in the table.
///
/// - Rejects `dest_service_id == 0`.
/// - If an active route already exists for `dest_service_id`, updates it when the
///   new route has strictly higher priority or equal priority with lower-or-equal metric.
/// - If a `Dead` route exists for `dest_service_id`, reactivates and updates it in place
///   instead of allocating a duplicate slot.
pub fn add_route(
    dest_service_id: u32,
    priority: u8,
    next_hop_pid: u32,
    metric: u32,
    policy: RoutePolicy,
) -> bool {
    if dest_service_id == 0 {
        return false;
    }
    let now = crate::monotonic_ns();
    let mut table = ROUTE_TABLE.lock();
    let count = (ROUTE_COUNT.load(Ordering::Acquire) as usize).min(MAX_ROUTES);

    for i in 0..count {
        if table[i].dest_service_id == dest_service_id && table[i].is_occupied() {
            if table[i].is_dead()
                || priority > table[i].priority
                || (priority == table[i].priority && metric <= table[i].metric)
            {
                table[i].priority = priority;
                table[i].next_hop_pid = next_hop_pid;
                table[i].metric = metric;
                table[i].policy = policy as u8;
                table[i].flags.store(RouteFlags::Active as u8, Ordering::Release);
                table[i].missed_heartbeats.store(0, Ordering::Release);
                table[i].last_heartbeat_ns.store(now, Ordering::Release);
                return true;
            }
            return false;
        }
    }

    let appended = count < MAX_ROUTES;
    let slot = if appended {
        count
    } else {
        let mut found = None;
        for i in 0..MAX_ROUTES {
            if !table[i].is_occupied() {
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
    table[slot].heartbeat_tracked.store(0, Ordering::Release);
    table[slot].missed_heartbeats.store(0, Ordering::Release);
    table[slot].last_heartbeat_ns.store(now, Ordering::Release);
    table[slot].messages_routed.store(0, Ordering::Release);
    table[slot].messages_dropped.store(0, Ordering::Release);
    table[slot].bytes_forwarded.store(0, Ordering::Release);

    if appended {
        ROUTE_COUNT.fetch_add(1, Ordering::Release);
    }
    true
}

/// Removes an `Active` or `Dead` route from the table with O(1) swap-remove compaction.
pub fn remove_route(dest_service_id: u32) -> bool {
    if dest_service_id == 0 {
        return false;
    }
    let mut table = ROUTE_TABLE.lock();
    let count = (ROUTE_COUNT.load(Ordering::Acquire) as usize).min(MAX_ROUTES);
    if count == 0 {
        return false;
    }

    for i in 0..count {
        if table[i].dest_service_id == dest_service_id && table[i].is_occupied() {
            let last = count - 1;
            if i != last {
                table[i].dest_service_id = table[last].dest_service_id;
                table[i].priority = table[last].priority;
                table[i].next_hop_pid = table[last].next_hop_pid;
                table[i].metric = table[last].metric;
                table[i]
                    .flags
                    .store(table[last].flags.load(Ordering::Relaxed), Ordering::Release);
                table[i].policy = table[last].policy;
                table[i].heartbeat_tracked.store(
                    table[last].heartbeat_tracked.load(Ordering::Relaxed),
                    Ordering::Release,
                );
                table[i].missed_heartbeats.store(
                    table[last].missed_heartbeats.load(Ordering::Relaxed),
                    Ordering::Release,
                );
                table[i].last_heartbeat_ns.store(
                    table[last].last_heartbeat_ns.load(Ordering::Relaxed),
                    Ordering::Release,
                );
                table[i].messages_routed.store(
                    table[last].messages_routed.load(Ordering::Relaxed),
                    Ordering::Release,
                );
                table[i].messages_dropped.store(
                    table[last].messages_dropped.load(Ordering::Relaxed),
                    Ordering::Release,
                );
                table[i].bytes_forwarded.store(
                    table[last].bytes_forwarded.load(Ordering::Relaxed),
                    Ordering::Release,
                );
            }
            table[last].dest_service_id = 0;
            table[last]
                .flags
                .store(RouteFlags::Inactive as u8, Ordering::Release);
            table[last].heartbeat_tracked.store(0, Ordering::Release);
            table[last].missed_heartbeats.store(0, Ordering::Release);
            ROUTE_COUNT.fetch_sub(1, Ordering::Release);
            return true;
        }
    }
    false
}

/// Resolves the best active route for `dest_service_id`.
///
/// Properly handles routes with `priority == 0` and/or `metric == u32::MAX`.
pub fn resolve_route(dest_service_id: u32) -> Option<(u32, RoutePolicy)> {
    let table = ROUTE_TABLE.lock();
    let count = (ROUTE_COUNT.load(Ordering::Acquire) as usize).min(MAX_ROUTES);

    let mut best_idx: Option<usize> = None;
    let mut best_priority: u8 = 0;
    let mut best_metric: u32 = u32::MAX;

    for i in 0..count {
        if table[i].dest_service_id == dest_service_id && table[i].is_active() {
            let p = table[i].priority;
            let m = table[i].metric;
            let better = match best_idx {
                None => true,
                Some(_) => p > best_priority || (p == best_priority && m < best_metric),
            };
            if better {
                best_priority = p;
                best_metric = m;
                best_idx = Some(i);
            }
        }
    }

    best_idx.map(|idx| {
        let hop = if table[idx].next_hop_pid != 0 {
            table[idx].next_hop_pid
        } else {
            table[idx].dest_service_id
        };
        let policy = RoutePolicy::from_u8(table[idx].policy).unwrap_or(RoutePolicy::Direct);
        (hop, policy)
    })
}

/// Determines the routing policy based on ExoCordon authorization.
/// Returns `None` if communication `src_pid -> dst_endpoint` is forbidden.
pub fn apply_policy(src_pid: u32, dst_endpoint: u32) -> Option<RoutePolicy> {
    let src_class = crate::exocordon::service_id_of(src_pid)?;
    let dst_class = crate::exocordon::service_id_of_endpoint(dst_endpoint)?;
    if crate::exocordon::check_ipc_classes(src_class, dst_class).is_err() {
        return None;
    }

    if let Some((_, policy)) = resolve_route(dst_endpoint) {
        return Some(policy);
    }

    Some(RoutePolicy::Direct)
}

#[inline]
fn send_ipc_kernel(dest_ep: u32, payload: &[u8]) -> i64 {
    let flags = syscall_abi::ipc_send_timeout_flags(FORWARD_SEND_TIMEOUT_MS);
    // SAFETY: `payload` is a valid slice on the stack; `flags` has bit 1 (`IPC_FLAG_INJECT_SRC_PID`)
    // cleared so the kernel preserves the broker-stamped `sender_pid` at `payload[0..4]`.
    unsafe {
        syscall_abi::syscall6(
            syscall_abi::SYS_IPC_SEND,
            dest_ep as u64,
            payload.as_ptr() as u64,
            payload.len() as u64,
            flags,
            0,
            0,
        )
    }
}

fn record_route_stat(dst_service_id: u32, ok: bool, payload_len: usize) {
    let table = ROUTE_TABLE.lock();
    let count = (ROUTE_COUNT.load(Ordering::Acquire) as usize).min(MAX_ROUTES);
    for i in 0..count {
        if table[i].dest_service_id == dst_service_id && table[i].is_active() {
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

/// Anti-spoofing payload stamper: copies `src_payload` into `dst_buf` and
/// unconditionally overwrites `dst_buf[0..4]` with `authenticated_sender_pid`.
///
/// Rejects `authenticated_sender_pid == 0`, payloads shorter than 4 bytes (which
/// cannot carry a stamped `sender_pid` header), and payloads larger than `dst_buf`.
pub fn stamp_routed_payload(
    authenticated_sender_pid: u32,
    src_payload: &[u8],
    dst_buf: &mut [u8],
) -> Option<usize> {
    if authenticated_sender_pid == 0
        || src_payload.len() < 4
        || src_payload.len() > dst_buf.len()
    {
        return None;
    }
    let len = src_payload.len();
    dst_buf[..len].copy_from_slice(src_payload);
    dst_buf[..4].copy_from_slice(&authenticated_sender_pid.to_le_bytes());
    Some(len)
}

/// Core routing engine parameterized by transport `send_fn(dest_ep, stamped_payload) -> i64`.
///
/// Assumes the caller has already enforced `security_gate::check_route()` for the
/// top-level `(src_pid, dst_endpoint)` request. Broadcast targets are individually
/// verified against ExoCordon before forwarding.
pub fn forward_already_authorized_with<F>(
    src_pid: u32,
    dst_endpoint: u32,
    payload: &[u8],
    mut send_fn: F,
) -> bool
where
    F: FnMut(u32, &[u8]) -> i64,
{
    if src_pid == 0 || dst_endpoint == 0 || payload.len() > syscall_abi::IPC_INLINE_PAYLOAD_SIZE {
        return false;
    }
    let mut stamped = [0u8; syscall_abi::IPC_INLINE_PAYLOAD_SIZE];
    let Some(stamped_len) = stamp_routed_payload(src_pid, payload, &mut stamped) else {
        record_route_stat(dst_endpoint, false, 0);
        return false;
    };
    let stamped_slice = &stamped[..stamped_len];
    let (resolved_hop, policy) =
        resolve_route(dst_endpoint).unwrap_or((dst_endpoint, RoutePolicy::Direct));

    match policy {
        RoutePolicy::Direct | RoutePolicy::Forwarded => {
            let ok = send_fn(resolved_hop, stamped_slice) >= 0;
            record_route_stat(dst_endpoint, ok, stamped_len);
            ok
        }
        RoutePolicy::Broadcast => {
            let mut targets = [0u32; MAX_ROUTES];
            let mut target_count = 0usize;
            {
                let table = ROUTE_TABLE.lock();
                let count = (ROUTE_COUNT.load(Ordering::Acquire) as usize).min(MAX_ROUTES);
                for i in 0..count {
                    if table[i].is_active() {
                        let dest = if table[i].next_hop_pid != 0 {
                            table[i].next_hop_pid
                        } else {
                            table[i].dest_service_id
                        };
                        if dest != 0 && dest != 2 && target_count < MAX_ROUTES {
                            targets[target_count] = dest;
                            target_count += 1;
                        }
                    }
                }
            }

            let Some(src_class) = crate::exocordon::service_id_of(src_pid) else {
                record_route_stat(dst_endpoint, false, 0);
                return false;
            };
            let mut sent = 0u32;
            for &dest in &targets[..target_count] {
                let allowed = crate::exocordon::service_id_of_endpoint(dest)
                    .map(|dc| crate::exocordon::check_ipc_classes(src_class, dc).is_ok())
                    .unwrap_or(false);
                if allowed {
                    let ok = send_fn(dest, stamped_slice) >= 0;
                    record_route_stat(dest, ok, stamped_len);
                    if ok {
                        sent += 1;
                    }
                }
            }
            sent > 0
        }
        RoutePolicy::LoadBalanced => {
            let selected = crate::load_balancer::select_instance_target(dst_endpoint);
            let dest_ep = selected.map(|(_, ep)| ep).unwrap_or(resolved_hop);
            let ok = send_fn(dest_ep, stamped_slice) >= 0;
            if let Some((inst_pid, _)) = selected {
                if ok {
                    crate::load_balancer::record_success(inst_pid);
                } else {
                    crate::load_balancer::record_failure(inst_pid);
                }
            }
            record_route_stat(dst_endpoint, ok, stamped_len);
            ok
        }
    }
}

/// Forwards an IPC message after verifying ExoCordon policy using a custom transport callback.
pub fn forward_message_with_sender<F>(
    src_pid: u32,
    dst_endpoint: u32,
    payload: &[u8],
    payload_len: usize,
    send_fn: F,
) -> bool
where
    F: FnMut(u32, &[u8]) -> i64,
{
    if src_pid == 0
        || payload_len > payload.len()
        || payload_len > syscall_abi::IPC_INLINE_PAYLOAD_SIZE
    {
        return false;
    }
    if apply_policy(src_pid, dst_endpoint).is_none() {
        return false;
    }
    forward_already_authorized_with(src_pid, dst_endpoint, &payload[..payload_len], send_fn)
}

/// Forwards an already-authorized message over `SYS_IPC_SEND` with bounded timeout.
pub fn forward_already_authorized(src_pid: u32, dst_endpoint: u32, payload: &[u8]) -> bool {
    forward_already_authorized_with(src_pid, dst_endpoint, payload, send_ipc_kernel)
}

/// Authorizes via ExoCordon and forwards an IPC message over `SYS_IPC_SEND`.
pub fn forward_message(src_pid: u32, dst_endpoint: u32, payload: &[u8], payload_len: usize) -> bool {
    forward_message_with_sender(src_pid, dst_endpoint, payload, payload_len, send_ipc_kernel)
}

/// Forwards a batch of messages and returns how many succeeded.
pub fn batch_forward(messages: &[(u32, u32, &[u8])]) -> u32 {
    let mut sent = 0u32;
    for &(src_pid, dst_ep, payload) in messages {
        if forward_message(src_pid, dst_ep, payload, payload.len()) {
            sent += 1;
        }
    }
    sent
}

/// Checks whether a route is active and below `DEAD_THRESHOLD` missed heartbeats.
pub fn is_route_alive(dest_service_id: u32) -> bool {
    let table = ROUTE_TABLE.lock();
    let count = (ROUTE_COUNT.load(Ordering::Acquire) as usize).min(MAX_ROUTES);

    for i in 0..count {
        if table[i].dest_service_id == dest_service_id {
            return table[i].is_active()
                && table[i].missed_heartbeats.load(Ordering::Acquire) < DEAD_THRESHOLD;
        }
    }
    false
}

/// Records a successful heartbeat at `now_ns`, enabling heartbeat tracking for the route
/// and reactivating it if it was previously marked `Dead`.
pub fn record_heartbeat_at(service_id: u32, now_ns: u64) {
    let table = ROUTE_TABLE.lock();
    let count = (ROUTE_COUNT.load(Ordering::Acquire) as usize).min(MAX_ROUTES);

    for i in 0..count {
        if table[i].dest_service_id == service_id && table[i].is_occupied() {
            table[i].heartbeat_tracked.store(1, Ordering::Release);
            table[i].missed_heartbeats.store(0, Ordering::Release);
            table[i].last_heartbeat_ns.store(now_ns, Ordering::Release);
            if table[i].is_dead() {
                table[i]
                    .flags
                    .store(RouteFlags::Active as u8, Ordering::Release);
            }
            return;
        }
    }
}

/// Records a successful heartbeat using the monotonic clock.
pub fn record_heartbeat(service_id: u32) {
    record_heartbeat_at(service_id, crate::monotonic_ns());
}

/// Records a missed heartbeat for `service_id`.
pub fn record_missed_heartbeat(service_id: u32) {
    let table = ROUTE_TABLE.lock();
    let count = (ROUTE_COUNT.load(Ordering::Acquire) as usize).min(MAX_ROUTES);

    for i in 0..count {
        if table[i].dest_service_id == service_id && table[i].is_active() {
            let missed = table[i]
                .missed_heartbeats
                .fetch_add(1, Ordering::AcqRel)
                .saturating_add(1);
            if missed >= DEAD_THRESHOLD {
                table[i]
                    .flags
                    .store(RouteFlags::Dead as u8, Ordering::Release);
            }
            return;
        }
    }
}

/// Checks heartbeat-tracked active routes at `now_ns` and transitions expired routes to `Dead`.
///
/// Static well-known routes that have never opted into heartbeats (`heartbeat_tracked == 0`)
/// are not falsely expired.
pub fn check_dead_routes_at(now_ns: u64) -> u32 {
    let mut dead_count = 0u32;
    let table = ROUTE_TABLE.lock();
    let count = (ROUTE_COUNT.load(Ordering::Acquire) as usize).min(MAX_ROUTES);

    for i in 0..count {
        if !table[i].is_active() || table[i].heartbeat_tracked.load(Ordering::Acquire) == 0 {
            continue;
        }
        let last = table[i].last_heartbeat_ns.load(Ordering::Acquire);
        if now_ns.saturating_sub(last) > HEARTBEAT_TIMEOUT_NS {
            let missed = table[i]
                .missed_heartbeats
                .fetch_add(1, Ordering::AcqRel)
                .saturating_add(1);
            if missed >= DEAD_THRESHOLD {
                table[i]
                    .flags
                    .store(RouteFlags::Dead as u8, Ordering::Release);
                dead_count += 1;
            }
        }
    }

    dead_count
}

/// Checks for expired heartbeat-tracked routes using the monotonic clock.
pub fn check_dead_routes() -> u32 {
    check_dead_routes_at(crate::monotonic_ns())
}

/// Routing statistics for a single destination.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouteStats {
    pub messages_routed: u64,
    pub messages_dropped: u64,
    pub bytes_forwarded: u64,
    pub missed_heartbeats: u32,
    pub is_alive: bool,
}

/// Aggregate router telemetry across all entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouterSummary {
    pub active_routes: u32,
    pub dead_routes: u32,
    pub total_routed: u64,
    pub total_dropped: u64,
    pub total_bytes: u64,
}

/// Returns statistics for a route.
pub fn get_route_stats(dest_service_id: u32) -> Option<RouteStats> {
    let table = ROUTE_TABLE.lock();
    let count = (ROUTE_COUNT.load(Ordering::Acquire) as usize).min(MAX_ROUTES);

    for i in 0..count {
        if table[i].dest_service_id == dest_service_id && table[i].is_occupied() {
            return Some(RouteStats {
                messages_routed: table[i].messages_routed.load(Ordering::Acquire),
                messages_dropped: table[i].messages_dropped.load(Ordering::Acquire),
                bytes_forwarded: table[i].bytes_forwarded.load(Ordering::Acquire),
                missed_heartbeats: table[i].missed_heartbeats.load(Ordering::Acquire),
                is_alive: table[i].is_active()
                    && table[i].missed_heartbeats.load(Ordering::Acquire) < DEAD_THRESHOLD,
            });
        }
    }
    None
}

/// Returns aggregate counts across the entire routing table.
pub fn router_stats_summary() -> RouterSummary {
    let table = ROUTE_TABLE.lock();
    let count = (ROUTE_COUNT.load(Ordering::Acquire) as usize).min(MAX_ROUTES);
    let mut active_routes = 0u32;
    let mut dead_routes = 0u32;
    let mut total_routed = 0u64;
    let mut total_dropped = 0u64;
    let mut total_bytes = 0u64;

    for i in 0..count {
        if table[i].is_active() {
            active_routes += 1;
        } else if table[i].is_dead() {
            dead_routes += 1;
        } else {
            continue;
        }
        total_routed = total_routed.saturating_add(table[i].messages_routed.load(Ordering::Relaxed));
        total_dropped =
            total_dropped.saturating_add(table[i].messages_dropped.load(Ordering::Relaxed));
        total_bytes = total_bytes.saturating_add(table[i].bytes_forwarded.load(Ordering::Relaxed));
    }

    RouterSummary {
        active_routes,
        dead_routes,
        total_routed,
        total_dropped,
        total_bytes,
    }
}

/// Initializes the routing table with canonical well-known Stratum 1 endpoint routes
/// aligned with `libs/exo-wire/src/ipc.rs`.
pub fn router_init() {
    let now = crate::monotonic_ns();
    let mut table = ROUTE_TABLE.lock();

    for entry in table.iter_mut() {
        entry.dest_service_id = 0;
        entry.priority = 0;
        entry.next_hop_pid = 0;
        entry.metric = u32::MAX;
        entry
            .flags
            .store(RouteFlags::Inactive as u8, Ordering::Release);
        entry.policy = RoutePolicy::Direct as u8;
        entry.heartbeat_tracked.store(0, Ordering::Release);
        entry.missed_heartbeats.store(0, Ordering::Release);
        entry.last_heartbeat_ns.store(0, Ordering::Release);
        entry.messages_routed.store(0, Ordering::Release);
        entry.messages_dropped.store(0, Ordering::Release);
        entry.bytes_forwarded.store(0, Ordering::Release);
    }

    // Canonical well-known endpoints (libs/exo-wire/src/ipc.rs + Stratum 1 servers).
    let default_routes: [(u32, u8, u32, u32, RoutePolicy); 19] = [
        (1, 10, 0, 1, RoutePolicy::Direct),                                       // init_server
        (2, 20, 0, 1, RoutePolicy::Direct),                                       // ipc_router (self)
        (3, 15, 0, 1, RoutePolicy::Direct),                                       // vfs_server
        (syscall_abi::CRYPTO_SERVER_ENDPOINT as u32, 15, 0, 1, RoutePolicy::Direct),
        (5, 15, 0, 1, RoutePolicy::Direct),                                       // memory_server
        (6, 10, 0, 1, RoutePolicy::Direct),                                       // device_server
        (syscall_abi::NETWORK_SERVER_ENDPOINT as u32, 10, 0, 2, RoutePolicy::Direct),
        (8, 10, 0, 1, RoutePolicy::Direct),                                       // scheduler_server
        (10, 20, 0, 1, RoutePolicy::Direct),                                      // exo_shield
        (syscall_abi::INPUT_SERVER_ENDPOINT as u32, 10, 0, 1, RoutePolicy::Direct),
        (syscall_abi::TTY_SERVER_ENDPOINT as u32, 10, 0, 1, RoutePolicy::Direct),
        (syscall_abi::VIRTIO_DRIVERS_ENDPOINT as u32, 5, 0, 2, RoutePolicy::Direct),
        (syscall_abi::VIRTIO_NET_ENDPOINT as u32, 5, 0, 2, RoutePolicy::Direct),
        (syscall_abi::LOOPBACK_DRIVER_ENDPOINT as u32, 5, 0, 2, RoutePolicy::Direct),
        (syscall_abi::AUDIO_SERVER_ENDPOINT as u32, 5, 0, 2, RoutePolicy::Direct),
        (syscall_abi::PS2_DRIVER_IRQ_CHANNEL as u32, 10, 0, 1, RoutePolicy::Direct),
        (syscall_abi::USB_SERVER_ENDPOINT as u32, 5, 0, 2, RoutePolicy::Direct),
        (syscall_abi::FB_SERVER_ENDPOINT as u32, 15, 0, 1, RoutePolicy::Direct),
        (syscall_abi::E1000_DRIVER_ENDPOINT as u32, 5, 0, 2, RoutePolicy::Direct),
    ];

    for (idx, &(dest, priority, next_hop, metric, policy)) in default_routes.iter().enumerate() {
        if idx >= MAX_ROUTES {
            break;
        }
        table[idx].dest_service_id = dest;
        table[idx].priority = priority;
        table[idx].next_hop_pid = next_hop;
        table[idx].metric = metric;
        table[idx]
            .flags
            .store(RouteFlags::Active as u8, Ordering::Release);
        table[idx].policy = policy as u8;
        table[idx].heartbeat_tracked.store(0, Ordering::Release);
        table[idx].missed_heartbeats.store(0, Ordering::Release);
        table[idx].last_heartbeat_ns.store(now, Ordering::Release);
    }

    ROUTE_COUNT.store(default_routes.len() as u32, Ordering::Release);
}
