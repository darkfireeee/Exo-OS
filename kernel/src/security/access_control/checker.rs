// kernel/src/security/access_control/checker.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ACCESS CONTROL CHECKER — Unified entry point (v6)
// ═══════════════════════════════════════════════════════════════════════════════
//
// v6: replaces ipc/capability_bridge/ which is removed.
//     All modules (ipc/, fs/, process/, ...) call check_access()
//     instead of directly accessing capability::verify().
//
// RULE SEC-AC-01 (v6):
//   Any access to a protected object MUST go through check_access().
//   capability::verify() must only be called from this file.
//
// RULE SEC-AC-02:
//   check_access() ALWAYS logs — success and denial — via the audit module.
//
// VERIFICATION FLOW (v6):
//   any_module
//     -> security::access_control::check_access(table, token, kind, rights, caller)
//       -> security::capability::verify::verify(table, token, rights)  [INV-1]
//       -> security::audit  [log_event or log_security_violation]
// ═══════════════════════════════════════════════════════════════════════════════

// ─────────────────────────────────────────────────────────────────────────────
// init
// ─────────────────────────────────────────────────────────────────────────────

/// Initializes the access_control checker.
///
/// Called by `security::security_init()` at step 18 (v6 boot sequence).
/// Registers ObjectKind -> expected rights mappings in audit rules.
pub fn init() {
    // Register audit rules per object kind
    // (extensible: add an add_global_rule() per ObjectKind if needed)
    //
    // v6: no runtime dispatch table — rights are verified
    // directly by cap_verify(). This function exists for the boot
    // initialization hook (step 18) and for testability.
}
