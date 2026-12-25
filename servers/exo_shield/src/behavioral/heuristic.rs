//! # Heuristic Analysis — Heuristic analysis with detection rules
//!
//! Heuristic analysis system based on detection rules with a
//! weighted scoring system. Each rule contributes to an overall
//! per-process threat score.
//!
//! ## Features
//! - Configurable heuristic rules (max 64)
//! - Detection by behavior patterns
//! - Scoring weighted by severity and confidence
//! - Configurable alert thresholds
//!
//! ## Rules
//! - NS-01: core::sync::atomic + spin only, no heap
//! - Zero stubs, zero TODOs, zero placeholders

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

// ── Constants ────────────────────────────────────────────────────────────────

/// Maximum number of heuristic rules.
pub const MAX_HEURISTIC_RULES: usize = 64;

/// Maximum number of process scores.
pub const MAX_PROCESS_SCORES: usize = 32;

/// Maximum score (cap).
pub const MAX_HEURISTIC_SCORE: u32 = 1000;

/// Maximum rule name size.
pub const RULE_NAME_SIZE: usize = 24;

/// Maximum behavior pattern size.
pub const BEHAVIOR_PATTERN_SIZE: usize = 16;

/// Sentinel metric index indicating a pattern-only rule (no metric check).
pub const METRIC_INDEX_NONE: u8 = u8::MAX;

// ── Behavior type ────────────────────────────────────────────────────────────

/// Type of behavior detectable by heuristics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum BehaviorType {
    /// Unusual system call.
    SyscallAnomaly = 0,
    /// Suspicious memory access.
    MemoryAnomaly = 1,
    /// Abnormal network activity.
    NetworkAnomaly = 2,
    /// Suspicious IPC pattern.
    IpcAnomaly = 3,
    /// Suspicious file access.
    FileAccessAnomaly = 4,
    /// Privilege escalation.
    PrivilegeEscalation = 5,
    /// Suspicious code execution.
    CodeExecution = 6,
    /// Persistence (auto-start, etc.).
    Persistence = 7,
    /// Data exfiltration.
    DataExfiltration = 8,
    /// Custom behavior.
    Custom = 9,
}

impl BehaviorType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(BehaviorType::SyscallAnomaly),
            1 => Some(BehaviorType::MemoryAnomaly),
            2 => Some(BehaviorType::NetworkAnomaly),
            3 => Some(BehaviorType::IpcAnomaly),
            4 => Some(BehaviorType::FileAccessAnomaly),
            5 => Some(BehaviorType::PrivilegeEscalation),
            6 => Some(BehaviorType::CodeExecution),
            7 => Some(BehaviorType::Persistence),
            8 => Some(BehaviorType::DataExfiltration),
            9 => Some(BehaviorType::Custom),
            _ => None,
        }
    }
}

// ── Comparison operator ──────────────────────────────────────────────────────

/// Comparison operator for heuristic conditions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum CompareOp {
    Eq = 0,      // ==
    Ne = 1,      // !=
    Gt = 2,      // >
    Ge = 3,      // >=
    Lt = 4,      // <
    Le = 5,      // <=
    Between = 6, // min <= x <= max
}

impl CompareOp {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(CompareOp::Eq),
            1 => Some(CompareOp::Ne),
            2 => Some(CompareOp::Gt),
            3 => Some(CompareOp::Ge),
            4 => Some(CompareOp::Lt),
            5 => Some(CompareOp::Le),
            6 => Some(CompareOp::Between),
            _ => None,
        }
    }

    /// Evaluates the comparison.
    pub fn evaluate(&self, value: u64, threshold: u64, upper: u64) -> bool {
        match self {
            CompareOp::Eq => value == threshold,
            CompareOp::Ne => value != threshold,
            CompareOp::Gt => value > threshold,
            CompareOp::Ge => value >= threshold,
            CompareOp::Lt => value < threshold,
            CompareOp::Le => value <= threshold,
            CompareOp::Between => value >= threshold && value <= upper,
        }
    }
}

// ── Heuristic rule ───────────────────────────────────────────────────────────

/// A heuristic detection rule.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HeuristicRule {
    /// Rule name.
    pub name: [u8; RULE_NAME_SIZE],
    /// Behavior type.
    pub behavior_type: BehaviorType,
    /// Comparison operator.
    pub op: CompareOp,
    /// Metric to test (index into the process profile).
    pub metric_index: u8,
    /// Trigger threshold.
    pub threshold: u64,
    /// Upper bound (for Between).
    pub upper_bound: u64,
    /// Rule weight in the score (1..=100).
    pub weight: u8,
    /// Rule confidence (1..=100, 100 = absolute certainty).
    pub confidence: u8,
    /// Score added when the rule triggers (1..=100).
    pub score_contribution: u8,
    /// Behavior pattern (bytes to match).
    pub pattern: [u8; BEHAVIOR_PATTERN_SIZE],
    /// Pattern length.
    pub pattern_len: u8,
    /// Whether the rule is enabled.
    pub enabled: bool,
    /// Reserved.
    _reserved: [u8; 2],
}

impl HeuristicRule {
    pub const fn empty() -> Self {
        Self {
            name: [0u8; RULE_NAME_SIZE],
            behavior_type: BehaviorType::Custom,
            op: CompareOp::Eq,
            metric_index: 0,
            threshold: 0,
            upper_bound: 0,
            weight: 0,
            confidence: 0,
            score_contribution: 0,
            pattern: [0u8; BEHAVIOR_PATTERN_SIZE],
            pattern_len: 0,
            enabled: false,
            _reserved: [0; 2],
        }
    }

    /// Creates a new heuristic rule.
    pub fn new(
        name: &[u8],
        behavior_type: BehaviorType,
        op: CompareOp,
        metric_index: u8,
        threshold: u64,
        weight: u8,
        confidence: u8,
        score_contribution: u8,
    ) -> Self {
        let mut name_buf = [0u8; RULE_NAME_SIZE];
        let len = name.len().min(RULE_NAME_SIZE - 1);
        name_buf[..len].copy_from_slice(&name[..len]);
        Self {
            name: name_buf,
            behavior_type,
            op,
            metric_index,
            threshold,
            upper_bound: 0,
            weight: weight.min(100).max(1),
            confidence: confidence.min(100).max(1),
            score_contribution: score_contribution.min(100),
            pattern: [0u8; BEHAVIOR_PATTERN_SIZE],
            pattern_len: 0,
            enabled: true,
            _reserved: [0; 2],
        }
    }

    /// Sets the behavior pattern.
    pub fn set_pattern(&mut self, pattern: &[u8]) {
        let len = pattern.len().min(BEHAVIOR_PATTERN_SIZE);
        self.pattern[..len].copy_from_slice(&pattern[..len]);
        self.pattern_len = len as u8;
    }

    /// Sets the upper bound (for Between).
    pub fn set_upper_bound(&mut self, upper: u64) {
        self.upper_bound = upper;
        self.op = CompareOp::Between;
    }

    /// Evaluates the rule against a metric value.
    pub fn evaluate_metric(&self, value: u64) -> bool {
        if !self.enabled {
            return false;
        }
        self.op.evaluate(value, self.threshold, self.upper_bound)
    }

    /// Evaluates the rule against a data buffer (pattern matching).
    pub fn evaluate_pattern(&self, data: &[u8]) -> bool {
        if !self.enabled || self.pattern_len == 0 {
            return false;
        }
        let plen = (self.pattern_len as usize).min(BEHAVIOR_PATTERN_SIZE);
        if plen > data.len() {
            return false;
        }
        // Subsequence search
        let search_limit = data.len() - plen + 1;
        for pos in 0..search_limit {
            if data[pos..pos + plen] == self.pattern[..plen] {
                return true;
            }
        }
        false
    }

    /// Returns `true` if this rule should skip metric evaluation and rely solely on pattern matching.
    #[inline]
    fn is_pattern_only(&self) -> bool {
        self.pattern_len > 0
            && (self.metric_index == METRIC_INDEX_NONE
                || (self.op == CompareOp::Eq && self.threshold == 0 && self.upper_bound == 0))
    }

    /// Computes the weighted score when the rule triggers.
    pub fn weighted_score(&self) -> u32 {
        let weight = self.weight as u32;
        let confidence = self.confidence as u32;
        let contribution = self.score_contribution as u32;
        // Score = contribution × (weight / 100) × (confidence / 100)
        (contribution * weight * confidence) / 10000
    }

    /// Returns the name as a slice.
    pub fn name_slice(&self) -> &[u8] {
        let mut len = 0usize;
        while len < RULE_NAME_SIZE && self.name[len] != 0 {
            len += 1;
        }
        &self.name[..len]
    }
}

// ── Process score ────────────────────────────────────────────────────────────

/// Threat score of a process, accumulated by heuristic rules.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ProcessScore {
    /// Process PID.
    pub pid: u32,
    /// Cumulative threat score.
    pub score: u32,
    /// Number of triggered rules.
    pub rules_triggered: u32,
    /// Timestamp of the last trigger.
    pub last_trigger_tsc: u64,
    /// Most frequent behavior types (top 4).
    pub top_behaviors: [BehaviorType; 4],
    /// Counter per behavior type.
    pub behavior_counts: [u32; 10],
    /// Whether the score is valid.
    pub valid: bool,
}

impl ProcessScore {
    pub const fn empty() -> Self {
        Self {
            pid: 0,
            score: 0,
            rules_triggered: 0,
            last_trigger_tsc: 0,
            top_behaviors: [BehaviorType::Custom; 4],
            behavior_counts: [0; 10],
            valid: false,
        }
    }
}

// ── Heuristic analysis result ────────────────────────────────────────────────

/// Result of heuristic analysis for a process.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct HeuristicResult {
    /// Process PID.
    pub pid: u32,
    /// Total score.
    pub total_score: u32,
    /// Threat level (0..=4).
    pub threat_level: u8,
    /// Number of triggered rules.
    pub triggered_count: u32,
    /// List of triggered rule indices (max 16).
    pub triggered_rules: [usize; 16],
    /// Timestamp.
    pub timestamp_tsc: u64,
}

impl HeuristicResult {
    pub const fn empty() -> Self {
        Self {
            pid: 0,
            total_score: 0,
            threat_level: 0,
            triggered_count: 0,
            triggered_rules: [0; 16],
            timestamp_tsc: 0,
        }
    }
}

// ── Heuristic engine ─────────────────────────────────────────────────────────

static HEURISTIC_ENGINE: Mutex<HeuristicEngineInner> = Mutex::new(HeuristicEngineInner::new());

static RULE_COUNT: AtomicU32 = AtomicU32::new(0);
static TOTAL_EVALUATIONS: AtomicU64 = AtomicU64::new(0);
static TOTAL_TRIGGERS: AtomicU64 = AtomicU64::new(0);

struct HeuristicEngineInner {
    rules: [HeuristicRule; MAX_HEURISTIC_RULES],
    rule_count: usize,
    process_scores: [ProcessScore; MAX_PROCESS_SCORES],
    score_count: usize,
}

impl HeuristicEngineInner {
    const fn new() -> Self {
        Self {
            rules: [HeuristicRule::empty(); MAX_HEURISTIC_RULES],
            rule_count: 0,
            process_scores: [ProcessScore::empty(); MAX_PROCESS_SCORES],
            score_count: 0,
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

fn sync_heuristic_rule_count(engine: &HeuristicEngineInner) {
    let mut active = 0u32;
    for i in 0..engine.rule_count.min(MAX_HEURISTIC_RULES) {
        if engine.rules[i].enabled && engine.rules[i].weight > 0 {
            active += 1;
        }
    }
    RULE_COUNT.store(active, Ordering::Release);
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Adds a heuristic rule to the engine.
///
/// # Returns
/// - The rule index on success, or MAX_HEURISTIC_RULES if full.
pub fn add_rule(rule: &HeuristicRule) -> usize {
    let mut engine = HEURISTIC_ENGINE.lock();

    // Reuse an empty (removed) slot only — never clobber a disabled rule.
    for i in 0..engine.rule_count {
        if !engine.rules[i].enabled && engine.rules[i].weight == 0 {
            engine.rules[i] = *rule;
            sync_heuristic_rule_count(&engine);
            return i;
        }
    }

    if engine.rule_count >= MAX_HEURISTIC_RULES {
        return MAX_HEURISTIC_RULES;
    }

    let idx = engine.rule_count;
    engine.rules[idx] = *rule;
    engine.rule_count += 1;
    sync_heuristic_rule_count(&engine);
    idx
}

/// Removes a rule by index.
pub fn remove_rule(index: usize) -> bool {
    if index >= MAX_HEURISTIC_RULES {
        return false;
    }
    let mut engine = HEURISTIC_ENGINE.lock();
    if index >= engine.rule_count {
        return false;
    }
    if !engine.rules[index].enabled && engine.rules[index].weight == 0 {
        return false;
    }
    engine.rules[index] = HeuristicRule::empty();
    sync_heuristic_rule_count(&engine);
    true
}

/// Enables a rule by index (idempotent — does not inflate RULE_COUNT on repeat calls).
pub fn enable_rule(index: usize) -> bool {
    let mut engine = HEURISTIC_ENGINE.lock();
    if index >= engine.rule_count || engine.rules[index].weight == 0 {
        return false;
    }
    engine.rules[index].enabled = true;
    sync_heuristic_rule_count(&engine);
    true
}

/// Disables a rule by index (idempotent — does not underflow RULE_COUNT on repeat calls).
pub fn disable_rule(index: usize) -> bool {
    let mut engine = HEURISTIC_ENGINE.lock();
    if index >= engine.rule_count || engine.rules[index].weight == 0 {
        return false;
    }
    engine.rules[index].enabled = false;
    sync_heuristic_rule_count(&engine);
    true
}

/// Finds or creates a score slot for a PID.
fn find_or_create_score(engine: &mut HeuristicEngineInner, pid: u32) -> Option<usize> {
    // Look for an existing slot
    for i in 0..engine.score_count {
        if engine.process_scores[i].valid && engine.process_scores[i].pid == pid {
            return Some(i);
        }
    }

    // Look for a free slot
    for i in 0..engine.score_count {
        if !engine.process_scores[i].valid {
            engine.process_scores[i] = ProcessScore {
                pid,
                valid: true,
                ..ProcessScore::empty()
            };
            return Some(i);
        }
    }

    // Create a new slot
    if engine.score_count < MAX_PROCESS_SCORES {
        let idx = engine.score_count;
        engine.process_scores[idx] = ProcessScore {
            pid,
            valid: true,
            ..ProcessScore::empty()
        };
        engine.score_count += 1;
        return Some(idx);
    }

    // Reuse the slot with the lowest score
    let mut min_score = u32::MAX;
    let mut min_idx = 0;
    for i in 0..engine.score_count {
        if engine.process_scores[i].score < min_score {
            min_score = engine.process_scores[i].score;
            min_idx = i;
        }
    }
    engine.process_scores[min_idx] = ProcessScore {
        pid,
        valid: true,
        ..ProcessScore::empty()
    };
    Some(min_idx)
}

/// Evaluates heuristic rules for a process.
///
/// # Arguments
/// - `pid`: process PID.
/// - `metrics`: process metric values (indexed by metric_index).
/// - `data`: raw data for pattern matching.
///
/// # Returns
/// A `HeuristicResult` with triggered rules and score.
pub fn evaluate(pid: u32, metrics: &[u64], data: &[u8]) -> HeuristicResult {
    let mut engine = HEURISTIC_ENGINE.lock();
    TOTAL_EVALUATIONS.fetch_add(1, Ordering::Relaxed);

    let mut result = HeuristicResult::empty();
    result.pid = pid;
    result.timestamp_tsc = read_tsc();

    let score_idx = find_or_create_score(&mut engine, pid);
    let mut total_score = 0u32;

    for i in 0..engine.rule_count {
        let rule = engine.rules[i];
        if !rule.enabled {
            continue;
        }

        let mut triggered = false;

        // Metric evaluation (skipped for pattern-only rules so metrics[0] == 0 cannot false-trigger).
        if !rule.is_pattern_only() {
            let metric_idx = rule.metric_index as usize;
            if metric_idx < metrics.len() {
                triggered = rule.evaluate_metric(metrics[metric_idx]);
            }
        }

        // Pattern evaluation (if not already triggered by metric)
        if !triggered && rule.pattern_len > 0 && !data.is_empty() {
            triggered = rule.evaluate_pattern(data);
        }

        if triggered {
            let weighted = rule.weighted_score();
            total_score = total_score.saturating_add(weighted);

            if result.triggered_count < 16 {
                result.triggered_rules[result.triggered_count as usize] = i;
            }
            result.triggered_count += 1;

            // Update process score
            if let Some(sidx) = score_idx {
                let pscore = &mut engine.process_scores[sidx];
                pscore.score = pscore.score.saturating_add(weighted);
                pscore.rules_triggered += 1;
                pscore.last_trigger_tsc = read_tsc();

                // Counter per behavior type
                let bt_idx = rule.behavior_type as usize;
                if bt_idx < 10 {
                    pscore.behavior_counts[bt_idx] += 1;
                    let behavior_counts = pscore.behavior_counts;

                    // Update top 4 (sorted by count)
                    update_top_behaviors(&mut pscore.top_behaviors, &behavior_counts);
                }
            }

            TOTAL_TRIGGERS.fetch_add(1, Ordering::Relaxed);
        }
    }

    // Cap the score
    total_score = total_score.min(MAX_HEURISTIC_SCORE);
    result.total_score = total_score;

    // Determine threat level
    result.threat_level = if total_score >= 800 {
        4 // Critical
    } else if total_score >= 500 {
        3 // High
    } else if total_score >= 200 {
        2 // Medium
    } else if total_score >= 50 {
        1 // Low
    } else {
        0 // Negligible
    };

    // Update process score with the cap
    if let Some(sidx) = score_idx {
        engine.process_scores[sidx].score =
            engine.process_scores[sidx].score.min(MAX_HEURISTIC_SCORE);
    }

    result
}

/// Updates the top 4 behavior types.
fn update_top_behaviors(top: &mut [BehaviorType; 4], counts: &[u32; 10]) {
    // Simple selection sort (4 elements only)
    let mut indices = [0usize, 1, 2, 3, 4, 5, 6, 7, 8, 9];

    // Partial bubble sort (top 4)
    for i in 0..4 {
        for j in i + 1..10 {
            if counts[indices[j]] > counts[indices[i]] {
                let tmp = indices[i];
                indices[i] = indices[j];
                indices[j] = tmp;
            }
        }
    }

    for i in 0..4 {
        top[i] = BehaviorType::from_u8(indices[i] as u8).unwrap_or(BehaviorType::Custom);
    }
}

/// Evaluates a single rule against a value.
///
/// # Returns
/// - The weighted score if triggered, 0 otherwise.
pub fn evaluate_single_rule(rule_index: usize, value: u64, data: &[u8]) -> u32 {
    let engine = HEURISTIC_ENGINE.lock();
    if rule_index >= engine.rule_count {
        return 0;
    }
    let rule = &engine.rules[rule_index];
    if !rule.enabled {
        return 0;
    }

    let mut triggered = if rule.is_pattern_only() {
        false
    } else {
        rule.evaluate_metric(value)
    };

    if !triggered && rule.pattern_len > 0 && !data.is_empty() {
        triggered = rule.evaluate_pattern(data);
    }

    if triggered {
        rule.weighted_score()
    } else {
        0
    }
}

/// Returns the score of a process.
pub fn get_process_score(pid: u32) -> Option<ProcessScore> {
    let engine = HEURISTIC_ENGINE.lock();
    for i in 0..engine.score_count {
        if engine.process_scores[i].valid && engine.process_scores[i].pid == pid {
            return Some(engine.process_scores[i]);
        }
    }
    None
}

/// Gives back the place of a process that has ended.
pub fn remove_process_score(pid: u32) {
    let mut engine = HEURISTIC_ENGINE.lock();
    let count = engine.score_count;
    for score in engine.process_scores[..count].iter_mut().filter(|score| score.valid && score.pid == pid) {
        *score = ProcessScore::empty();
    }
}

/// Resets the score of a process.
pub fn reset_process_score(pid: u32) -> bool {
    let mut engine = HEURISTIC_ENGINE.lock();
    for i in 0..engine.score_count {
        if engine.process_scores[i].valid && engine.process_scores[i].pid == pid {
            engine.process_scores[i] = ProcessScore {
                pid,
                valid: true,
                ..ProcessScore::empty()
            };
            return true;
        }
    }
    false
}

/// Decays process scores (exponential time decay).
///
/// Called periodically to reduce scores of processes
/// whose behavior has returned to normal.
pub fn decay_scores(decay_factor: u32) {
    let mut engine = HEURISTIC_ENGINE.lock();
    // decay_factor is in ×0.001 (e.g., 990 = 0.99, reduces by 1%)
    for i in 0..engine.score_count {
        if !engine.process_scores[i].valid {
            continue;
        }
        let current = engine.process_scores[i].score;
        let new_score = (current as u64 * decay_factor as u64 / 1000) as u32;
        engine.process_scores[i].score = new_score;
        if new_score == 0 {
            engine.process_scores[i].rules_triggered = 0;
        }
    }
}

/// Heuristic engine statistics.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct HeuristicStats {
    pub active_rules: u32,
    pub tracked_processes: u32,
    pub total_evaluations: u64,
    pub total_triggers: u64,
}

/// Returns the statistics.
pub fn get_heuristic_stats() -> HeuristicStats {
    let engine = HEURISTIC_ENGINE.lock();
    let mut tracked = 0u32;
    for i in 0..engine.score_count {
        if engine.process_scores[i].valid {
            tracked += 1;
        }
    }
    HeuristicStats {
        active_rules: RULE_COUNT.load(Ordering::Relaxed),
        tracked_processes: tracked,
        total_evaluations: TOTAL_EVALUATIONS.load(Ordering::Relaxed),
        total_triggers: TOTAL_TRIGGERS.load(Ordering::Relaxed),
    }
}

/// Initializes the heuristic engine.
pub fn heuristic_init() {
    let mut engine = HEURISTIC_ENGINE.lock();
    for i in 0..MAX_HEURISTIC_RULES {
        engine.rules[i] = HeuristicRule::empty();
    }
    for i in 0..MAX_PROCESS_SCORES {
        engine.process_scores[i] = ProcessScore::empty();
    }
    engine.rule_count = 0;
    engine.score_count = 0;

    RULE_COUNT.store(0, Ordering::Release);
    TOTAL_EVALUATIONS.store(0, Ordering::Release);
    TOTAL_TRIGGERS.store(0, Ordering::Release);
}
