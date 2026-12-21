//! # policy — IPC policy enforcement engine
//!
//! Maintains a table of allow/deny rules for IPC communication between
//! PID pairs. The policy evaluation engine checks each IPC request
//! against the table and returns the appropriate action.
//!
//! ## Policy rules
//! Each rule specifies:
//! - Source PID (or wildcard `u32::MAX` = any)
//! - Destination PID (or wildcard `u32::MAX` = any)
//! - Message type filter (or wildcard `u32::MAX` = any)
//! - Action: Allow, Deny, AuditOnly, RateLimit
//! - Priority: higher priority rules override lower ones
//!
//! ## Evaluation order
//! Rules are evaluated from highest to lowest priority. The first
//! matching rule determines the outcome. If no rule matches, the
//! default policy (configurable) is applied.

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use spin::Mutex;

// ── Constants ─────────────────────────────────────────────────────────────────

/// Maximum number of policy entries.
const MAX_POLICY_ENTRIES: usize = 64;

/// Wildcard PID — matches any source or destination.
pub const WILDCARD_PID: u32 = u32::MAX;

/// Wildcard message type — matches any IPC message type.
pub const WILDCARD_MSG_TYPE: u32 = u32::MAX;

/// Default rate limit (messages per second per PID pair).
const DEFAULT_RATE_LIMIT: u32 = 1000;

const KERNEL_PID: u32 = 0;
const INIT_SERVER_PID: u32 = 1;
const IPC_ROUTER_PID: u32 = 2;
// FIX-SHIELD-PID: EXO_SHIELD_PID was 12, which is the value of TTY_SERVER_ENDPOINT.
// ExoShield IPC filtering rules were therefore applied to tty_server
// instead of exo_shield. Fixed to 10 = actual value of EXO_SHIELD_ENDPOINT.
// Exported (pub) so that main.rs evaluates the policy with the same identity as
// the rules installed by policy_init() — otherwise the default Deny applies
// to all requests (since dst matches no rule).
pub const EXO_SHIELD_PID: u32 = 10;

const SCAN_REQUEST: u32 = 0;
const EVENT_REPORT: u32 = 1;
const QUARANTINE_CMD: u32 = 2;
const THREAT_QUERY: u32 = 3;
const POLICY_UPDATE: u32 = 4;
const HEARTBEAT: u32 = 5;
const PMC_ANOMALY_REPORT: u32 = 6;
pub const AUDIT_QUERY: u32 = 7;

// ── Types ─────────────────────────────────────────────────────────────────────

/// Policy action to take when a rule matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PolicyAction {
    /// Allow the IPC message to proceed.
    Allow = 0,
    /// Deny the IPC message — drop silently.
    Deny = 1,
    /// Allow the IPC message but log it for audit.
    AuditOnly = 2,
    /// Allow the IPC message but enforce a rate limit.
    RateLimit = 3,
}

impl PolicyAction {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Allow,
            1 => Self::Deny,
            2 => Self::AuditOnly,
            3 => Self::RateLimit,
            _ => Self::Deny,
        }
    }
}

/// A single IPC policy rule.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PolicyRule {
    /// Source PID (`u32::MAX` = wildcard — matches any source).
    pub src_pid: u32,
    /// Destination PID (`u32::MAX` = wildcard — matches any destination).
    pub dst_pid: u32,
    /// Message type filter (`u32::MAX` = wildcard — matches any message type).
    pub msg_type: u32,
    /// Action to take when this rule matches.
    pub action: u8,
    /// Priority of this rule (0–255, higher = evaluated first).
    pub priority: u8,
    /// Flags: bit 0 = active, bit 1 = bidirectional.
    pub flags: u8,
    /// Rate limit (messages/second) when action = RateLimit.
    pub rate_limit: u8,
    /// Rule ID for management (set on insertion).
    pub rule_id: u32,
}

impl PolicyRule {
    pub const fn empty() -> Self {
        Self {
            src_pid: 0,
            dst_pid: 0,
            msg_type: 0,
            action: PolicyAction::Deny as u8,
            priority: 0,
            flags: 0,
            rate_limit: 0,
            rule_id: 0,
        }
    }
}

impl Default for PolicyRule {
    fn default() -> Self {
        Self::empty()
    }
}

/// Result of policy evaluation.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PolicyEvalResult {
    /// The action determined by policy evaluation.
    pub action: u8,
    /// The rule ID that matched (0 = default policy applied).
    pub matched_rule_id: u32,
    /// Rate limit value if action is RateLimit.
    pub rate_limit: u32,
    /// Whether the message should be audited.
    pub audit: u8,
}

impl Default for PolicyEvalResult {
    fn default() -> Self {
        Self {
            action: PolicyAction::Deny as u8,
            matched_rule_id: 0,
            rate_limit: 0,
            audit: 0,
        }
    }
}

/// Maximum number of tracked rate-limit buckets.
const MAX_RATE_LIMIT_ENTRIES: usize = 64;

/// Rate-limit tracking entry per (src_pid, dst_pid, msg_type) tuple.
#[derive(Clone, Copy)]
struct RateLimitEntry {
    src_pid: u32,
    dst_pid: u32,
    msg_type: u32,
    count: u32,
    window_start: u64,
    active: bool,
}

impl RateLimitEntry {
    const fn new() -> Self {
        Self {
            src_pid: 0,
            dst_pid: 0,
            msg_type: 0,
            count: 0,
            window_start: 0,
            active: false,
        }
    }
}

// ── TSC read ──────────────────────────────────────────────────────────────────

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

// ── Static storage ────────────────────────────────────────────────────────────

/// Policy table — max 64 entries.
static POLICY_TABLE: Mutex<[PolicyRule; MAX_POLICY_ENTRIES]> =
    Mutex::new([PolicyRule::empty(); MAX_POLICY_ENTRIES]);

/// Number of active policy entries.
static POLICY_COUNT: AtomicU32 = AtomicU32::new(0);

/// Next rule ID counter (never returns 0).
static NEXT_RULE_ID: AtomicU32 = AtomicU32::new(1);

/// Default policy action when no rule matches.
static DEFAULT_POLICY: AtomicU8 = AtomicU8::new(PolicyAction::Deny as u8);

/// Rate-limit tracking table (max 64 concurrent (src, dst, msg_type) tuples).
static RATE_LIMIT_TABLE: Mutex<[RateLimitEntry; MAX_RATE_LIMIT_ENTRIES]> =
    Mutex::new([RateLimitEntry::new(); MAX_RATE_LIMIT_ENTRIES]);

/// Statistics.
static TOTAL_EVALUATIONS: AtomicU64 = AtomicU64::new(0);
static ALLOWED_BY_POLICY: AtomicU64 = AtomicU64::new(0);
static DENIED_BY_POLICY: AtomicU64 = AtomicU64::new(0);
static AUDITED_BY_POLICY: AtomicU64 = AtomicU64::new(0);
static RATE_LIMITED: AtomicU64 = AtomicU64::new(0);
static DEFAULT_APPLIED: AtomicU64 = AtomicU64::new(0);

// ── Internal helpers ──────────────────────────────────────────────────────────

/// Check if a rule matches the given (src_pid, dst_pid, msg_type).
fn rule_matches(rule: &PolicyRule, src_pid: u32, dst_pid: u32, msg_type: u32) -> bool {
    // Rule must be active
    if rule.flags & 1 == 0 {
        return false;
    }

    let src_match = rule.src_pid == WILDCARD_PID || rule.src_pid == src_pid;
    let dst_match = rule.dst_pid == WILDCARD_PID || rule.dst_pid == dst_pid;
    let msg_match = rule.msg_type == WILDCARD_MSG_TYPE || rule.msg_type == msg_type;

    if src_match && dst_match && msg_match {
        return true;
    }

    // Check bidirectional flag — if set, also match reversed PID pair
    if rule.flags & 2 != 0 {
        let src_rev = rule.src_pid == WILDCARD_PID || rule.src_pid == dst_pid;
        let dst_rev = rule.dst_pid == WILDCARD_PID || rule.dst_pid == src_pid;
        return src_rev && dst_rev && msg_match;
    }

    false
}

/// Check rate limit for a `(src_pid, dst_pid, msg_type)` tuple.
/// Returns `true` if the rate limit is exceeded.
pub(crate) fn check_rate_limit_for_type(
    src_pid: u32,
    dst_pid: u32,
    msg_type: u32,
    limit: u32,
) -> bool {
    let mut table = RATE_LIMIT_TABLE.lock();
    let now = read_tsc();
    // ~1 second window at 3 GHz
    let window = 3_000_000_000u64;

    for entry in table.iter_mut() {
        if entry.active
            && entry.src_pid == src_pid
            && entry.dst_pid == dst_pid
            && entry.msg_type == msg_type
        {
            let elapsed = now.wrapping_sub(entry.window_start);
            if elapsed > window {
                entry.count = 1;
                entry.window_start = now;
                return false;
            }
            entry.count = entry.count.saturating_add(1);
            return entry.count > limit;
        }
    }

    // Allocate free slot
    for entry in table.iter_mut() {
        if !entry.active {
            *entry = RateLimitEntry {
                src_pid,
                dst_pid,
                msg_type,
                count: 1,
                window_start: now,
                active: true,
            };
            return false;
        }
    }

    // Evict oldest window entry
    let mut oldest_idx = 0usize;
    let mut oldest_age = 0u64;
    for (i, entry) in table.iter().enumerate() {
        let age = now.wrapping_sub(entry.window_start);
        if age >= oldest_age {
            oldest_age = age;
            oldest_idx = i;
        }
    }
    table[oldest_idx] = RateLimitEntry {
        src_pid,
        dst_pid,
        msg_type,
        count: 1,
        window_start: now,
        active: true,
    };
    false
}

/// Allocates a non-zero rule ID without wrapping to 0.
fn next_rule_id() -> u32 {
    loop {
        let cur = NEXT_RULE_ID.load(Ordering::Acquire);
        let id = if cur == 0 { 1 } else { cur };
        let next = if id == u32::MAX { 1 } else { id + 1 };
        if NEXT_RULE_ID
            .compare_exchange(cur, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return id;
        }
    }
}

/// Tie-breaker specificity score (higher = more specific rule).
#[inline]
fn rule_specificity(rule: &PolicyRule) -> u8 {
    let mut spec = 0u8;
    if rule.src_pid != WILDCARD_PID {
        spec += 4;
    }
    if rule.dst_pid != WILDCARD_PID {
        spec += 2;
    }
    if rule.msg_type != WILDCARD_MSG_TYPE {
        spec += 1;
    }
    spec
}

#[inline]
fn rule_outranks(candidate: &PolicyRule, current: &PolicyRule) -> bool {
    if candidate.priority != current.priority {
        return candidate.priority > current.priority;
    }
    let cand_spec = rule_specificity(candidate);
    let curr_spec = rule_specificity(current);
    if cand_spec != curr_spec {
        return cand_spec > curr_spec;
    }
    // Fail-closed tie-breaker: Deny beats non-Deny at equal priority and specificity.
    candidate.action == PolicyAction::Deny as u8 && current.action != PolicyAction::Deny as u8
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Policy table handle — provides a typed interface to the static table.
pub struct PolicyTable;

impl PolicyTable {
    /// Evaluates the policy for the given IPC parameters.
    ///
    /// Scans the rule table from highest to lowest priority and returns
    /// the action of the first matching rule. If no rule matches, the
    /// default policy is applied.
    pub fn evaluate(&self, src_pid: u32, dst_pid: u32, msg_type: u32) -> PolicyEvalResult {
        evaluate_policy(src_pid, dst_pid, msg_type)
    }
}

/// Evaluates the IPC policy for a message from `src_pid` to `dst_pid`
/// with message type `msg_type`.
///
/// The evaluation proceeds as follows:
/// 1. Collect all matching rules
/// 2. Select the one with the highest priority
/// 3. If action is RateLimit, check the rate limit
/// 4. If no rule matches, apply the default policy
pub fn evaluate_policy(src_pid: u32, dst_pid: u32, msg_type: u32) -> PolicyEvalResult {
    TOTAL_EVALUATIONS.fetch_add(1, Ordering::Relaxed);

    // PID 0 is the kernel in Exo-OS, not a wildcard sender.
    if src_pid == KERNEL_PID {
        ALLOWED_BY_POLICY.fetch_add(1, Ordering::Relaxed);
        return PolicyEvalResult {
            action: PolicyAction::Allow as u8,
            matched_rule_id: 0,
            rate_limit: 0,
            audit: 0,
        };
    }

    let best_match: Option<PolicyRule> = {
        let table = POLICY_TABLE.lock();
        let mut best: Option<PolicyRule> = None;

        for rule in table.iter() {
            if rule_matches(rule, src_pid, dst_pid, msg_type) {
                if match best {
                    None => true,
                    Some(ref cur) => rule_outranks(rule, cur),
                } {
                    best = Some(*rule);
                }
            }
        }
        best
    };

    match best_match {
        Some(rule) => {
            let action = PolicyAction::from_u8(rule.action);
            let mut result = PolicyEvalResult {
                action: action as u8,
                matched_rule_id: rule.rule_id,
                rate_limit: 0,
                audit: if matches!(action, PolicyAction::AuditOnly | PolicyAction::RateLimit) {
                    1
                } else {
                    0
                },
            };

            match action {
                PolicyAction::Allow => {
                    ALLOWED_BY_POLICY.fetch_add(1, Ordering::Relaxed);
                }
                PolicyAction::Deny => {
                    DENIED_BY_POLICY.fetch_add(1, Ordering::Relaxed);
                }
                PolicyAction::AuditOnly => {
                    ALLOWED_BY_POLICY.fetch_add(1, Ordering::Relaxed);
                    AUDITED_BY_POLICY.fetch_add(1, Ordering::Relaxed);
                }
                PolicyAction::RateLimit => {
                    let limit = if rule.rate_limit > 0 {
                        (rule.rate_limit as u32).saturating_mul(10)
                    } else {
                        DEFAULT_RATE_LIMIT
                    };
                    result.rate_limit = limit;
                    if check_rate_limit_for_type(src_pid, dst_pid, msg_type, limit) {
                        RATE_LIMITED.fetch_add(1, Ordering::Relaxed);
                        result.action = PolicyAction::Deny as u8;
                        DENIED_BY_POLICY.fetch_add(1, Ordering::Relaxed);
                    } else {
                        ALLOWED_BY_POLICY.fetch_add(1, Ordering::Relaxed);
                        AUDITED_BY_POLICY.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            result
        }
        None => {
            // No matching rule — apply default policy across all PolicyAction variants.
            DEFAULT_APPLIED.fetch_add(1, Ordering::Relaxed);
            let default_action = PolicyAction::from_u8(DEFAULT_POLICY.load(Ordering::Acquire));
            match default_action {
                PolicyAction::Allow => {
                    ALLOWED_BY_POLICY.fetch_add(1, Ordering::Relaxed);
                    PolicyEvalResult {
                        action: PolicyAction::Allow as u8,
                        matched_rule_id: 0,
                        rate_limit: 0,
                        audit: 0,
                    }
                }
                PolicyAction::Deny => {
                    DENIED_BY_POLICY.fetch_add(1, Ordering::Relaxed);
                    PolicyEvalResult {
                        action: PolicyAction::Deny as u8,
                        matched_rule_id: 0,
                        rate_limit: 0,
                        audit: 0,
                    }
                }
                PolicyAction::AuditOnly => {
                    ALLOWED_BY_POLICY.fetch_add(1, Ordering::Relaxed);
                    AUDITED_BY_POLICY.fetch_add(1, Ordering::Relaxed);
                    PolicyEvalResult {
                        action: PolicyAction::AuditOnly as u8,
                        matched_rule_id: 0,
                        rate_limit: 0,
                        audit: 1,
                    }
                }
                PolicyAction::RateLimit => {
                    let limit = DEFAULT_RATE_LIMIT;
                    if check_rate_limit_for_type(src_pid, dst_pid, msg_type, limit) {
                        RATE_LIMITED.fetch_add(1, Ordering::Relaxed);
                        DENIED_BY_POLICY.fetch_add(1, Ordering::Relaxed);
                        PolicyEvalResult {
                            action: PolicyAction::Deny as u8,
                            matched_rule_id: 0,
                            rate_limit: limit,
                            audit: 1,
                        }
                    } else {
                        ALLOWED_BY_POLICY.fetch_add(1, Ordering::Relaxed);
                        AUDITED_BY_POLICY.fetch_add(1, Ordering::Relaxed);
                        PolicyEvalResult {
                            action: PolicyAction::RateLimit as u8,
                            matched_rule_id: 0,
                            rate_limit: limit,
                            audit: 1,
                        }
                    }
                }
            }
        }
    }
}

/// Adds a policy rule to the table.
///
/// Returns the rule ID assigned to the new rule, or 0 if the table is full.
pub fn add_policy(
    src_pid: u32,
    dst_pid: u32,
    msg_type: u32,
    action: PolicyAction,
    priority: u8,
    bidirectional: bool,
    rate_limit: u8,
) -> u32 {
    let rule_id = next_rule_id();
    let mut flags = 1u8; // bit 0 = active
    if bidirectional {
        flags |= 2; // bit 1 = bidirectional
    }

    let rule = PolicyRule {
        src_pid,
        dst_pid,
        msg_type,
        action: action as u8,
        priority,
        flags,
        rate_limit,
        rule_id,
    };

    let mut table = POLICY_TABLE.lock();

    // Find first inactive slot.
    for slot in table.iter_mut() {
        if slot.flags & 1 == 0 {
            *slot = rule;
            let active = table.iter().filter(|r| r.flags & 1 != 0).count() as u32;
            POLICY_COUNT.store(active, Ordering::Release);
            return rule_id;
        }
    }

    // Table full — find lowest-priority rule strictly below `priority` to evict.
    let mut lowest_idx = None;
    let mut lowest_priority = priority;
    for (i, slot) in table.iter().enumerate() {
        if slot.priority < lowest_priority {
            lowest_priority = slot.priority;
            lowest_idx = Some(i);
        }
    }

    if let Some(idx) = lowest_idx {
        table[idx] = rule;
        POLICY_COUNT.store(MAX_POLICY_ENTRIES as u32, Ordering::Release);
        return rule_id;
    }

    // Cannot insert — all rules have higher or equal priority.
    0
}

/// Removes a policy rule by rule ID.
///
/// Returns `true` if the rule was found and deactivated.
pub fn remove_policy(rule_id: u32) -> bool {
    if rule_id == 0 {
        return false;
    }
    let mut table = POLICY_TABLE.lock();

    for i in 0..MAX_POLICY_ENTRIES {
        if (table[i].flags & 1 != 0) && table[i].rule_id == rule_id {
            for j in i..(MAX_POLICY_ENTRIES - 1) {
                table[j] = table[j + 1];
            }
            table[MAX_POLICY_ENTRIES - 1] = PolicyRule::empty();
            let active = table.iter().filter(|r| r.flags & 1 != 0).count() as u32;
            POLICY_COUNT.store(active, Ordering::Release);
            return true;
        }
    }
    false
}

/// Looks up a policy rule by rule ID.
///
/// Returns a copy of the rule if found.
pub fn lookup_policy(rule_id: u32) -> Option<PolicyRule> {
    if rule_id == 0 {
        return None;
    }
    let table = POLICY_TABLE.lock();

    for rule in table.iter() {
        if (rule.flags & 1 != 0) && rule.rule_id == rule_id {
            return Some(*rule);
        }
    }
    None
}

/// Sets the default policy action (applied when no rule matches).
pub fn set_default_policy(action: PolicyAction) {
    DEFAULT_POLICY.store(action as u8, Ordering::Release);
}

/// Gets the current default policy action.
pub fn get_default_policy() -> PolicyAction {
    PolicyAction::from_u8(DEFAULT_POLICY.load(Ordering::Acquire))
}

/// Policy subsystem statistics.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct PolicyStats {
    pub total_evaluations: u64,
    pub allowed: u64,
    pub denied: u64,
    pub audited: u64,
    pub rate_limited: u64,
    pub default_applied: u64,
    pub active_rules: u32,
}

/// Collects policy statistics.
pub fn get_policy_stats() -> PolicyStats {
    PolicyStats {
        total_evaluations: TOTAL_EVALUATIONS.load(Ordering::Relaxed),
        allowed: ALLOWED_BY_POLICY.load(Ordering::Relaxed),
        denied: DENIED_BY_POLICY.load(Ordering::Relaxed),
        audited: AUDITED_BY_POLICY.load(Ordering::Relaxed),
        rate_limited: RATE_LIMITED.load(Ordering::Relaxed),
        default_applied: DEFAULT_APPLIED.load(Ordering::Relaxed),
        active_rules: POLICY_COUNT.load(Ordering::Relaxed),
    }
}

/// Enumerates all active policy rules into a caller-provided buffer.
///
/// Returns the number of rules written.
pub fn enumerate_policies(out: &mut [PolicyRule]) -> usize {
    let table = POLICY_TABLE.lock();
    let mut written = 0usize;

    for rule in table.iter() {
        if written >= out.len() {
            break;
        }
        if rule.flags & 1 != 0 {
            out[written] = *rule;
            written += 1;
        }
    }
    written
}

/// Resets the policy subsystem and installs default rules.
pub fn policy_init() {
    let mut table = POLICY_TABLE.lock();
    for rule in table.iter_mut() {
        *rule = PolicyRule::empty();
    }
    drop(table);

    let mut rate_table = RATE_LIMIT_TABLE.lock();
    for entry in rate_table.iter_mut() {
        *entry = RateLimitEntry::new();
    }
    drop(rate_table);

    POLICY_COUNT.store(0, Ordering::Release);
    NEXT_RULE_ID.store(1, Ordering::Release);
    DEFAULT_POLICY.store(PolicyAction::Deny as u8, Ordering::Release);
    TOTAL_EVALUATIONS.store(0, Ordering::Release);
    ALLOWED_BY_POLICY.store(0, Ordering::Release);
    DENIED_BY_POLICY.store(0, Ordering::Release);
    AUDITED_BY_POLICY.store(0, Ordering::Release);
    RATE_LIMITED.store(0, Ordering::Release);
    DEFAULT_APPLIED.store(0, Ordering::Release);

    // Install default rules for the live exo_shield service PID.
    // Public telemetry paths stay open but audited / rate-limited, while
    // mutating administrative paths are reserved to privileged senders.

    // 1. ipc_router can broker requests to exo_shield.
    add_policy(
        IPC_ROUTER_PID,
        EXO_SHIELD_PID,
        WILDCARD_MSG_TYPE,
        PolicyAction::Allow,
        240,
        false,
        0,
    );

    // 2. init_server is allowed to administer exo_shield directly.
    add_policy(
        INIT_SERVER_PID,
        EXO_SHIELD_PID,
        WILDCARD_MSG_TYPE,
        PolicyAction::Allow,
        230,
        false,
        0,
    );

    // 3. Administrative mutations are denied by default unless a higher
    // priority privileged rule matched first.
    add_policy(
        WILDCARD_PID,
        EXO_SHIELD_PID,
        QUARANTINE_CMD,
        PolicyAction::Deny,
        220,
        false,
        0,
    );
    add_policy(
        WILDCARD_PID,
        EXO_SHIELD_PID,
        POLICY_UPDATE,
        PolicyAction::Deny,
        220,
        false,
        0,
    );

    // 4. Public request classes remain available but throttled and audited.
    add_policy(
        WILDCARD_PID,
        EXO_SHIELD_PID,
        SCAN_REQUEST,
        PolicyAction::RateLimit,
        120,
        false,
        5,
    );
    add_policy(
        WILDCARD_PID,
        EXO_SHIELD_PID,
        EVENT_REPORT,
        PolicyAction::RateLimit,
        120,
        false,
        20,
    );
    add_policy(
        WILDCARD_PID,
        EXO_SHIELD_PID,
        THREAT_QUERY,
        PolicyAction::RateLimit,
        110,
        false,
        5,
    );
    add_policy(
        WILDCARD_PID,
        EXO_SHIELD_PID,
        HEARTBEAT,
        PolicyAction::RateLimit,
        110,
        false,
        1,
    );
    // 5. PMC anomaly telemetry & audit log queries are restricted to privileged senders.
    add_policy(
        WILDCARD_PID,
        EXO_SHIELD_PID,
        PMC_ANOMALY_REPORT,
        PolicyAction::Deny,
        220,
        false,
        0,
    );
    add_policy(
        WILDCARD_PID,
        EXO_SHIELD_PID,
        AUDIT_QUERY,
        PolicyAction::Deny,
        220,
        false,
        0,
    );
}

/// FIX-06: Returns `Some(rule_id)` only if the highest-priority explicit
/// PID-specific rule (matching `src_pid` directly or via the bidirectional
/// flag, excluding `WILDCARD_PID` rules) resolves to `PolicyAction::Deny`.
pub fn explicit_pid_deny_rule(src_pid: u32, dst_pid: u32, msg_type: u32) -> Option<u32> {
    if src_pid == KERNEL_PID {
        return None;
    }
    let table = POLICY_TABLE.lock();
    let mut best: Option<PolicyRule> = None;

    for r in table.iter() {
        if (r.flags & 1) == 0 {
            continue;
        }
        if r.msg_type != WILDCARD_MSG_TYPE && r.msg_type != msg_type {
            continue;
        }
        let fwd_explicit =
            r.src_pid == src_pid && (r.dst_pid == WILDCARD_PID || r.dst_pid == dst_pid);
        let rev_explicit = (r.flags & 2) != 0
            && r.dst_pid == src_pid
            && (r.src_pid == WILDCARD_PID || r.src_pid == dst_pid);
        if !fwd_explicit && !rev_explicit {
            continue;
        }
        if match best {
            None => true,
            Some(ref cur) => rule_outranks(r, cur),
        } {
            best = Some(*r);
        }
    }
    best.and_then(|r| {
        if PolicyAction::from_u8(r.action) == PolicyAction::Deny {
            Some(r.rule_id)
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use spin::Mutex;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn policy_init_targets_actual_exo_shield_pid() {
        let _guard = TEST_LOCK.lock();
        policy_init();

        let live = evaluate_policy(42, EXO_SHIELD_PID, SCAN_REQUEST);
        assert_eq!(PolicyAction::from_u8(live.action), PolicyAction::RateLimit);

        let stale_pid = evaluate_policy(42, 5, SCAN_REQUEST);
        assert_eq!(PolicyAction::from_u8(stale_pid.action), PolicyAction::Deny);
    }

    #[test]
    fn administrative_messages_require_privileged_sender() {
        let _guard = TEST_LOCK.lock();
        policy_init();

        let denied = evaluate_policy(42, EXO_SHIELD_PID, POLICY_UPDATE);
        assert_eq!(PolicyAction::from_u8(denied.action), PolicyAction::Deny);

        let init_allowed = evaluate_policy(INIT_SERVER_PID, EXO_SHIELD_PID, QUARANTINE_CMD);
        assert_eq!(
            PolicyAction::from_u8(init_allowed.action),
            PolicyAction::Allow
        );

        let router_allowed = evaluate_policy(IPC_ROUTER_PID, EXO_SHIELD_PID, POLICY_UPDATE);
        assert_eq!(
            PolicyAction::from_u8(router_allowed.action),
            PolicyAction::Allow
        );
    }

    #[test]
    fn heartbeat_is_rate_limited_for_public_senders() {
        let _guard = TEST_LOCK.lock();
        policy_init();

        let eval = evaluate_policy(77, EXO_SHIELD_PID, HEARTBEAT);
        assert_eq!(PolicyAction::from_u8(eval.action), PolicyAction::RateLimit);
        assert_eq!(eval.rate_limit, 10);
        assert_eq!(eval.audit, 1);
    }
}
