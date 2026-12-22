# AI Team Workflow (Claude + Neo)

Exo-OS uses a multi-agent engineering pipeline driven by `tools/agents/orchestrate.py`. A single task instruction flows through planning, implementation, independent code review, real WSL quality gates, isolated QA, and supervision — while keeping `main` untouched until a human merges.

The binding rules followed by every agent live in [AGENTS.md](../../AGENTS.md). The original French handbook is [docs/EQUIPE-IA.md](../../docs/EQUIPE-IA.md).

---

## 1. Roles & Pipeline

| Stage | Agent / Component | Configured Model | Deliverable (in `.agents/runs/<id>/`) |
| :---: | :--- | :--- | :--- |
| 1 | `exo-architect` (Claude) | `opus` | `PLAN.md` (`READY` / `NEEDS_HUMAN`) |
| 2 | **Neo** — developer | `gemini-4-neon-high` (`agy.exe`) | Commits on branch `equipe/<id>` |
| 3 | `exo-reviewer` (Claude) | `opus` | `CODE_REVIEW_<n>.md` (`APPROVED` / `CHANGES_REQUESTED`) |
| 4 | **Neo** — fixer | `gemini-4-neon-high` (`agy.exe`) | Follow-up commits on `equipe/<id>` |
| 5 | Orchestrator (WSL) | *(deterministic)* | `gates/<round>/*.log` + `gates_summary.md` |
| 6 | `exo-qa` (Claude, isolated context) | `sonnet` | `qa/QA_REPORT_<n>.md` (`PASS` / `FAIL`) |
| 7 | `exo-supervisor` (Claude) | `opus` | `SUPERVISOR_<n>.md` (`ACCEPT` / `REJECT`) |

Default workflow (`autonomy = "hybrid"` in `.agents/config.toml`):

```text
new ─► ARCHITECT ─► [human plan approval] ─► BASELINE (gates on main)
    ─► NEO develops ─► REVIEW ─(changes)─► NEO fixes ─► REVIEW …
                        │ approved
                        ▼
                 QUALITY GATES ─► QA ─(fail)─► NEO fixes ─► REVIEW …
                                   │ pass
                                   ▼
                             SUPERVISOR ─(reject)─► NEO fixes ─► REVIEW …
                                   │ accept
                                   ▼
                        READY TO MERGE (manual human merge)
```

---

## 2. Hard Guardrails

1. **Never touch `main`.** Every task runs in its own git worktree (`../Exo-OS-worktrees/<id>/`) on branch `equipe/<id>`. No `git push`, no merge, no rebase of `main`, no history rewriting. Merging (`git merge --no-ff equipe/<id>`) is always performed by a human.
2. **Only Neo modifies code.** Claude agents run with `--permission-mode dontAsk`, a strict read-only tool allowlist (git commands must not use `-C`), and write access limited to the task directory. If a Claude agent modifies the worktree anyway, the orchestrator stashes the change and logs the incident; if it commits, the run stops.
3. **Never read or commit secrets.** `.secrets/`, Ed25519 signing keys, tokens, and credentials are strictly off-limits.
4. **Never hide errors.** Agents must not delete/`#[ignore]`/weaken tests, add `#[allow(...)]` to silence lints, swallow `Result`s (`let _ =`, `.ok()`, `unwrap_or_default()`), leave `todo!()`/`unimplemented!()`/stubs in delivered paths, or edit verification scripts (`tools/check_*.py`, `tools/audit_constants.py`, `tools/semgrep-rules/`, the `test` target of `Makefile`, `deny.toml`, or `tools/agents/`).
5. **Proofs over claims.** Quality gates run in WSL both on the baseline (`main`) and on the branch. A passing gate on the baseline that fails on the branch is a **blocking regression**. Pre-existing baseline failures are reported as existing debt.
6. **Locked verdicts.** Any review with `critical > 0` cannot be `APPROVED`. A QA `PASS` or supervisor `ACCEPT` is overridden if a blocking regression or `CRITICAL` finding remains.
7. **Max 3 fix cycles.** Beyond `max_fix_cycles = 3`, the task escalates to a human (`escalated`).
8. **Isolated QA.** `exo-qa` receives only the original task (`TASK.md`), the diff, and gate logs — not the plan or code review. It may run targeted tests in WSL.
9. **Code/doc conventions.** `unsafe { }` blocks require a `// SAFETY:` comment within the 4 preceding lines. Code comments and commit messages (Conventional Commits) are written in **English**; reports, plans, and task journals are written in **French**.

---

## 3. Quality Gates (`.agents/config.toml`)

All gates run in WSL with a native build cache at `~/.cache/exo-agents/{task_id}/target` (much faster than `/mnt/c`), except `boot-smoke`, which unsets `CARGO_TARGET_DIR` because the `Makefile` writes ISO outputs under the worktree's `target/`.

| Gate | Command | Blocking | Notes |
| :--- | :--- | :---: | :--- |
| `invariants` | `python3 tools/audit_constants.py --fail-on-warn && python3 tools/check_service_order.py && python3 tools/check_phoenix_strata.py` | Yes | 10 min timeout |
| `structure` | `python3 tools/check_crate_dag.py && python3 tools/check_ipc_policy_mirror.py && python3 tools/check_abi_sync.py && python3 tools/check_module_hygiene.py && python3 tools/check_arch_asm_border.py` | Yes | 10 min timeout |
| `workspace-check` | `cargo check --workspace --keep-going --quiet` | Yes | `--keep-going` keeps error counts order-independent vs baseline (40 min timeout) |
| `kernel-tests` | `make test` | Yes | 60 min timeout |
| `unsafe-contracts` | `python3 tools/scan_unsafe_contracts.py --dir all` | Yes | `compare = "exit_code_le"` (exit code = count of undocumented `unsafe` blocks) |
| `semgrep` | `semgrep --config tools/semgrep-rules/exoos.yaml kernel/ --error --quiet` | Yes | Skipped gracefully if `semgrep` is not installed |
| `boot-smoke` | `env -u CARGO_TARGET_DIR timeout -k 30s 80m make qemu-shell-smoke` | Yes | Full ISO build + QEMU boot on fresh ExoFS image (90 min timeout) |

Baseline results per base commit and gate config are cached under `.agents/baselines/`.

---

## 4. Environment Setup & Verification

Run the orchestrator from the repository root on Windows (Python 3.11+, stdlib only):

```powershell
python tools/agents/orchestrate.py doctor
python tools/agents/orchestrate.py doctor --smoke   # Also runs a minimal Claude CLI check
```

- **Claude CLI** must be logged into a subscription (`claude auth status` checks `subscriptionType`); otherwise `claude -p` bills API credits. Fix with `claude auth logout && claude auth login` or set `CLAUDE_CODE_OAUTH_TOKEN`.
- **Neo (`agy.exe`)** runs headless (`mode = "cli"`) using `gemini-4-neon-high` by default. Check quota with `agy usage` and available models with `agy models`. Set `mode = "manual"` under `[neo]` in `.agents/config.toml` to execute prompts yourself in Antigravity and resume afterward.
- **Seed files:** Because the `Makefile` compiles with `--locked`, `.agents/config.toml` copies gitignored lockfiles into each new worktree (`userspace/Cargo.lock`, `libs/Cargo.lock`, `libs/wayland-rs/Cargo.lock`, `libs/vendors/libc/Cargo.lock`, `exo-boot/Cargo.lock`, `tests/exo-compliance/Cargo.lock`).

---

## 5. CLI Reference

| Command | Action |
| :--- | :--- |
| `new "<instruction>"` | Create worktree/branch and run `exo-architect` |
| `new --file spec.md` | Same, reading the task specification from a file |
| `new … --id <id>` | Set an explicit task ID (default: date + slug) |
| `new … --autonomy hybrid\|auto\|assisted` | Override pause behavior (`auto` skips plan approval; merge is always manual) |
| `new … --gates a,b` or `--gates none` | Run only the listed quality gates (or skip all for quick tests) |
| `new … --mock '<json>'` | Dry-run pipeline without AI calls or WSL (e.g. `'{"reviewer":["CHANGES_REQUESTED","APPROVED"],"qa":["PASS"],"gates":["pass"]}'`) |
| `approve <id>` | Approve `PLAN.md` and run baseline → Neo → review → gates → QA → supervisor |
| `reject <id> "<feedback>"` | Reject the plan and ask `exo-architect` to replan with your feedback |
| `resume <id>` | Resume after a pause (manual Neo, error, or interruption) |
| `retry <id> "<instructions>"` | After escalation, grant one more fix cycle with explicit instructions for Neo |
| `rebaseline <id> [--gates a,b]` | Re-run selected gates on the base commit (and on the branch if QA is waiting) |
| `status [<id>]` | List all tasks, or show details and journal for `<id>` |
| `abort <id>` | Abort the task (keeps worktree and branch) |
| `cleanup <id> [--delete-branch]` | Remove the worktree and WSL build cache of a finished task (and branch if merged) |
| `doctor [--smoke]` | Check prerequisites and optionally smoke-test Claude CLI isolation |

---

## 6. Report Header Format & Severity

Every report (`PLAN.md`, `CODE_REVIEW_<n>.md`, `QA_REPORT_<n>.md`, `SUPERVISOR_<n>.md`) starts with a YAML header parsed by the orchestrator:

```yaml
---
verdict: APPROVED     # READY|NEEDS_HUMAN, APPROVED|CHANGES_REQUESTED, PASS|FAIL, ACCEPT|REJECT
critical: 0
major: 0
minor: 0
---
```

- **CRITICAL**: Security flaw, memory/data corruption, UB, boot regression, FS data loss, or masked error. Blocks delivery.
- **MAJOR**: Functional bug, architecture/plan violation, untested critical path, measurable performance regression.
- **MINOR**: Style, naming, documentation, small simplifications.

---

## 7. Directory Layout

```text
AGENTS.md                         Common rules (copied/frozen into each task run)
.claude/agents/exo-*.md           Claude role prompts (architect, reviewer, qa, supervisor)
.agents/config.toml               Autonomy, Neo/Claude settings, seed files, quality gates
.agents/prompts/neo-*.md          Prompt templates sent to Neo
.agents/runs/<id>/                Task workspace (gitignored): TASK.md, PLAN.md, reports, gates/, logs/, journal.md, state.json
.agents/baselines/                Cached baseline gate results (gitignored)
tools/agents/orchestrate.py       Orchestrator (Python 3.11+, stdlib only)
```

> **Timing note:** Creating a worktree takes ~3 min, each commit triggers `.git/hooks/pre-commit` (~2 min: `audit_constants`, `cargo-deny`, `semgrep`), and `boot-smoke` takes ~20 min+. Run one task at a time to avoid WSL/CPU contention.
