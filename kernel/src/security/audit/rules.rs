// kernel/src/security/audit/rules.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Audit Rules — Audit filtering and triggering rules
// ═══════════════════════════════════════════════════════════════════════════════
//
// Architecture:
//   • Set of 64 rules maximum (fixed size, no allocation)
//   • Each rule filters by: pid, uid, syscall_nr, category, outcome
//   • Rules are evaluated in priority order (0 = highest priority)
//   • A rule can trigger: LOG, ALERT, KILL, DENY
//
// RULE ARULE-01: Evaluation order is deterministic (increasing index).
// RULE ARULE-02: No rule can disable SecurityViolation.
// ═══════════════════════════════════════════════════════════════════════════════

use super::logger::AuditCategory;
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Rule action
// ─────────────────────────────────────────────────────────────────────────────

/// Action triggered by an audit rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RuleAction {
    /// Do nothing (suppression rule).
    Skip = 0,
    /// Record the event.
    Log = 1,
    /// Record and generate an alert.
    Alert = 2,
    /// Deny operation.
    Deny = 3,
    /// Kill process.
    Kill = 4,
}

// ─────────────────────────────────────────────────────────────────────────────
// AuditRule — Individual rule
// ─────────────────────────────────────────────────────────────────────────────

/// Individual audit rule.
///
/// All `Option::None` fields mean "match all" for that criterion.
#[derive(Clone, Copy)]
pub struct AuditRule {
    /// PID to monitor (None = all PIDs).
    pub pid: Option<u32>,
    /// UID to monitor (None = all UIDs).
    pub uid: Option<u32>,
    /// Syscall number (None = all syscalls).
    pub syscall_nr: Option<u32>,
    /// Category (None = all).
    pub category: Option<AuditCategory>,
    /// Applies only to given outcomes (bitmask over AuditOutcome u8).
    /// 0xFF = all.
    pub outcome_mask: u8,
    /// Action to trigger if rule matches.
    pub action: RuleAction,
    /// Is the rule active?
    pub enabled: bool,
    /// Priority (0 = highest).
    pub priority: u8,
    /// Match counter.
    pub match_count: u64,
}

impl AuditRule {
    pub const fn new_log_all() -> Self {
        Self {
            pid: None,
            uid: None,
            syscall_nr: None,
            category: None,
            outcome_mask: 0xFF,
            action: RuleAction::Log,
            enabled: true,
            priority: 128,
            match_count: 0,
        }
    }

    pub const fn new_deny_pid(pid: u32) -> Self {
        Self {
            pid: Some(pid),
            uid: None,
            syscall_nr: None,
            category: None,
            outcome_mask: 0xFF,
            action: RuleAction::Deny,
            enabled: true,
            priority: 10,
            match_count: 0,
        }
    }

    pub const fn new_alert_uid(uid: u32) -> Self {
        Self {
            pid: None,
            uid: Some(uid),
            syscall_nr: None,
            category: None,
            outcome_mask: 0xFF,
            action: RuleAction::Alert,
            enabled: true,
            priority: 20,
            match_count: 0,
        }
    }

    pub const fn new_log_syscall(nr: u32) -> Self {
        Self {
            pid: None,
            uid: None,
            syscall_nr: Some(nr),
            category: None,
            outcome_mask: 0xFF,
            action: RuleAction::Log,
            enabled: true,
            priority: 50,
            match_count: 0,
        }
    }

    /// FIX-09: Default deny rule for sensitive syscalls (e.g. `SYS_PTRACE`).
    pub const fn new_deny_syscall(nr: u32) -> Self {
        Self {
            pid: None,
            uid: None,
            syscall_nr: Some(nr),
            category: None,
            outcome_mask: 0xFF,
            action: RuleAction::Deny,
            enabled: true,
            priority: 5,
            match_count: 0,
        }
    }

    /// Tests if this rule applies to described event.
    pub fn matches(
        &self,
        pid: u32,
        uid: u32,
        syscall_nr: u32,
        category: AuditCategory,
        outcome: u8,
    ) -> bool {
        if !self.enabled {
            return false;
        }
        // RULE ARULE-02: SecurityViolation cannot be suppressed
        if category == AuditCategory::SecurityViolation && self.action == RuleAction::Skip {
            return false;
        }
        if let Some(p) = self.pid {
            if p != pid {
                return false;
            }
        }
        if let Some(u) = self.uid {
            if u != uid {
                return false;
            }
        }
        if let Some(s) = self.syscall_nr {
            if s != syscall_nr {
                return false;
            }
        }
        if let Some(c) = self.category {
            if c as u8 != category as u8 {
                return false;
            }
        }
        if self.outcome_mask != 0xFF && (self.outcome_mask & (1u8 << outcome)) == 0 {
            return false;
        }
        true
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// RuleSet — Rule collection
// ─────────────────────────────────────────────────────────────────────────────

const MAX_RULES: usize = 64;
const NONE_RULE: Option<AuditRule> = None;

pub struct RuleSet {
    rules: [Option<AuditRule>; MAX_RULES],
    count: usize,
    /// No rule from this place on: every system call reads the ones before.
    end: usize,
}

impl RuleSet {
    pub const fn new() -> Self {
        Self {
            rules: [NONE_RULE; MAX_RULES],
            count: 0,
            end: 0,
        }
    }

    /// Adds a rule to RuleSet.
    ///
    /// Returns rule index or `Err` if set is full.
    pub fn add_rule(&mut self, rule: AuditRule) -> Result<usize, ()> {
        if self.count >= MAX_RULES {
            return Err(());
        }
        // Find first free slot
        for i in 0..MAX_RULES {
            if self.rules[i].is_none() {
                self.rules[i] = Some(rule);
                self.count += 1;
                self.end = self.end.max(i + 1);
                return Ok(i);
            }
        }
        Err(())
    }

    /// Removes rule at index `idx`.
    pub fn remove_rule(&mut self, idx: usize) -> bool {
        if idx >= MAX_RULES || self.rules[idx].is_none() {
            return false;
        }
        self.rules[idx] = None;
        if self.count > 0 {
            self.count -= 1;
        }
        self.end = self.rules.iter().rposition(Option::is_some).map_or(0, |last| last + 1);
        true
    }

    /// Enables or disables rule at `idx`.
    pub fn set_enabled(&mut self, idx: usize, enabled: bool) -> bool {
        if let Some(r) = &mut self.rules[idx] {
            r.enabled = enabled;
            true
        } else {
            false
        }
    }

    /// Evaluates all rules against an event.
    ///
    /// RULE ARULE-01: Evaluation in ascending index order, first matching rule takes precedence.
    ///
    /// Returns `(action, rule_index)` or `(Log, usize::MAX)` if no rule matches.
    pub fn evaluate(
        &mut self,
        pid: u32,
        uid: u32,
        syscall_nr: u32,
        category: AuditCategory,
        outcome: u8,
    ) -> (RuleAction, usize) {
        // Sort by priority (find matching rule with highest priority)
        let mut best_priority = u8::MAX;
        let mut best_action = RuleAction::Log;
        let mut best_idx = usize::MAX;

        for (i, rule) in self.rules[..self.end].iter().enumerate() {
            if let Some(r) = rule {
                if r.matches(pid, uid, syscall_nr, category, outcome) {
                    if r.priority < best_priority {
                        best_priority = r.priority;
                        best_action = r.action;
                        best_idx = i;
                    }
                }
            }
        }

        // Increment match counter of winning rule
        if best_idx < MAX_RULES {
            if let Some(r) = &mut self.rules[best_idx] {
                r.match_count = r.match_count.wrapping_add(1);
            }
        }

        (best_action, best_idx)
    }

    pub fn count(&self) -> usize {
        self.count
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Global rule set
// ─────────────────────────────────────────────────────────────────────────────

static GLOBAL_RULES: spin::Mutex<RuleSet> = spin::Mutex::new(RuleSet::new());
static RULE_EVALS: AtomicU64 = AtomicU64::new(0);
static RULE_MATCHES: AtomicU64 = AtomicU64::new(0);

// ─────────────────────────────────────────────────────────────────────────────
// Public API
// ─────────────────────────────────────────────────────────────────────────────

/// Adds a global rule.
pub fn add_global_rule(rule: AuditRule) -> Result<usize, ()> {
    GLOBAL_RULES.lock().add_rule(rule)
}

/// Removes a global rule.
pub fn remove_global_rule(idx: usize) -> bool {
    GLOBAL_RULES.lock().remove_rule(idx)
}

/// Evaluates global rules against an event.
pub fn evaluate_global(
    pid: u32,
    uid: u32,
    syscall_nr: u32,
    category: AuditCategory,
    outcome: u8,
) -> RuleAction {
    RULE_EVALS.fetch_add(1, Ordering::Relaxed);
    let (action, idx) = GLOBAL_RULES
        .lock()
        .evaluate(pid, uid, syscall_nr, category, outcome);
    if idx != usize::MAX {
        RULE_MATCHES.fetch_add(1, Ordering::Relaxed);
    }
    action
}

#[derive(Debug, Clone, Copy)]
pub struct RuleStats {
    pub evaluations: u64,
    pub matches: u64,
    pub rule_count: usize,
}

pub fn rule_stats() -> RuleStats {
    RuleStats {
        evaluations: RULE_EVALS.load(Ordering::Relaxed),
        matches: RULE_MATCHES.load(Ordering::Relaxed),
        rule_count: GLOBAL_RULES.lock().count(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rule that wins, as the definition says: all the places are read.
    fn by_definition(set: &RuleSet, pid: u32, uid: u32, nr: u32) -> RuleAction {
        let matching = set.rules.iter().flatten().filter(|rule| rule.matches(pid, uid, nr, AuditCategory::Syscall, 0));
        // `min_by_key` gives the first of the equal ones, and a rule of priority 255 never wins.
        matching.min_by_key(|rule| rule.priority).filter(|rule| rule.priority < u8::MAX).map_or(RuleAction::Log, |rule| rule.action)
    }

    /// Rules come and go anywhere, and none is ever forgotten.
    #[test]
    fn no_rule_is_forgotten() {
        let mut set = RuleSet::new();
        let mut random = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = |below: u64| {
            random = random.wrapping_mul(0xD1B5_4A32_D192_ED03).rotate_left(23);
            (random >> 8) % below
        };
        let mut denied = 0;
        for _ in 0..20_000 {
            if next(3) == 0 {
                set.remove_rule(next(70) as usize);
            } else {
                let mut rule = match next(4) {
                    0 => AuditRule::new_deny_pid(next(4) as u32),
                    1 => AuditRule::new_alert_uid(next(4) as u32),
                    2 => AuditRule::new_deny_syscall(next(4) as u32),
                    _ => AuditRule::new_log_all(),
                };
                rule.priority = next(256) as u8;
                let _ = set.add_rule(rule);
            }
            assert_eq!(set.count(), set.rules.iter().flatten().count());
            let (pid, uid, nr) = (next(5) as u32, next(5) as u32, next(5) as u32);
            let expected = by_definition(&set, pid, uid, nr);
            assert_eq!(set.evaluate(pid, uid, nr, AuditCategory::Syscall, 0).0, expected);
            denied += usize::from(expected == RuleAction::Deny);
        }
        assert!(denied > 1000);
    }

    #[test]
    fn the_last_place_counts() {
        let mut set = RuleSet::new();
        for _ in 0..MAX_RULES - 1 {
            set.add_rule(AuditRule::new_log_all()).unwrap();
        }
        let last = set.add_rule(AuditRule::new_deny_syscall(101)).unwrap();
        assert!(set.add_rule(AuditRule::new_log_all()).is_err());
        (0..last).for_each(|i| assert!(set.remove_rule(i)));
        assert_eq!(set.evaluate(1, 1, 101, AuditCategory::Syscall, 0).0, RuleAction::Deny);
        assert!(set.remove_rule(last) && !set.remove_rule(last));
        assert_eq!(set.evaluate(1, 1, 101, AuditCategory::Syscall, 0), (RuleAction::Log, usize::MAX));
    }
}
