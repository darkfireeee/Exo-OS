//! # Sequence Analysis — Behavioral sequence detection
//!
//! Ordered behavioral sequence analysis via state machines.
//! Detects attack patterns that are only visible in the chronological
//! order of events (e.g., open → write → exec = shellcode).
//!
//! ## Features
//! - Ordered sequence detection (max 16 simultaneous sequences)
//! - Per-sequence state machine (max 8 states per sequence)
//! - Per-step TSC timeout
//! - Alert generation when a complete sequence is detected
//!
//! ## Rules
//! - NS-01: core::sync::atomic + spin only, no heap
//! - Zero stubs, zero TODOs, zero placeholders

use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

// ── Constants ────────────────────────────────────────────────────────────────

/// Maximum number of simultaneously detected sequences.
pub const MAX_SEQUENCES: usize = 16;

/// Maximum number of states per sequence.
pub const MAX_SEQUENCE_STEPS: usize = 8;

/// Maximum sequence name size.
pub const SEQUENCE_NAME_SIZE: usize = 24;

/// Maximum number of sequence alerts.
pub const MAX_SEQUENCE_ALERTS: usize = 16;

/// Default timeout for a step (in TSC cycles, ~1 second at 3 GHz).
pub const DEFAULT_STEP_TIMEOUT_TSC: u64 = 3_000_000_000;

/// Global timeout for a complete sequence.
pub const DEFAULT_SEQUENCE_TIMEOUT_TSC: u64 = 30_000_000_000;

// ── Event type ───────────────────────────────────────────────────────────────

/// Behavioral event type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum EventType {
    /// System call.
    Syscall = 0,
    /// Memory access.
    MemAccess = 1,
    /// Network activity.
    NetConnect = 2,
    /// IPC call.
    IpcCall = 3,
    /// File access.
    FileAccess = 4,
    /// Privilege change.
    PrivChange = 5,
    /// Process creation.
    ProcessCreate = 6,
    /// Signal.
    Signal = 7,
    /// Custom.
    Custom = 8,
}

impl EventType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(EventType::Syscall),
            1 => Some(EventType::MemAccess),
            2 => Some(EventType::NetConnect),
            3 => Some(EventType::IpcCall),
            4 => Some(EventType::FileAccess),
            5 => Some(EventType::PrivChange),
            6 => Some(EventType::ProcessCreate),
            7 => Some(EventType::Signal),
            8 => Some(EventType::Custom),
            _ => None,
        }
    }
}

// ── Event ────────────────────────────────────────────────────────────────────

/// An observed behavioral event.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BehaviorEvent {
    /// Event type.
    pub event_type: EventType,
    /// Source process PID.
    pub pid: u32,
    /// Event code (syscall number, access type, etc.).
    pub event_code: u64,
    /// Additional parameter (address, port, etc.).
    pub param: u64,
    /// TSC timestamp.
    pub timestamp_tsc: u64,
}

impl BehaviorEvent {
    pub const fn empty() -> Self {
        Self {
            event_type: EventType::Custom,
            pid: 0,
            event_code: 0,
            param: 0,
            timestamp_tsc: 0,
        }
    }

    pub fn new(event_type: EventType, pid: u32, event_code: u64, param: u64) -> Self {
        let lo: u32;
        let hi: u32;
        // SAFETY: RDTSC is an unprivileged x86_64 instruction that reads the
        // CPU timestamp counter without accessing memory or stack.
        unsafe {
            core::arch::asm!(
                "rdtsc",
                out("eax") lo,
                out("edx") hi,
                options(nostack, nomem),
            );
        }
        Self {
            event_type,
            pid,
            event_code,
            param,
            timestamp_tsc: ((hi as u64) << 32) | lo as u64,
        }
    }
}

// ── Transition condition ─────────────────────────────────────────────────────

/// Transition condition between two states of a sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum TransitionCondition {
    /// Exact event (type + code).
    ExactMatch = 0,
    /// Event type only.
    TypeMatch = 1,
    /// Code range (min..=max).
    CodeRange = 2,
    /// Parameter within a range.
    ParamRange = 3,
    /// Any event (always true).
    Any = 4,
}

impl TransitionCondition {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(TransitionCondition::ExactMatch),
            1 => Some(TransitionCondition::TypeMatch),
            2 => Some(TransitionCondition::CodeRange),
            3 => Some(TransitionCondition::ParamRange),
            4 => Some(TransitionCondition::Any),
            _ => None,
        }
    }
}

// ── Sequence step ────────────────────────────────────────────────────────────

/// A step (transition) in a behavioral sequence.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SequenceStep {
    /// Expected event type.
    pub expected_type: EventType,
    /// Transition condition.
    pub condition: TransitionCondition,
    /// Expected event code (for ExactMatch).
    pub expected_code: u64,
    /// Code lower bound (for CodeRange).
    pub code_min: u64,
    /// Code upper bound (for CodeRange).
    pub code_max: u64,
    /// Minimum parameter (for ParamRange).
    pub param_min: u64,
    /// Maximum parameter (for ParamRange).
    pub param_max: u64,
    /// Timeout for this step (in TSC cycles).
    pub timeout_tsc: u64,
    /// Whether the transition must come from the same PID.
    pub same_pid: bool,
    /// Reserved.
    _reserved: [u8; 7],
}

impl SequenceStep {
    pub const fn empty() -> Self {
        Self {
            expected_type: EventType::Custom,
            condition: TransitionCondition::Any,
            expected_code: 0,
            code_min: 0,
            code_max: 0,
            param_min: 0,
            param_max: 0,
            timeout_tsc: DEFAULT_STEP_TIMEOUT_TSC,
            same_pid: true,
            _reserved: [0; 7],
        }
    }

    /// Creates a step with an exact match.
    pub fn exact(event_type: EventType, code: u64) -> Self {
        Self {
            expected_type: event_type,
            condition: TransitionCondition::ExactMatch,
            expected_code: code,
            timeout_tsc: DEFAULT_STEP_TIMEOUT_TSC,
            same_pid: true,
            ..SequenceStep::empty()
        }
    }

    /// Creates a step with a type-only match.
    pub fn type_only(event_type: EventType) -> Self {
        Self {
            expected_type: event_type,
            condition: TransitionCondition::TypeMatch,
            timeout_tsc: DEFAULT_STEP_TIMEOUT_TSC,
            same_pid: true,
            ..SequenceStep::empty()
        }
    }

    /// Creates a step with a code range.
    pub fn code_range(event_type: EventType, min: u64, max: u64) -> Self {
        Self {
            expected_type: event_type,
            condition: TransitionCondition::CodeRange,
            code_min: min,
            code_max: max,
            timeout_tsc: DEFAULT_STEP_TIMEOUT_TSC,
            same_pid: true,
            ..SequenceStep::empty()
        }
    }

    /// Creates an "any event" step.
    pub fn any_event() -> Self {
        Self {
            condition: TransitionCondition::Any,
            timeout_tsc: DEFAULT_STEP_TIMEOUT_TSC,
            same_pid: false,
            ..SequenceStep::empty()
        }
    }

    /// Sets the timeout for this step.
    pub fn with_timeout(mut self, timeout_tsc: u64) -> Self {
        self.timeout_tsc = timeout_tsc;
        self
    }

    /// Allows events from other PIDs.
    pub fn allow_cross_pid(mut self) -> Self {
        self.same_pid = false;
        self
    }

    /// Checks whether an event satisfies this step's condition.
    pub fn matches(&self, event: &BehaviorEvent, last_pid: u32) -> bool {
        // Check PID if required
        if self.same_pid && event.pid != last_pid && last_pid != 0 {
            return false;
        }

        match self.condition {
            TransitionCondition::ExactMatch => {
                event.event_type == self.expected_type && event.event_code == self.expected_code
            }
            TransitionCondition::TypeMatch => event.event_type == self.expected_type,
            TransitionCondition::CodeRange => {
                event.event_type == self.expected_type
                    && event.event_code >= self.code_min
                    && event.event_code <= self.code_max
            }
            TransitionCondition::ParamRange => {
                event.event_type == self.expected_type
                    && event.param >= self.param_min
                    && event.param <= self.param_max
            }
            TransitionCondition::Any => true,
        }
    }
}

// ── Sequence definition ──────────────────────────────────────────────────────

/// Definition of a behavioral sequence to detect.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SequenceDefinition {
    /// Sequence name.
    pub name: [u8; SEQUENCE_NAME_SIZE],
    /// Sequence steps.
    pub steps: [SequenceStep; MAX_SEQUENCE_STEPS],
    /// Number of active steps.
    pub step_count: u8,
    /// Sequence severity (0..=3).
    pub severity: u8,
    /// Global sequence timeout (in TSC cycles).
    pub global_timeout_tsc: u64,
    /// Whether the sequence is enabled.
    pub enabled: bool,
    /// Reserved.
    _reserved: [u8; 2],
}

impl SequenceDefinition {
    pub const fn empty() -> Self {
        Self {
            name: [0u8; SEQUENCE_NAME_SIZE],
            steps: [SequenceStep::empty(); MAX_SEQUENCE_STEPS],
            step_count: 0,
            severity: 0,
            global_timeout_tsc: DEFAULT_SEQUENCE_TIMEOUT_TSC,
            enabled: false,
            _reserved: [0; 2],
        }
    }

    /// Creates a new sequence definition.
    pub fn new(name: &[u8], severity: u8) -> Self {
        let mut name_buf = [0u8; SEQUENCE_NAME_SIZE];
        let len = name.len().min(SEQUENCE_NAME_SIZE - 1);
        name_buf[..len].copy_from_slice(&name[..len]);
        Self {
            name: name_buf,
            steps: [SequenceStep::empty(); MAX_SEQUENCE_STEPS],
            step_count: 0,
            severity: severity.min(3),
            global_timeout_tsc: DEFAULT_SEQUENCE_TIMEOUT_TSC,
            enabled: true,
            _reserved: [0; 2],
        }
    }

    /// Adds a step to the sequence.
    pub fn add_step(&mut self, step: SequenceStep) -> bool {
        if self.step_count as usize >= MAX_SEQUENCE_STEPS {
            return false;
        }
        self.steps[self.step_count as usize] = step;
        self.step_count += 1;
        true
    }

    /// Returns the name as a slice.
    pub fn name_slice(&self) -> &[u8] {
        let mut len = 0usize;
        while len < SEQUENCE_NAME_SIZE && self.name[len] != 0 {
            len += 1;
        }
        &self.name[..len]
    }
}

// ── Active sequence state ────────────────────────────────────────────────────

/// State of a sequence currently being detected.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SequenceState {
    /// Index of the sequence definition.
    pub def_index: usize,
    /// Associated PID (first event).
    pub pid: u32,
    /// Current step (0 = waiting for the first event).
    pub current_step: u8,
    /// Total number of steps.
    pub total_steps: u8,
    /// TSC timestamp of the sequence start.
    pub start_tsc: u64,
    /// TSC timestamp of the last matching event.
    pub last_event_tsc: u64,
    /// PID of the last event.
    pub last_pid: u32,
    /// Whether the state is active.
    pub active: bool,
    /// Number of times this sequence has been completed.
    pub completion_count: u32,
    /// Reserved.
    _reserved: [u8; 3],
}

impl SequenceState {
    pub const fn empty() -> Self {
        Self {
            def_index: 0,
            pid: 0,
            current_step: 0,
            total_steps: 0,
            start_tsc: 0,
            last_event_tsc: 0,
            last_pid: 0,
            active: false,
            completion_count: 0,
            _reserved: [0; 3],
        }
    }

    /// Checks whether the sequence is complete.
    pub fn is_complete(&self) -> bool {
        self.active && self.current_step >= self.total_steps
    }

    /// Checks whether the sequence has timed out.
    pub fn is_timed_out(&self, now_tsc: u64, global_timeout: u64) -> bool {
        if !self.active {
            return false;
        }
        now_tsc.wrapping_sub(self.start_tsc) > global_timeout
    }
}

// ── Sequence alert ───────────────────────────────────────────────────────────

/// Alert generated when a sequence is detected.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SequenceAlert {
    /// Index of the sequence definition.
    pub def_index: usize,
    /// Process PID.
    pub pid: u32,
    /// Severity.
    pub severity: u8,
    /// Total duration of the sequence (in TSC cycles).
    pub duration_tsc: u64,
    /// Detection timestamp.
    pub timestamp_tsc: u64,
    /// Number of times this sequence has been seen.
    pub occurrence: u32,
    /// Whether the alert is valid.
    pub valid: bool,
    /// Reserved.
    _reserved: [u8; 3],
}

impl SequenceAlert {
    pub const fn empty() -> Self {
        Self {
            def_index: 0,
            pid: 0,
            severity: 0,
            duration_tsc: 0,
            timestamp_tsc: 0,
            occurrence: 0,
            valid: false,
            _reserved: [0; 3],
        }
    }
}

// ── Sequence detector ────────────────────────────────────────────────────────

static SEQUENCE_DETECTOR: Mutex<SequenceDetectorInner> = Mutex::new(SequenceDetectorInner::new());

static TOTAL_EVENTS_PROCESSED: AtomicU64 = AtomicU64::new(0);
static TOTAL_SEQUENCES_COMPLETED: AtomicU64 = AtomicU64::new(0);
static TOTAL_SEQUENCES_TIMEOUT: AtomicU64 = AtomicU64::new(0);

struct SequenceDetectorInner {
    definitions: [SequenceDefinition; MAX_SEQUENCES],
    def_used: [bool; MAX_SEQUENCES],
    def_completions: [u32; MAX_SEQUENCES],
    def_count: usize,
    active_states: [SequenceState; MAX_SEQUENCES],
    state_count: usize,
    alerts: [SequenceAlert; MAX_SEQUENCE_ALERTS],
    alert_head: usize,
    alert_count: usize,
}

impl SequenceDetectorInner {
    const fn new() -> Self {
        Self {
            definitions: [SequenceDefinition::empty(); MAX_SEQUENCES],
            def_used: [false; MAX_SEQUENCES],
            def_completions: [0; MAX_SEQUENCES],
            def_count: 0,
            active_states: [SequenceState::empty(); MAX_SEQUENCES],
            state_count: 0,
            alerts: [SequenceAlert::empty(); MAX_SEQUENCE_ALERTS],
            alert_head: 0,
            alert_count: 0,
        }
    }
}

// ── Read TSC ─────────────────────────────────────────────────────────────────

#[inline(always)]
fn read_tsc() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: RDTSC is an unprivileged x86_64 instruction that reads the CPU
    // timestamp counter without touching memory or stack.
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

/// Adds a sequence definition.
///
/// # Returns
/// - The definition index on success, or MAX_SEQUENCES if full.
pub fn add_sequence(def: &SequenceDefinition) -> usize {
    let mut det = SEQUENCE_DETECTOR.lock();

    for idx in 0..MAX_SEQUENCES {
        if !det.def_used[idx] {
            let mut cleaned = *def;
            cleaned.step_count = (cleaned.step_count as usize).min(MAX_SEQUENCE_STEPS) as u8;
            cleaned.severity = cleaned.severity.min(3);
            det.definitions[idx] = cleaned;
            det.def_used[idx] = true;
            det.def_completions[idx] = 0;
            det.def_count += 1;
            return idx;
        }
    }
    MAX_SEQUENCES
}

/// Removes a sequence definition.
pub fn remove_sequence(index: usize) -> bool {
    let mut det = SEQUENCE_DETECTOR.lock();
    if index >= MAX_SEQUENCES || !det.def_used[index] {
        return false;
    }
    det.definitions[index] = SequenceDefinition::empty();
    det.def_used[index] = false;
    det.def_completions[index] = 0;
    det.def_count = det.def_count.saturating_sub(1);

    // Also remove associated active states
    for i in 0..det.state_count {
        if det.active_states[i].active && det.active_states[i].def_index == index {
            det.active_states[i].active = false;
        }
    }
    true
}

/// Enables a sequence definition.
pub fn enable_sequence(index: usize) -> bool {
    let mut det = SEQUENCE_DETECTOR.lock();
    if index >= MAX_SEQUENCES || !det.def_used[index] {
        return false;
    }
    det.definitions[index].enabled = true;
    true
}

/// Disables a sequence definition.
pub fn disable_sequence(index: usize) -> bool {
    let mut det = SEQUENCE_DETECTOR.lock();
    if index >= MAX_SEQUENCES || !det.def_used[index] {
        return false;
    }
    det.definitions[index].enabled = false;

    // Remove associated active states
    for i in 0..det.state_count {
        if det.active_states[i].active && det.active_states[i].def_index == index {
            det.active_states[i].active = false;
        }
    }
    true
}

/// Finds or creates a state slot for a sequence.
fn find_or_create_state(
    det: &mut SequenceDetectorInner,
    def_index: usize,
    pid: u32,
    now_tsc: u64,
) -> Option<usize> {
    if def_index >= MAX_SEQUENCES || !det.def_used[def_index] {
        return None;
    }
    let total_steps = (det.definitions[def_index].step_count as usize).min(MAX_SEQUENCE_STEPS) as u8;
    if total_steps == 0 {
        return None;
    }

    // Look for an existing state for this definition and PID
    for i in 0..det.state_count {
        if det.active_states[i].active
            && det.active_states[i].def_index == def_index
            && det.active_states[i].pid == pid
        {
            return Some(i);
        }
    }

    // Look for a free slot
    for i in 0..det.state_count {
        if !det.active_states[i].active {
            det.active_states[i] = SequenceState {
                def_index,
                pid,
                current_step: 0,
                total_steps,
                start_tsc: now_tsc,
                last_event_tsc: now_tsc,
                last_pid: pid,
                active: true,
                completion_count: det.def_completions[def_index],
                _reserved: [0; 3],
            };
            return Some(i);
        }
    }

    // Create a new slot
    if det.state_count < MAX_SEQUENCES {
        let idx = det.state_count;
        det.active_states[idx] = SequenceState {
            def_index,
            pid,
            current_step: 0,
            total_steps,
            start_tsc: now_tsc,
            last_event_tsc: now_tsc,
            last_pid: pid,
            active: true,
            completion_count: det.def_completions[def_index],
            _reserved: [0; 3],
        };
        det.state_count += 1;
        return Some(idx);
    }

    // Reuse the oldest slot
    let mut oldest_tsc = u64::MAX;
    let mut oldest_idx = 0;
    for i in 0..det.state_count {
        if det.active_states[i].last_event_tsc <= oldest_tsc {
            oldest_tsc = det.active_states[i].last_event_tsc;
            oldest_idx = i;
        }
    }
    det.active_states[oldest_idx] = SequenceState {
        def_index,
        pid,
        current_step: 0,
        total_steps,
        start_tsc: now_tsc,
        last_event_tsc: now_tsc,
        last_pid: pid,
        active: true,
        completion_count: det.def_completions[def_index],
        _reserved: [0; 3],
    };
    Some(oldest_idx)
}

/// Submits an event to the sequence detector.
///
/// The event is checked against all active sequences.
/// If a sequence completes, an alert is generated.
///
/// # Returns
/// - The number of sequences that progressed.
pub fn submit_event(event: &BehaviorEvent) -> usize {
    let mut det = SEQUENCE_DETECTOR.lock();
    let now_tsc = event.timestamp_tsc;
    let mut progressed = 0usize;

    TOTAL_EVENTS_PROCESSED.fetch_add(1, Ordering::Relaxed);

    // 1. Check timeouts of active sequences
    for i in 0..det.state_count {
        let mut state = det.active_states[i];
        if !state.active {
            continue;
        }
        if state.def_index >= MAX_SEQUENCES || !det.def_used[state.def_index] {
            state.active = false;
            det.active_states[i] = state;
            continue;
        }
        let def = det.definitions[state.def_index];
        if state.is_timed_out(now_tsc, def.global_timeout_tsc) {
            state.active = false;
            det.active_states[i] = state;
            TOTAL_SEQUENCES_TIMEOUT.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        // Check current step timeout
        let step_idx = state.current_step as usize;
        let max_steps = (state.total_steps as usize).min(MAX_SEQUENCE_STEPS);
        if step_idx > 0 && step_idx < max_steps {
            let step = &def.steps[step_idx];
            if now_tsc.wrapping_sub(state.last_event_tsc) > step.timeout_tsc {
                state.active = false;
                det.active_states[i] = state;
                TOTAL_SEQUENCES_TIMEOUT.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        }

        det.active_states[i] = state;
    }

    // 2. Try to advance active sequences
    for i in 0..det.state_count {
        let mut state = det.active_states[i];
        if !state.active {
            continue;
        }
        if state.def_index >= MAX_SEQUENCES || !det.def_used[state.def_index] {
            state.active = false;
            det.active_states[i] = state;
            continue;
        }

        let def = det.definitions[state.def_index];
        if !def.enabled {
            continue;
        }

        let step_idx = state.current_step as usize;
        let total_steps = (state.total_steps as usize).min(MAX_SEQUENCE_STEPS);
        if step_idx >= total_steps {
            state.active = false;
            det.active_states[i] = state;
            continue;
        }

        let step = &def.steps[step_idx];
        if step.matches(event, state.last_pid) {
            state.current_step += 1;
            state.last_event_tsc = now_tsc;
            state.last_pid = event.pid;
            progressed += 1;

            // Check if the sequence is complete
            if (state.current_step as usize) >= total_steps {
                let duration = now_tsc.wrapping_sub(state.start_tsc);
                let def_index = state.def_index;
                let pid = state.pid;
                let severity = def.severity;
                det.def_completions[def_index] = det.def_completions[def_index].saturating_add(1);
                let completion_count = det.def_completions[def_index];

                // Generate an alert
                let alert = SequenceAlert {
                    def_index,
                    pid,
                    severity,
                    duration_tsc: duration,
                    timestamp_tsc: now_tsc,
                    occurrence: completion_count,
                    valid: true,
                    _reserved: [0; 3],
                };

                let alert_idx = det.alert_head;
                det.alerts[alert_idx] = alert;
                det.alert_head = (alert_idx + 1) % MAX_SEQUENCE_ALERTS;
                if det.alert_count < MAX_SEQUENCE_ALERTS {
                    det.alert_count += 1;
                }

                // Release the active state slot so completed sequences do not
                // leak slots or trigger false timeout counters.
                state.completion_count = completion_count;
                state.current_step = 0;
                state.start_tsc = now_tsc;
                state.active = false;

                TOTAL_SEQUENCES_COMPLETED.fetch_add(1, Ordering::Relaxed);
            }

            det.active_states[i] = state;
        }
    }

    // 3. Try to start new sequences with this event
    for def_idx in 0..MAX_SEQUENCES {
        if !det.def_used[def_idx] {
            continue;
        }
        let def = det.definitions[def_idx];
        let total_steps = (def.step_count as usize).min(MAX_SEQUENCE_STEPS);
        if !def.enabled || total_steps == 0 {
            continue;
        }

        // Check if we already have an active state for this definition and PID
        let mut already_active = false;
        for i in 0..det.state_count {
            if det.active_states[i].active
                && det.active_states[i].def_index == def_idx
                && det.active_states[i].pid == event.pid
            {
                already_active = true;
                break;
            }
        }
        if already_active {
            continue;
        }

        // Check if the first step matches
        let first_step = &def.steps[0];
        if first_step.matches(event, event.pid) {
            if let Some(state_idx) = find_or_create_state(&mut det, def_idx, event.pid, now_tsc) {
                let mut state = det.active_states[state_idx];
                state.current_step = 1;
                state.last_event_tsc = now_tsc;
                state.last_pid = event.pid;
                progressed += 1;

                // Check if the sequence is already complete (single step)
                if (state.current_step as usize) >= total_steps {
                    let duration = now_tsc.wrapping_sub(state.start_tsc);
                    det.def_completions[def_idx] = det.def_completions[def_idx].saturating_add(1);
                    let occurrence = det.def_completions[def_idx];
                    let alert = SequenceAlert {
                        def_index: def_idx,
                        pid: event.pid,
                        severity: def.severity,
                        duration_tsc: duration,
                        timestamp_tsc: now_tsc,
                        occurrence,
                        valid: true,
                        _reserved: [0; 3],
                    };

                    let alert_idx = det.alert_head;
                    det.alerts[alert_idx] = alert;
                    det.alert_head = (alert_idx + 1) % MAX_SEQUENCE_ALERTS;
                    if det.alert_count < MAX_SEQUENCE_ALERTS {
                        det.alert_count += 1;
                    }

                    state.completion_count = occurrence;
                    state.current_step = 0;
                    state.start_tsc = now_tsc;
                    state.active = false;

                    TOTAL_SEQUENCES_COMPLETED.fetch_add(1, Ordering::Relaxed);
                }

                det.active_states[state_idx] = state;
            }
        }
    }

    progressed
}

/// Retrieves recent sequence alerts.
///
/// # Returns
/// The number of alerts copied.
pub fn get_alerts(buffer: &mut [SequenceAlert], max_count: usize) -> usize {
    let det = SEQUENCE_DETECTOR.lock();
    let limit = max_count.min(buffer.len()).min(det.alert_count);
    let mut copied = 0usize;

    for i in 0..limit {
        let idx = if det.alert_head >= i + 1 {
            det.alert_head - i - 1
        } else {
            MAX_SEQUENCE_ALERTS - (i + 1 - det.alert_head)
        };
        if det.alerts[idx].valid {
            buffer[copied] = det.alerts[idx];
            copied += 1;
            if copied >= buffer.len() || copied >= max_count {
                break;
            }
        }
    }

    copied
}

/// Returns active sequence states.
///
/// # Returns
/// The number of states copied.
pub fn get_active_states(buffer: &mut [SequenceState], max_count: usize) -> usize {
    let det = SEQUENCE_DETECTOR.lock();
    let limit = max_count.min(buffer.len());
    let mut copied = 0usize;

    for i in 0..det.state_count {
        if det.active_states[i].active && copied < limit {
            buffer[copied] = det.active_states[i];
            copied += 1;
        }
    }

    copied
}

/// Resets all active sequences.
pub fn reset_active_sequences() {
    let mut det = SEQUENCE_DETECTOR.lock();
    for i in 0..det.state_count {
        det.active_states[i].active = false;
    }
}

/// Cleans up expired sequences (to be called periodically).
pub fn cleanup_expired() -> u32 {
    let mut det = SEQUENCE_DETECTOR.lock();
    let now_tsc = read_tsc();
    let mut cleaned = 0u32;

    for i in 0..det.state_count {
        let mut state = det.active_states[i];
        if !state.active {
            continue;
        }
        if state.def_index >= MAX_SEQUENCES || !det.def_used[state.def_index] {
            state.active = false;
            det.active_states[i] = state;
            cleaned += 1;
            continue;
        }

        let def = det.definitions[state.def_index];
        let step_idx = state.current_step as usize;
        let max_steps = (state.total_steps as usize).min(MAX_SEQUENCE_STEPS);
        if state.is_timed_out(now_tsc, def.global_timeout_tsc) {
            state.active = false;
            det.active_states[i] = state;
            cleaned += 1;
        } else if step_idx > 0 && step_idx < max_steps {
            let step = &def.steps[step_idx];
            if now_tsc.wrapping_sub(state.last_event_tsc) > step.timeout_tsc {
                state.active = false;
                det.active_states[i] = state;
                cleaned += 1;
            }
        } else {
            det.active_states[i] = state;
        }
    }

    if cleaned > 0 {
        TOTAL_SEQUENCES_TIMEOUT.fetch_add(cleaned as u64, Ordering::Relaxed);
    }

    cleaned
}

/// Sequence detector statistics.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SequenceStats {
    pub definition_count: usize,
    pub active_sequences: usize,
    pub total_events_processed: u64,
    pub total_sequences_completed: u64,
    pub total_sequences_timed_out: u64,
    pub alert_count: usize,
}

/// Returns the detector statistics.
pub fn get_sequence_stats() -> SequenceStats {
    let det = SEQUENCE_DETECTOR.lock();
    let mut active = 0usize;
    for i in 0..det.state_count {
        if det.active_states[i].active {
            active += 1;
        }
    }
    SequenceStats {
        definition_count: det.def_count,
        active_sequences: active,
        total_events_processed: TOTAL_EVENTS_PROCESSED.load(Ordering::Relaxed),
        total_sequences_completed: TOTAL_SEQUENCES_COMPLETED.load(Ordering::Relaxed),
        total_sequences_timed_out: TOTAL_SEQUENCES_TIMEOUT.load(Ordering::Relaxed),
        alert_count: det.alert_count,
    }
}

/// Initializes the sequence detector.
pub fn sequence_init() {
    let mut det = SEQUENCE_DETECTOR.lock();
    for i in 0..MAX_SEQUENCES {
        det.definitions[i] = SequenceDefinition::empty();
        det.def_used[i] = false;
        det.def_completions[i] = 0;
        det.active_states[i] = SequenceState::empty();
    }
    for i in 0..MAX_SEQUENCE_ALERTS {
        det.alerts[i] = SequenceAlert::empty();
    }
    det.def_count = 0;
    det.state_count = 0;
    det.alert_head = 0;
    det.alert_count = 0;

    TOTAL_EVENTS_PROCESSED.store(0, Ordering::Release);
    TOTAL_SEQUENCES_COMPLETED.store(0, Ordering::Release);
    TOTAL_SEQUENCES_TIMEOUT.store(0, Ordering::Release);
}
