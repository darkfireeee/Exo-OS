//! # YARA-like Rule Engine — Detection Rule Evaluation
//!
//! YARA-inspired rule engine with simple conditions:
//! equals, contains, greater_than. Evaluates over data buffers
//! with associated actions (alert, block, log).
//!
//! ## Rules
//! - NS-01: core::sync::atomic + spin only, no heap
//! - Zero stubs, zero TODOs, zero placeholders

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

// ── Constants ────────────────────────────────────────────────────────────────

/// Maximum number of rules in the engine.
pub const MAX_RULES: usize = 128;

/// Maximum rule name size.
pub const RULE_NAME_SIZE: usize = 32;

/// Maximum number of conditions per rule.
pub const MAX_CONDITIONS_PER_RULE: usize = 8;

/// Maximum number of evaluation results.
pub const MAX_EVAL_RESULTS: usize = 16;

/// Maximum size of a YARA-like condition value.
pub const CONDITION_VALUE_SIZE: usize = 64;

/// Size of a condition's compact binary format.
const CONDITION_WIRE_SIZE: usize = 1 + 1 + 2 + 1 + CONDITION_VALUE_SIZE + 8 + 1;

// ── Condition type ───────────────────────────────────────────────────────────

/// Condition type in a YARA-like rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum ConditionType {
    /// Exact equality (field[offset..offset+len] == value).
    Equals = 0,
    /// Contains (field contains value as a subsequence).
    Contains = 1,
    /// Greater than (little-endian numeric value > threshold).
    GreaterThan = 2,
    /// Less than (little-endian numeric value < threshold).
    LessThan = 3,
    /// Not equal.
    NotEquals = 4,
    /// Bit match (bitwise AND).
    BitwiseAnd = 5,
}

impl ConditionType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(ConditionType::Equals),
            1 => Some(ConditionType::Contains),
            2 => Some(ConditionType::GreaterThan),
            3 => Some(ConditionType::LessThan),
            4 => Some(ConditionType::NotEquals),
            5 => Some(ConditionType::BitwiseAnd),
            _ => None,
        }
    }
}

// ── Data field ───────────────────────────────────────────────────────────────

/// Data field to which a condition applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum FieldType {
    /// Raw data buffer.
    RawData = 0,
    /// Network header.
    NetHeader = 1,
    /// Payload.
    Payload = 2,
    /// File metadata.
    FileMeta = 3,
    /// Memory register.
    Memory = 4,
}

impl FieldType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(FieldType::RawData),
            1 => Some(FieldType::NetHeader),
            2 => Some(FieldType::Payload),
            3 => Some(FieldType::FileMeta),
            4 => Some(FieldType::Memory),
            _ => None,
        }
    }
}

// ── Condition ────────────────────────────────────────────────────────────────

/// A condition in a YARA-like rule.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Condition {
    /// Condition type.
    pub cond_type: ConditionType,
    /// Data field to test.
    pub field: FieldType,
    /// Offset within the field (in bytes).
    pub offset: u16,
    /// Length of the value to compare (in bytes, max 64).
    pub length: u8,
    /// Comparison value (up to 64 bytes).
    pub value: [u8; CONDITION_VALUE_SIZE],
    /// Numeric threshold for GreaterThan/LessThan (little-endian u64).
    pub threshold: u64,
    /// Logical operator with the next condition (AND/OR).
    pub logic_op: LogicOp,
    /// Whether the condition is enabled.
    pub enabled: bool,
    /// Reserved.
    _reserved: [u8; 3],
}

impl Condition {
    pub const fn empty() -> Self {
        Self {
            cond_type: ConditionType::Equals,
            field: FieldType::RawData,
            offset: 0,
            length: 0,
            value: [0u8; CONDITION_VALUE_SIZE],
            threshold: 0,
            logic_op: LogicOp::And,
            enabled: false,
            _reserved: [0; 3],
        }
    }

    /// Creates an equality condition.
    pub fn equals(field: FieldType, offset: u16, value: &[u8]) -> Self {
        let len = value.len().min(CONDITION_VALUE_SIZE);
        let mut val = [0u8; CONDITION_VALUE_SIZE];
        val[..len].copy_from_slice(&value[..len]);
        Self {
            cond_type: ConditionType::Equals,
            field,
            offset,
            length: len as u8,
            value: val,
            threshold: 0,
            logic_op: LogicOp::And,
            enabled: true,
            _reserved: [0; 3],
        }
    }

    /// Creates a "contains" condition.
    pub fn contains(field: FieldType, value: &[u8]) -> Self {
        let len = value.len().min(CONDITION_VALUE_SIZE);
        let mut val = [0u8; CONDITION_VALUE_SIZE];
        val[..len].copy_from_slice(&value[..len]);
        Self {
            cond_type: ConditionType::Contains,
            field,
            offset: 0,
            length: len as u8,
            value: val,
            threshold: 0,
            logic_op: LogicOp::And,
            enabled: true,
            _reserved: [0; 3],
        }
    }

    /// Creates a "greater than" condition.
    pub fn greater_than(field: FieldType, offset: u16, threshold: u64) -> Self {
        let mut val = [0u8; CONDITION_VALUE_SIZE];
        val[..8].copy_from_slice(&threshold.to_le_bytes());
        Self {
            cond_type: ConditionType::GreaterThan,
            field,
            offset,
            length: 8,
            value: val,
            threshold,
            logic_op: LogicOp::And,
            enabled: true,
            _reserved: [0; 3],
        }
    }

    /// Creates a "less than" condition.
    pub fn less_than(field: FieldType, offset: u16, threshold: u64) -> Self {
        let mut val = [0u8; CONDITION_VALUE_SIZE];
        val[..8].copy_from_slice(&threshold.to_le_bytes());
        Self {
            cond_type: ConditionType::LessThan,
            field,
            offset,
            length: 8,
            value: val,
            threshold,
            logic_op: LogicOp::And,
            enabled: true,
            _reserved: [0; 3],
        }
    }

    /// Creates a "not equals" condition.
    pub fn not_equals(field: FieldType, offset: u16, value: &[u8]) -> Self {
        let len = value.len().min(CONDITION_VALUE_SIZE);
        let mut val = [0u8; CONDITION_VALUE_SIZE];
        val[..len].copy_from_slice(&value[..len]);
        Self {
            cond_type: ConditionType::NotEquals,
            field,
            offset,
            length: len as u8,
            value: val,
            threshold: 0,
            logic_op: LogicOp::And,
            enabled: true,
            _reserved: [0; 3],
        }
    }

    /// Creates a "bitwise AND" condition.
    pub fn bitwise_and(field: FieldType, offset: u16, mask: u64) -> Self {
        let mut val = [0u8; CONDITION_VALUE_SIZE];
        val[..8].copy_from_slice(&mask.to_le_bytes());
        Self {
            cond_type: ConditionType::BitwiseAnd,
            field,
            offset,
            length: 8,
            value: val,
            threshold: mask,
            logic_op: LogicOp::And,
            enabled: true,
            _reserved: [0; 3],
        }
    }
}

// ── Logical operator ─────────────────────────────────────────────────────────

/// Logical operator between conditions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum LogicOp {
    /// Logical AND (default).
    And = 0,
    /// Logical OR.
    Or = 1,
}

impl LogicOp {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(LogicOp::And),
            1 => Some(LogicOp::Or),
            _ => None,
        }
    }
}

// ── Action ───────────────────────────────────────────────────────────────────

/// Action to take if the rule matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum RuleAction {
    /// Alert only (logging).
    Alert = 0,
    /// Block the operation.
    Block = 1,
    /// Silent logging.
    Log = 2,
    /// Quarantine.
    Quarantine = 3,
    /// Terminate the process.
    Kill = 4,
}

impl RuleAction {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(RuleAction::Alert),
            1 => Some(RuleAction::Block),
            2 => Some(RuleAction::Log),
            3 => Some(RuleAction::Quarantine),
            4 => Some(RuleAction::Kill),
            _ => None,
        }
    }
}

// ── YARA-like rule ───────────────────────────────────────────────────────────

/// A YARA-like rule with name, conditions, and action.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Rule {
    /// Rule name (C string, null-terminated with \0).
    pub name: [u8; RULE_NAME_SIZE],
    /// Rule conditions.
    pub conditions: [Condition; MAX_CONDITIONS_PER_RULE],
    /// Number of active conditions.
    pub condition_count: u8,
    /// Action to take on match.
    pub action: RuleAction,
    /// Whether the rule is enabled.
    pub enabled: bool,
    /// Rule priority (0 = low, 255 = high).
    pub priority: u8,
    /// Severity (0..=3).
    pub severity: u8,
    /// Reserved.
    _reserved: [u8; 1],
}

impl Rule {
    pub const fn empty() -> Self {
        Self {
            name: [0u8; RULE_NAME_SIZE],
            conditions: [Condition::empty(); MAX_CONDITIONS_PER_RULE],
            condition_count: 0,
            action: RuleAction::Alert,
            enabled: false,
            priority: 0,
            severity: 0,
            _reserved: [0],
        }
    }

    /// Creates a new rule with a name.
    pub fn new(name: &[u8], action: RuleAction, priority: u8, severity: u8) -> Self {
        let mut name_buf = [0u8; RULE_NAME_SIZE];
        let len = name.len().min(RULE_NAME_SIZE - 1);
        name_buf[..len].copy_from_slice(&name[..len]);
        Self {
            name: name_buf,
            conditions: [Condition::empty(); MAX_CONDITIONS_PER_RULE],
            condition_count: 0,
            action,
            enabled: true,
            priority,
            severity: severity.min(3),
            _reserved: [0],
        }
    }

    /// Adds a condition to the rule.
    pub fn add_condition(&mut self, cond: Condition) -> bool {
        if self.condition_count as usize >= MAX_CONDITIONS_PER_RULE {
            return false;
        }
        self.conditions[self.condition_count as usize] = cond;
        self.condition_count += 1;
        true
    }

    /// Returns the rule name as a slice (excluding the trailing \0).
    pub fn name_slice(&self) -> &[u8] {
        let mut len = 0usize;
        while len < RULE_NAME_SIZE && self.name[len] != 0 {
            len += 1;
        }
        &self.name[..len]
    }
}

// ── Evaluation result ────────────────────────────────────────────────────────

/// Result of evaluating a rule.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct EvalResult {
    /// Index of the rule in the engine.
    pub rule_index: usize,
    /// Whether the rule matched.
    pub matched: bool,
    /// Recommended action.
    pub action: RuleAction,
    /// Rule priority.
    pub priority: u8,
    /// Severity.
    pub severity: u8,
    /// Number of conditions evaluated.
    pub conditions_evaluated: u8,
    /// Number of conditions that evaluated to true.
    pub conditions_matched: u8,
}

impl EvalResult {
    pub const fn empty() -> Self {
        Self {
            rule_index: 0,
            matched: false,
            action: RuleAction::Alert,
            priority: 0,
            severity: 0,
            conditions_evaluated: 0,
            conditions_matched: 0,
        }
    }
}

/// Complete result of evaluating all rules.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RuleEvalResult {
    /// Number of results.
    pub count: usize,
    /// Individual results.
    pub results: [EvalResult; MAX_EVAL_RESULTS],
    /// Total number of rules evaluated.
    pub rules_evaluated: usize,
    /// Number of matching rules.
    pub rules_matched: usize,
    /// Overall threat score (0..=100).
    pub threat_score: u8,
}

impl RuleEvalResult {
    pub const fn empty() -> Self {
        Self {
            count: 0,
            results: [EvalResult::empty(); MAX_EVAL_RESULTS],
            rules_evaluated: 0,
            rules_matched: 0,
            threat_score: 0,
        }
    }
}

// ── Rule engine ──────────────────────────────────────────────────────────────

/// YARA-like rule engine with static storage.
static RULE_ENGINE: Mutex<RuleEngineInner> = Mutex::new(RuleEngineInner::new());

static RULE_COUNT: AtomicU32 = AtomicU32::new(0);
static RULES_EVALUATED: AtomicU64 = AtomicU64::new(0);
static RULES_MATCHED: AtomicU64 = AtomicU64::new(0);

struct RuleEngineInner {
    rules: [Rule; MAX_RULES],
    count: usize,
}

impl RuleEngineInner {
    const fn new() -> Self {
        Self {
            rules: [Rule::empty(); MAX_RULES],
            count: 0,
        }
    }
}

// ── Condition evaluation ─────────────────────────────────────────────────────

/// Extracts a numeric value from a buffer at a given offset.
/// Returns `None` if the slice `[offset..offset + len]` does not fit in `data`.
fn extract_u64(data: &[u8], offset: usize, len: u8) -> Option<u64> {
    let l = len as usize;
    if l == 0 || l > 8 {
        return None;
    }
    let end = offset.checked_add(l)?;
    if end > data.len() {
        return None;
    }
    let mut buf = [0u8; 8];
    buf[..l].copy_from_slice(&data[offset..end]);
    Some(u64::from_le_bytes(buf))
}

/// Evaluates a condition on a data buffer.
///
/// # Returns
/// - true if the condition is satisfied, false otherwise.
pub fn evaluate_condition(cond: &Condition, data: &[u8]) -> bool {
    if !cond.enabled {
        return false;
    }

    let offset = cond.offset as usize;
    let len = cond.length as usize;
    if len == 0 || len > CONDITION_VALUE_SIZE {
        return false;
    }

    match cond.cond_type {
        ConditionType::Equals => {
            if offset + len > data.len() {
                return false;
            }
            let mut matched = true;
            for i in 0..len {
                if data[offset + i] != cond.value[i] {
                    matched = false;
                    break;
                }
            }
            matched
        }

        ConditionType::NotEquals => {
            if offset + len > data.len() {
                return true; // Absence = not equal
            }
            let mut any_diff = false;
            for i in 0..len {
                if data[offset + i] != cond.value[i] {
                    any_diff = true;
                    break;
                }
            }
            any_diff
        }

        ConditionType::Contains => {
            if len > data.len() {
                return false;
            }
            // Subsequence search
            let search_limit = data.len() - len + 1;
            let mut found = false;
            for pos in 0..search_limit {
                let mut match_ok = true;
                for j in 0..len {
                    if data[pos + j] != cond.value[j] {
                        match_ok = false;
                        break;
                    }
                }
                if match_ok {
                    found = true;
                    break;
                }
            }
            found
        }

        ConditionType::GreaterThan => extract_u64(data, offset, cond.length)
            .map(|val| val > cond.threshold)
            .unwrap_or(false),

        ConditionType::LessThan => extract_u64(data, offset, cond.length)
            .map(|val| val < cond.threshold)
            .unwrap_or(false),

        ConditionType::BitwiseAnd => extract_u64(data, offset, cond.length)
            .map(|val| (val & cond.threshold) != 0)
            .unwrap_or(false),
    }
}

/// Evaluates all conditions of a rule using logical operators.
///
/// Conditions are evaluated sequentially. The first condition has no
/// logical operator. Subsequent conditions use their `logic_op` to
/// combine with the previous result.
///
/// # Returns
/// - (final result, number of conditions evaluated, number of true conditions).
pub fn evaluate_rule(rule: &Rule, data: &[u8]) -> (bool, u8, u8) {
    if !rule.enabled || rule.condition_count == 0 {
        return (false, 0, 0);
    }

    let count = (rule.condition_count as usize).min(MAX_CONDITIONS_PER_RULE);
    let mut result = false;
    let mut first = true;
    let mut evaluated = 0u8;
    let mut matched = 0u8;

    for i in 0..count {
        let cond = &rule.conditions[i];
        if !cond.enabled {
            continue;
        }

        let cond_result = evaluate_condition(cond, data);
        evaluated += 1;
        if cond_result {
            matched += 1;
        }

        if first {
            result = cond_result;
            first = false;
        } else {
            match cond.logic_op {
                LogicOp::And => {
                    result = result && cond_result;
                }
                LogicOp::Or => {
                    result = result || cond_result;
                }
            }
        }
    }

    if evaluated == 0 {
        return (false, 0, 0);
    }

    (result, evaluated, matched)
}

// ── Simple condition parser ──────────────────────────────────────────────────

/// Parses a condition from a compact binary format.
///
/// Format: [cond_type:u8, field:u8, offset:u16, length:u8, value:64, threshold:8, logic_op:u8]
/// Total: 78 bytes.
///
/// # Returns
/// - The parsed condition, or `Condition::empty()` if the format is invalid.
pub fn parse_condition(data: &[u8]) -> Condition {
    if data.len() < CONDITION_WIRE_SIZE {
        return Condition::empty();
    }

    let cond_type = match ConditionType::from_u8(data[0]) {
        Some(ct) => ct,
        None => return Condition::empty(),
    };

    let field = match FieldType::from_u8(data[1]) {
        Some(f) => f,
        None => return Condition::empty(),
    };

    let offset = u16::from_le_bytes([data[2], data[3]]);
    let length = data[4];
    if length as usize > CONDITION_VALUE_SIZE {
        return Condition::empty();
    }

    let mut value = [0u8; CONDITION_VALUE_SIZE];
    value.copy_from_slice(&data[5..5 + CONDITION_VALUE_SIZE]);

    let threshold_start = 5 + CONDITION_VALUE_SIZE;

    let threshold = u64::from_le_bytes([
        data[threshold_start],
        data[threshold_start + 1],
        data[threshold_start + 2],
        data[threshold_start + 3],
        data[threshold_start + 4],
        data[threshold_start + 5],
        data[threshold_start + 6],
        data[threshold_start + 7],
    ]);

    let logic_op = match LogicOp::from_u8(data[threshold_start + 8]) {
        Some(lo) => lo,
        None => LogicOp::And,
    };

    Condition {
        cond_type,
        field,
        offset,
        length,
        value,
        threshold,
        logic_op,
        enabled: true,
        _reserved: [0; 3],
    }
}

// ── Public engine API ────────────────────────────────────────────────────────

fn sync_rule_count(engine: &RuleEngineInner) {
    let mut active = 0u32;
    for i in 0..engine.count.min(MAX_RULES) {
        if engine.rules[i].enabled && engine.rules[i].condition_count > 0 {
            active += 1;
        }
    }
    RULE_COUNT.store(active, Ordering::Release);
}

/// Adds a rule to the engine.
///
/// # Returns
/// - The rule index on success, or `usize::MAX` if the engine is full.
pub fn add_rule(rule: &Rule) -> usize {
    let mut engine = RULE_ENGINE.lock();

    // Reuse an empty (removed) slot only — never clobber a disabled rule.
    for i in 0..engine.count {
        if !engine.rules[i].enabled && engine.rules[i].condition_count == 0 {
            engine.rules[i] = *rule;
            sync_rule_count(&engine);
            return i;
        }
    }

    if engine.count >= MAX_RULES {
        return usize::MAX;
    }

    let idx = engine.count;
    engine.rules[idx] = *rule;
    engine.count += 1;
    sync_rule_count(&engine);
    idx
}

/// Removes a rule by index.
pub fn remove_rule(index: usize) -> bool {
    if index >= MAX_RULES {
        return false;
    }
    let mut engine = RULE_ENGINE.lock();
    if index >= engine.count {
        return false;
    }
    if !engine.rules[index].enabled && engine.rules[index].condition_count == 0 {
        return false;
    }
    engine.rules[index] = Rule::empty();
    sync_rule_count(&engine);
    true
}

/// Enables a rule by index.
pub fn enable_rule(index: usize) -> bool {
    if index >= MAX_RULES {
        return false;
    }
    let mut engine = RULE_ENGINE.lock();
    if index >= engine.count || engine.rules[index].condition_count == 0 {
        return false;
    }
    engine.rules[index].enabled = true;
    sync_rule_count(&engine);
    true
}

/// Disables a rule by index.
pub fn disable_rule(index: usize) -> bool {
    if index >= MAX_RULES {
        return false;
    }
    let mut engine = RULE_ENGINE.lock();
    if index >= engine.count || engine.rules[index].condition_count == 0 {
        return false;
    }
    engine.rules[index].enabled = false;
    sync_rule_count(&engine);
    true
}

/// Evaluates all active rules on the provided data.
///
/// # Returns
/// A `RuleEvalResult` with the evaluation results.
pub fn evaluate_all(data: &[u8]) -> RuleEvalResult {
    let engine = RULE_ENGINE.lock();
    let mut result = RuleEvalResult::empty();

    for i in 0..engine.count {
        let rule = &engine.rules[i];
        if !rule.enabled {
            continue;
        }

        let (matched, eval_count, match_count) = evaluate_rule(rule, data);

        RULES_EVALUATED.fetch_add(1, Ordering::Relaxed);
        result.rules_evaluated += 1;

        if matched {
            RULES_MATCHED.fetch_add(1, Ordering::Relaxed);
            result.rules_matched += 1;

            if result.count < MAX_EVAL_RESULTS {
                result.results[result.count] = EvalResult {
                    rule_index: i,
                    matched: true,
                    action: rule.action,
                    priority: rule.priority,
                    severity: rule.severity,
                    conditions_evaluated: eval_count,
                    conditions_matched: match_count,
                };
                result.count += 1;
            }
        }
    }

    // Compute overall threat score from matched rules (max matched severity
    // plus bounded corroboration bonus — never diluted by non-matching rules).
    if result.rules_matched > 0 {
        let mut max_score = 0u32;
        for i in 0..result.count {
            let sev_base = match result.results[i].severity {
                0 => 25u32,
                1 => 50u32,
                2 => 75u32,
                _ => 95u32,
            };
            let prio_bonus = (result.results[i].priority as u32) / 51; // 0..5
            let s = sev_base.saturating_add(prio_bonus).min(100);
            if s > max_score {
                max_score = s;
            }
        }
        let multi_bonus = (result.rules_matched.saturating_sub(1) as u32).saturating_mul(5);
        result.threat_score = max_score.saturating_add(multi_bonus).min(100) as u8;
    }

    result
}

/// Evaluates a single rule by index.
///
/// # Returns
/// - An `EvalResult` with the result.
pub fn evaluate_single(index: usize, data: &[u8]) -> EvalResult {
    let engine = RULE_ENGINE.lock();
    if index >= engine.count {
        return EvalResult::empty();
    }

    let rule = &engine.rules[index];
    let (matched, eval_count, match_count) = evaluate_rule(rule, data);

    EvalResult {
        rule_index: index,
        matched,
        action: rule.action,
        priority: rule.priority,
        severity: rule.severity,
        conditions_evaluated: eval_count,
        conditions_matched: match_count,
    }
}

/// Returns the number of active rules.
pub fn active_rule_count() -> u32 {
    RULE_COUNT.load(Ordering::Relaxed)
}

/// Rule engine statistics.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RuleEngineStats {
    pub active_rules: u32,
    pub total_evaluated: u64,
    pub total_matched: u64,
}

/// Returns rule engine statistics.
pub fn get_stats() -> RuleEngineStats {
    RuleEngineStats {
        active_rules: RULE_COUNT.load(Ordering::Relaxed),
        total_evaluated: RULES_EVALUATED.load(Ordering::Relaxed),
        total_matched: RULES_MATCHED.load(Ordering::Relaxed),
    }
}

/// Resets statistics.
pub fn reset_stats() {
    RULES_EVALUATED.store(0, Ordering::Relaxed);
    RULES_MATCHED.store(0, Ordering::Relaxed);
}

/// Initializes the rule engine.
pub fn yara_init() {
    let mut engine = RULE_ENGINE.lock();
    for i in 0..MAX_RULES {
        engine.rules[i] = Rule::empty();
    }
    engine.count = 0;
    RULE_COUNT.store(0, Ordering::Release);
    RULES_EVALUATED.store(0, Ordering::Release);
    RULES_MATCHED.store(0, Ordering::Release);
}
