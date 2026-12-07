#!/usr/bin/env python3
"""
Orchestrateur de l'équipe IA d'Exo-OS.

Rôles : Claude (architecte, reviewer, QA isolée, superviseur) et Neo (développeur,
correcteur). Les portes de qualité (build, tests, audits) sont exécutées par
l'orchestrateur lui-même dans WSL, sur la baseline puis sur la branche, pour que
personne ne puisse « déclarer » un test réussi.

    python tools/agents/orchestrate.py new "refactorise le fs d'exo"
    python tools/agents/orchestrate.py status [<id>]
    python tools/agents/orchestrate.py approve <id>
    python tools/agents/orchestrate.py reject <id> "retours sur le plan"
    python tools/agents/orchestrate.py resume <id>
    python tools/agents/orchestrate.py retry <id> "consigne pour Neo"
    python tools/agents/orchestrate.py abort <id>
    python tools/agents/orchestrate.py cleanup <id> [--delete-branch]
    python tools/agents/orchestrate.py doctor [--smoke]

Règles communes : AGENTS.md. Mode d'emploi : docs/EQUIPE-IA.md.
Python 3.11+ (bibliothèque standard uniquement), à lancer depuis Windows.
"""
from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import os
import re
import shlex
import shutil
import string
import subprocess
import sys
import time
import tomllib
import unicodedata
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
AGENTS_HOME = REPO / ".agents"
TASKS = AGENTS_HOME / "runs"
BASELINES = AGENTS_HOME / "baselines"
CONFIG_PATH = AGENTS_HOME / "config.toml"
PROMPTS = AGENTS_HOME / "prompts"
CLAUDE_AGENTS = REPO / ".claude" / "agents"
RULES_FILE = REPO / "AGENTS.md"  # copié (figé) dans chaque dossier de tâche

ROLES = {
    "architect": "exo-architect",
    "reviewer": "exo-reviewer",
    "qa": "exo-qa",
    "supervisor": "exo-supervisor",
}
ROLE_LABEL = {
    "architect": "l'architecte",
    "reviewer": "le reviewer",
    "qa": "la QA",
    "supervisor": "le superviseur",
    "human": "l'humain",
}
VERDICTS = {
    "architect": {"READY", "NEEDS_HUMAN"},
    "reviewer": {"APPROVED", "CHANGES_REQUESTED"},
    "qa": {"PASS", "FAIL"},
    "supervisor": {"ACCEPT", "REJECT"},
}
PHASE_LABEL = {
    "plan": "plan (architecte)",
    "plan_gate": "validation humaine du plan",
    "baseline": "portes de qualité sur la baseline",
    "develop": "développement (Neo)",
    "review": "revue de code",
    "fix": "corrections (Neo)",
    "gates": "portes de qualité",
    "qa": "QA",
    "supervise": "supervision",
    "escalated": "escalade humaine",
    "done": "prêt à merger",
    "aborted": "abandonnée",
}
TERMINAL = {"done", "aborted"}
# Commandes git en lecture seule autorisées aux agents Claude.
GIT_READ = [
    "Bash(git log:*)", "Bash(git show:*)", "Bash(git diff:*)", "Bash(git grep:*)",
    "Bash(git blame:*)", "Bash(git status:*)", "Bash(git rev-parse:*)", "Bash(git ls-files:*)",
]
PAUSE = None  # valeur de retour d'un handler : s'arrêter et attendre l'humain
# Les règles `Bash(git log:*)` ne couvrent que les commandes qui COMMENCENT par `git log` :
# `git -C <chemin> log` est refusé (et on n'autorise pas `git -C:*`, qui ouvrirait push/commit).
GIT_HINT = ("Le répertoire courant est déjà le dépôt de la tâche : lance git sans `-C` ni chemin "
            "(`git diff …`, `git log …`), sinon la commande sera refusée.")

DEFAULT_CONFIG = {
    "workflow": {
        "autonomy": "hybrid",
        "max_fix_cycles": 3,
        "base_branch": "main",
        "branch_prefix": "equipe/",
        "worktrees_dir": "../Exo-OS-worktrees",
        "baseline": True,
        "reuse_baseline": True,
    },
    "neo": {
        "mode": "manual",
        "command": [],
        "prompt_on_stdin": False,
        "run_in_wsl": False,
        "timeout_minutes": 120,
    },
    "claude": {
        "command": "claude",
        "timeout_minutes": 60,
        "models": {"architect": "opus", "reviewer": "opus", "qa": "sonnet", "supervisor": "opus"},
    },
    "gates_env": {"cargo_target_dir": "~/.cache/exo-agents/{task_id}/target"},
    "gates": [],
}


class OrchestratorError(Exception):
    """Erreur qui met la tâche en pause en attendant l'humain."""


# ─── Utilitaires ──────────────────────────────────────────────────────────────

def stamp() -> str:
    return dt.datetime.now().strftime("%Y-%m-%d %H:%M")


def log(msg: str) -> None:
    print(f"[{dt.datetime.now():%H:%M:%S}] {msg}", flush=True)


def merge(base: dict, over: dict) -> dict:
    out = dict(base)
    for k, v in over.items():
        out[k] = merge(out[k], v) if isinstance(v, dict) and isinstance(out.get(k), dict) else v
    return out


def load_config() -> dict:
    if not CONFIG_PATH.exists():
        raise OrchestratorError(f"Configuration absente : {CONFIG_PATH}")
    with CONFIG_PATH.open("rb") as f:
        return merge(DEFAULT_CONFIG, tomllib.load(f))


# Variables qu'une session Claude Code (CLI, app de bureau) injecte dans ses processus
# enfants. Héritées par `claude -p`, elles le font tourner comme un sous-processus de
# cette session (mode « simple », authentification par clé API uniquement) au lieu
# d'utiliser le login de l'utilisateur : on les retire pour que l'orchestrateur se
# comporte pareil, qu'il soit lancé depuis un terminal ou depuis une session Claude.
HOST_SESSION_VARS = {
    "CLAUDECODE", "CLAUDE_CODE_SIMPLE", "CLAUDE_CODE_ENTRYPOINT", "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_SESSION_ATTENDED", "CLAUDE_CODE_SDK_HAS_HOST_AUTH_REFRESH",
    "CLAUDE_CODE_EXECPATH", "CLAUDE_PID", "CLAUDE_CODE_CHILD_NOTES_DIR",
}
HOST_SESSION_PREFIXES = ("CLAUDE_CODE_HOST_", "CLAUDE_CODE_MESSAGING_", "CLAUDE_AGENT_SDK_")


def child_env() -> dict[str, str]:
    env = dict(os.environ)
    injected_by_host = "CLAUDE_CODE_SDK_HAS_HOST_AUTH_REFRESH" in env or "CLAUDE_CODE_CHILD_SESSION" in env
    for k in list(env):
        if k in HOST_SESSION_VARS or k.startswith(HOST_SESSION_PREFIXES):
            del env[k]
    if injected_by_host:
        env.pop("ANTHROPIC_BASE_URL", None)
    return env


def run(cmd: list[str], *, cwd: Path | None = None, input_text: str | None = None,
        timeout: float | None = None, merge_stderr: bool = False,
        env: dict[str, str] | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(
        cmd, cwd=cwd, input=input_text, timeout=timeout, env=env,
        stdin=None if input_text is not None else subprocess.DEVNULL,
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT if merge_stderr else subprocess.PIPE,
        text=True, encoding="utf-8", errors="replace",
    )


def git(*args: str, cwd: Path = REPO, check: bool = True) -> str:
    r = run(["git", *args], cwd=cwd)
    if check and r.returncode != 0:
        raise OrchestratorError(f"git {' '.join(args)} a échoué : {(r.stderr or r.stdout).strip()}")
    return r.stdout.strip()


def to_wsl(p: Path | str) -> str:
    s = str(Path(p).resolve())
    m = re.match(r"^([A-Za-z]):[\\/](.*)$", s)
    if not m:
        return s.replace("\\", "/")
    return f"/mnt/{m.group(1).lower()}/" + m.group(2).replace("\\", "/")


def to_rule_path(p: Path | str) -> str:
    """Chemin absolu au format des règles de permission de Claude Code (//c/...)."""
    s = str(Path(p).resolve())
    m = re.match(r"^([A-Za-z]):[\\/](.*)$", s)
    if m:
        return f"//{m.group(1).lower()}/" + m.group(2).replace("\\", "/")
    return "/" + s


def slugify(text: str, limit: int = 40) -> str:
    t = unicodedata.normalize("NFKD", text).encode("ascii", "ignore").decode().lower()
    t = re.sub(r"[^a-z0-9]+", "-", t).strip("-")
    return t[:limit].rstrip("-") or "tache"


def to_int(v) -> int:
    try:
        return int(str(v).strip())
    except (TypeError, ValueError):
        return 0


def minutes(seconds: float) -> str:
    return f"{seconds / 60:.1f} min" if seconds >= 60 else f"{seconds:.0f} s"


def read_frontmatter(path: Path) -> dict | None:
    """Lit l'en-tête YAML simple (clé: valeur) en tête d'un rapport."""
    if not path.exists():
        return None
    text = path.read_text("utf-8", errors="replace").lstrip("﻿")
    m = re.search(r"^---[ \t]*\n(.*?)\n---[ \t]*$", text, re.S | re.M)
    if not m or text[: m.start()].count("\n") > 15:
        return None
    data: dict[str, str] = {}
    for line in m.group(1).splitlines():
        line = line.split("#", 1)[0].strip()
        if ":" in line:
            k, v = line.split(":", 1)
            data[k.strip().lower()] = v.strip().strip("\"'")
    return data if "verdict" in data else None


def pid_alive(pid: int) -> bool:
    if pid <= 0:
        return False
    if os.name == "nt":
        r = run(["tasklist", "/FI", f"PID eq {pid}", "/NH", "/FO", "CSV"])
        return f'"{pid}"' in r.stdout
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False


# ─── Tâche ────────────────────────────────────────────────────────────────────

class Task:
    def __init__(self, task_id: str, cfg: dict):
        self.id = task_id
        self.cfg = cfg
        self.dir = TASKS / task_id
        self.state_path = self.dir / "state.json"
        if not self.state_path.exists():
            raise OrchestratorError(f"Tâche inconnue : {task_id} (voir `status`).")
        self.st: dict = json.loads(self.state_path.read_text("utf-8"))
        only = self.st.get("gates_only")
        if only is not None:  # --gates : sous-ensemble choisi à la création de la tâche
            self.cfg = {**cfg, "gates": [g for g in cfg["gates"] if g["name"] in only]}

    # chemins
    @property
    def worktree(self) -> Path:
        return Path(self.st["worktree"])

    @property
    def wsl_workdir(self) -> str:
        return to_wsl(self.worktree)

    @property
    def target_dir(self) -> str:
        t = self.cfg["gates_env"]["cargo_target_dir"].replace("{task_id}", self.id)
        if t.startswith("~"):
            t = self.st.get("wsl_home", "/root") + t[1:]
        return t

    @property
    def mock(self) -> dict | None:
        return self.st.get("mock")

    def path(self, *parts: str) -> Path:
        return self.dir.joinpath(*parts)

    def save(self) -> None:
        tmp = self.state_path.with_suffix(".tmp")
        tmp.write_text(json.dumps(self.st, indent=2, ensure_ascii=False), "utf-8")
        tmp.replace(self.state_path)

    def journal(self, line: str) -> None:
        with self.path("journal.md").open("a", encoding="utf-8") as f:
            f.write(f"- {stamp()} · {line}\n")

    def pause(self, reason: str) -> None:
        self.st["status"] = "awaiting_human"
        self.st["waiting_reason"] = reason
        self.save()
        self.journal("PAUSE · " + reason.splitlines()[0])
        log("⏸  " + reason.replace("\n", "\n    "))

    def max_cycles(self) -> int:
        return int(self.cfg["workflow"]["max_fix_cycles"]) + int(self.st.get("extra_cycles", 0))

    def cli(self, sub: str, quoted: str = "") -> str:
        extra = f' "{quoted}"' if quoted else ""
        return f"python tools/agents/orchestrate.py {sub} {self.id}{extra}"


class TaskLock:
    def __init__(self, task: Task):
        self.path = task.path(".lock")

    def __enter__(self):
        if self.path.exists():
            pid = to_int(self.path.read_text().strip())
            if pid_alive(pid) and pid != os.getpid():
                raise OrchestratorError(f"Cette tâche est déjà en cours d'exécution (pid {pid}).")
        self.path.write_text(str(os.getpid()))
        return self

    def __exit__(self, *exc):
        self.path.unlink(missing_ok=True)
        return False


# ─── Agents Claude ────────────────────────────────────────────────────────────

def load_agent_def(role: str) -> tuple[str, str, str, list[str]]:
    name = ROLES[role]
    path = CLAUDE_AGENTS / f"{name}.md"
    text = path.read_text("utf-8").lstrip("﻿")
    m = re.match(r"^---\s*\n(.*?)\n---\s*\n(.*)$", text, re.S)
    if not m:
        raise OrchestratorError(f"Définition d'agent invalide : {path}")
    meta = {}
    for line in m.group(1).splitlines():
        if ":" in line:
            k, v = line.split(":", 1)
            meta[k.strip()] = v.strip()
    tools = [t.strip() for t in meta.get("tools", "").split(",") if t.strip()]
    return name, meta.get("description", ""), m.group(2).strip(), tools


def claude_cmd(cfg: dict, role: str, model: str, add_dirs: list[Path], write_dirs: list[Path],
               extra_allowed: list[str]) -> list[str]:
    exe = shutil.which(cfg["claude"]["command"])
    if not exe:
        raise OrchestratorError(f"CLI Claude introuvable : « {cfg['claude']['command']} ».")
    name, desc, body, tools = load_agent_def(role)
    agents = {name: {"description": desc, "prompt": body, "tools": tools, "model": model}}
    allowed = ["Read", "Grep", "Glob", *GIT_READ, *extra_allowed]
    for d in write_dirs:
        rp = to_rule_path(d)
        allowed += [f"Edit({rp}/**)", f"Write({rp}/**)"]
    cmd = [exe, "-p", "--model", model, "--agents", json.dumps(agents), "--agent", name,
           "--permission-mode", "dontAsk", "--output-format", "json", "--no-session-persistence"]
    for d in add_dirs:
        cmd += ["--add-dir", str(d)]
    cmd += ["--allowedTools", *allowed]
    return cmd


def run_claude(task: Task, role: str, prompt: str, out_file: Path, *, add_dirs: list[Path],
               write_dirs: list[Path], extra_allowed: list[str] | None = None, label: str) -> dict:
    """Lance un agent Claude headless, deux tentatives si le rapport n'est pas produit."""
    model = task.cfg["claude"]["models"].get(role, "opus")
    logs = task.path("logs")
    logs.mkdir(exist_ok=True)
    before = worktree_fingerprint(task)
    res: dict = {}
    for attempt in (1, 2):
        out_file.unlink(missing_ok=True)
        log(f"▶  {ROLE_LABEL[role]} ({model}) — {label}" + (f", tentative {attempt}" if attempt > 1 else ""))
        t0 = time.time()
        if task.mock:
            res = mock_claude(task, role, out_file)
        else:
            cmd = claude_cmd(task.cfg, role, model, add_dirs, write_dirs, extra_allowed or [])
            try:
                r = run(cmd, cwd=task.worktree, input_text=prompt,
                        timeout=task.cfg["claude"]["timeout_minutes"] * 60, env=child_env())
                stdout, stderr, code = r.stdout, r.stderr, r.returncode
            except subprocess.TimeoutExpired:
                stdout, stderr, code = "", "TIMEOUT", -1
            (logs / f"{label}.prompt.md").write_text(prompt, "utf-8")
            (logs / f"{label}.json").write_text(stdout, "utf-8")
            if stderr:
                (logs / f"{label}.stderr.txt").write_text(stderr, "utf-8")
            res = {"code": code, "error": None, "cost": 0.0}
            try:
                payload = json.loads(stdout.strip().splitlines()[-1]) if stdout.strip() else {}
            except (json.JSONDecodeError, IndexError):
                payload = {}
            res["cost"] = float(payload.get("total_cost_usd") or 0.0)
            if code != 0 or payload.get("is_error") or not payload:
                res["error"] = (payload.get("result") or stderr or f"code {code}").strip()[:500]
        res["duration"] = time.time() - t0
        res["log"] = str(logs / f"{label}.json")
        if out_file.exists():
            break
        log(f"   aucun rapport produit ({res.get('error') or 'sans erreur explicite'})")
    enforce_readonly(task, before, role)
    return res


def expect_report(path: Path, role: str, res: dict) -> dict:
    fm = read_frontmatter(path)
    if fm is None:
        raise OrchestratorError(
            f"{ROLE_LABEL[role].capitalize()} n'a pas produit de rapport valide ({path.name}, en-tête YAML "
            f"« verdict: … » attendu). Erreur : {res.get('error') or 'aucune'}. Log : {res.get('log')}")
    verdict = fm.get("verdict", "").upper()
    if verdict not in VERDICTS[role]:
        raise OrchestratorError(
            f"Verdict « {verdict} » invalide dans {path.name} (attendu : {', '.join(sorted(VERDICTS[role]))}).")
    fm["verdict"] = verdict
    for k in ("critical", "major", "minor"):
        fm[k] = to_int(fm.get(k))
    return fm


def fmt_res(res: dict) -> str:
    s = minutes(res.get("duration", 0))
    if res.get("cost"):
        s += f" · ≈{res['cost']:.2f} $ équiv. API"
    return s


def worktree_fingerprint(task: Task) -> tuple[str, str]:
    return (git("rev-parse", "HEAD", cwd=task.worktree),
            git("status", "--porcelain", cwd=task.worktree))


def enforce_readonly(task: Task, before: tuple[str, str], role: str) -> None:
    """Un agent Claude n'a pas le droit de toucher au code : on met de côté ses changements."""
    head, status = worktree_fingerprint(task)
    if status and status != before[1]:
        git("stash", "push", "-u", "-m", f"equipe: modifications interdites de {role}", cwd=task.worktree)
        task.journal(f"ALERTE · {ROLE_LABEL[role]} a modifié le worktree : changements mis de côté (git stash).")
        log(f"⚠  {ROLE_LABEL[role]} a modifié le worktree : changements mis de côté (git stash list).")
    if head != before[0]:
        raise OrchestratorError(
            f"{ROLE_LABEL[role].capitalize()} a créé des commits ({before[0][:10]} → {head[:10]}), "
            "ce qui est interdit. Inspecte la branche avant de reprendre.")


# ─── Neo ──────────────────────────────────────────────────────────────────────

def neo_path(task: Task, p: Path | str) -> str:
    """Chemin tel que Neo le verra : /mnt/c/... s'il tourne dans WSL, sinon C:/... (slashs avant)."""
    return to_wsl(p) if task.cfg["neo"].get("run_in_wsl") else Path(p).resolve().as_posix()


def neo_vars(task: Task) -> dict:
    return {
        "task_id": task.id, "workdir": neo_path(task, task.worktree), "wsl_workdir": task.wsl_workdir,
        "branch": task.st["branch"], "task_dir": neo_path(task, task.dir), "cargo_target_dir": task.target_dir,
        "max_cycles": str(task.max_cycles()), "cycle": str(task.st["cycle"]),
    }


def render_prompt(name: str, values: dict) -> str:
    text = (PROMPTS / name).read_text("utf-8")
    return string.Template(text).safe_substitute(values)


def launch_neo(task: Task, prompt: str, label: str, head_before: str | None = None,
               main_before: str | None = None):
    """Lance Neo (mode cli) ou se met en pause (mode manual). Retourne PAUSE ou True."""
    pdir = task.path("prompts")
    pdir.mkdir(exist_ok=True)
    prompt_file = pdir / f"{label}.md"
    prompt_file.write_text(prompt, "utf-8")
    task.st["neo_pending"] = {
        "label": label,
        "head_before": head_before or git("rev-parse", "HEAD", cwd=task.worktree),
        "main_before": main_before or git("rev-parse", task.cfg["workflow"]["base_branch"]),
    }
    task.save()

    if task.mock:
        mock_neo(task, label)
        return True

    neo = task.cfg["neo"]
    if neo["mode"] != "cli" or not neo["command"]:
        task.pause(
            f"À Neo de jouer ({label}). Donne-lui la consigne :\n"
            f"  {prompt_file}\n"
            f"dans le worktree {task.worktree} (branche {task.st['branch']}).\n"
            f"Quand Neo a fini et commité → {task.cli('resume')}")
        return PAUSE

    in_wsl = bool(neo.get("run_in_wsl"))
    values = {
        "workdir": task.wsl_workdir if in_wsl else str(task.worktree),
        "prompt_file": to_wsl(prompt_file) if in_wsl else str(prompt_file),
        "task_dir": to_wsl(task.dir) if in_wsl else str(task.dir),
        "branch": task.st["branch"], "task_id": task.id,
    }
    cmd = [str(part) for part in neo["command"]]
    for k, v in values.items():
        cmd = [part.replace("{" + k + "}", v) for part in cmd]
    if in_wsl:
        cmd = ["wsl", "--cd", task.wsl_workdir, "-e", *cmd]
    else:
        exe = shutil.which(cmd[0])
        if not exe:
            raise OrchestratorError(f"Commande Neo introuvable : « {cmd[0]} » (voir [neo] dans .agents/config.toml).")
        cmd[0] = exe
    log(f"▶  Neo — {label}")
    t0 = time.time()
    try:
        r = run(cmd, cwd=task.worktree, input_text=prompt if neo.get("prompt_on_stdin") else None,
                timeout=neo["timeout_minutes"] * 60, merge_stderr=True, env=child_env())
        out, code = r.stdout, r.returncode
    except subprocess.TimeoutExpired:
        out, code = "TIMEOUT", -1
    logs = task.path("logs")
    logs.mkdir(exist_ok=True)
    (logs / f"neo-{label}.log").write_text(f"$ {shlex.join(cmd)}\n# exit={code}\n\n{out}", "utf-8")
    task.st["neo_pending"]["duration"] = time.time() - t0
    task.st["neo_pending"]["exit"] = code
    return True


def finish_neo(task: Task) -> None:
    """Vérifie le travail de Neo : bonne branche, commits présents, worktree propre."""
    p = task.st["neo_pending"]
    wt = task.worktree
    cli_mode = not task.mock and task.cfg["neo"]["mode"] == "cli" and task.cfg["neo"]["command"]

    def fail(msg: str):
        if cli_mode:  # au prochain `resume`, Neo sera relancé
            task.st["neo_pending"] = None
            if p["label"].startswith("fix"):
                task.st["cycle"] = max(0, task.st["cycle"] - 1)
            task.save()
        raise OrchestratorError(msg)

    branch_now = git("rev-parse", "--abbrev-ref", "HEAD", cwd=wt)
    if branch_now != task.st["branch"]:
        fail(f"Le worktree n'est plus sur {task.st['branch']} (actuellement « {branch_now} »).")
    main_now = git("rev-parse", task.cfg["workflow"]["base_branch"])
    if main_now != p["main_before"]:
        task.journal(f"ALERTE · {task.cfg['workflow']['base_branch']} a bougé pendant le passage de Neo "
                     f"({p['main_before'][:10]} → {main_now[:10]}) : vérifie que ce n'est pas Neo.")
        log("⚠  la branche de base a bougé pendant le passage de Neo : à vérifier.")
    if git("status", "--porcelain", cwd=wt):
        git("add", "-A", cwd=wt)
        r = run(["git", "commit", "-q", "-m",
                 f"chore(equipe): commit uncommitted changes left by Neo ({p['label']})"], cwd=wt)
        if r.returncode != 0:
            fail(f"Neo a laissé des changements non commités et le commit automatique a échoué :\n"
                 f"{(r.stdout + r.stderr).strip()[-1500:]}")
        task.journal("NEO · changements non commités : commit automatique par l'orchestrateur")
    n = to_int(git("rev-list", "--count", f"{p['head_before']}..HEAD", cwd=wt))
    if n == 0:
        fail(f"Neo n'a produit aucun commit ({p['label']}). Log : logs/neo-{p['label']}.log")
    stat = git("diff", "--shortstat", f"{p['head_before']}..HEAD", cwd=wt)
    extra = f" · {minutes(p['duration'])}" if p.get("duration") else ""
    task.journal(f"NEO {p['label']} · {n} commit(s) · {stat}{extra}")
    log(f"✓  Neo {p['label']} : {n} commit(s), {stat}")
    task.st["neo_pending"] = None
    task.save()


# ─── Portes de qualité ────────────────────────────────────────────────────────

def gates_key(task: Task, sha: str) -> str:
    blob = json.dumps([task.cfg["gates"], task.cfg["gates_env"]], sort_keys=True).encode()
    return f"{sha[:16]}-{hashlib.sha256(blob).hexdigest()[:10]}"


def run_one_gate(task: Task, gate: dict, out_dir: Path) -> dict:
    log_path = out_dir / f"{gate['name']}.log"
    t0 = time.time()
    if task.mock:
        code, text = mock_gate(task, gate, out_dir.name)
    else:
        script = (f"cd {shlex.quote(task.wsl_workdir)} && export CARGO_TARGET_DIR={shlex.quote(task.target_dir)}"
                  f" && mkdir -p \"$CARGO_TARGET_DIR\" && ( {gate['cmd']} )")
        try:
            r = run(["wsl", "-e", "bash", "-lc", script], merge_stderr=True,
                    timeout=gate.get("timeout_minutes", 30) * 60)
            code, text = r.returncode, r.stdout
        except subprocess.TimeoutExpired as e:
            raw = e.stdout or ""
            text = (raw.decode("utf-8", "replace") if isinstance(raw, bytes) else raw) + "\n[orchestrateur] TIMEOUT"
            code = 124
    duration = time.time() - t0
    log_path.write_text(f"$ {gate['cmd']}\n# exit={code} · durée={minutes(duration)}\n\n{text}", "utf-8")
    passed = sum(int(x) for x in re.findall(r"^test result: \w+\. (\d+) passed", text, re.M))
    return {
        "exit": code,
        "duration": duration,
        "failed_tests": sorted(set(re.findall(r"^test (\S+) \.\.\. FAILED", text, re.M))),
        "errors": len(re.findall(r"^error(?:\[E\d+\])?:", text, re.M)),
        "passed": passed,
        "log": str(log_path.relative_to(task.dir)).replace("\\", "/"),
    }


def run_gates(task: Task, round_name: str) -> dict:
    out_dir = task.path("gates", round_name)
    out_dir.mkdir(parents=True, exist_ok=True)
    results = {}
    for gate in task.cfg["gates"]:
        log(f"▶  porte « {gate['name']} » ({round_name})")
        results[gate["name"]] = res = run_one_gate(task, gate, out_dir)
        log(f"   exit={res['exit']} · {minutes(res['duration'])}"
            + (f" · {res['passed']} tests OK" if res["passed"] else "")
            + (f" · échecs : {', '.join(res['failed_tests'][:5])}" if res["failed_tests"] else ""))
    (out_dir / "results.json").write_text(json.dumps(results, indent=2), "utf-8")
    return results


def classify(gate: dict, b: dict | None, c: dict) -> tuple[str, str]:
    if c["exit"] == 0:
        if b is not None and b["exit"] != 0:
            return "FIXED", "échouait sur la baseline, passe maintenant"
        if b is not None and b.get("passed") and c.get("passed", 0) < b["passed"]:
            return "PASS_FEWER_TESTS", f"tests réussis : {b['passed']} → {c['passed']} (tests supprimés ?)"
        return "PASS", ""
    if b is None:
        return "FAIL", "pas de baseline pour comparer"
    if b["exit"] == 0:
        failed = ", ".join(c["failed_tests"][:20])
        return "REGRESSION", "passait sur la baseline" + (f" ; tests en échec : {failed}" if failed else "")
    new_failed = sorted(set(c["failed_tests"]) - set(b["failed_tests"]))
    if new_failed:
        return "REGRESSION", "nouveaux tests en échec : " + ", ".join(new_failed[:20])
    if c["errors"] > b["errors"]:
        return "REGRESSION", f"erreurs de compilation : {b['errors']} → {c['errors']}"
    if gate.get("compare") == "exit_code_le" and c["exit"] > b["exit"]:
        return "REGRESSION", f"code de sortie {b['exit']} → {c['exit']} (aggravation)"
    if b.get("passed") and c.get("passed", 0) < b["passed"]:
        return "REGRESSION", f"tests réussis : {b['passed']} → {c['passed']}"
    return "PREEXISTING", "échouait déjà sur la baseline (dette existante)"


def summarize_gates(task: Task, round_name: str, results: dict) -> tuple[list[str], str]:
    base = task.st.get("baseline") or {}
    rows, details, blocking = [], [], []
    for gate in task.cfg["gates"]:
        n = gate["name"]
        b, c = base.get(n), results[n]
        status, detail = classify(gate, b, c)
        is_blocking = gate.get("blocking", True) and status in ("REGRESSION", "FAIL")
        if is_blocking:
            blocking.append(n)
        bcell = "—" if b is None else ("ok" if b["exit"] == 0 else f"échec ({b['exit']})")
        ccell = "ok" if c["exit"] == 0 else f"échec ({c['exit']})"
        mark = f"**{status}**" if status in ("REGRESSION", "FAIL", "PASS_FEWER_TESTS") else status
        rows.append(f"| {n} | {'oui' if gate.get('blocking', True) else 'non'} | {bcell} | {ccell} | {mark} "
                    f"| {c['passed'] or ''} | {minutes(c['duration'])} | `{c['log']}` |")
        if detail:
            details.append(f"- **{n}** : {detail}")
    md = [
        f"# Portes de qualité — tour `{round_name}` (comparé à la baseline)",
        "",
        f"Branche `{task.st['branch']}` @ `{git('rev-parse', '--short', 'HEAD', cwd=task.worktree)}`, "
        f"baseline `{task.st['base_sha'][:10]}`. Exécutées par l'orchestrateur dans WSL "
        f"(`CARGO_TARGET_DIR={task.target_dir}`).",
        "",
        "| Porte | Bloquante | Baseline | Branche | Statut | Tests OK | Durée | Log |",
        "|---|---|---|---|---|---|---|---|",
        *rows,
        "",
        "## Détails",
        *(details or ["- rien à signaler"]),
        *([] if task.cfg["gates"] else ["", "**Aucune porte de qualité pour cette tâche (`--gates none`) : la QA doit apporter elle-même toutes les preuves d'exécution.**"]),
        "",
        ("**Régressions bloquantes : " + ", ".join(blocking) + "**") if blocking
        else "**Aucune régression bloquante.**",
        "",
    ]
    text = "\n".join(md)
    task.path("gates", round_name, "summary.md").write_text(text, "utf-8")
    task.path("gates_summary.md").write_text(text, "utf-8")
    return blocking, text


# ─── Phases ───────────────────────────────────────────────────────────────────

def h_plan(task: Task):
    v = task.st.get("plan_version", 0) + 1
    plan = task.path("PLAN.md")
    feedback = ""
    if v > 1:
        feedback = (f"   Une version précédente du plan a été refusée : lis le plan refusé "
                    f"`{task.path(f'PLAN.v{v - 1}.md')}` et les retours de l'humain "
                    f"`{task.path('PLAN_FEEDBACK.md')}`, et tiens-en compte.\n")
    prompt = (
        f"Tâche `{task.id}`. Le répertoire courant est un worktree propre de "
        f"`{task.cfg['workflow']['base_branch']}` @ `{task.st['base_sha'][:10]}` : c'est le code à analyser.\n\n"
        f"1. Lis les règles communes : `{task.path('AGENTS.md')}`.\n"
        f"2. Lis la demande de l'humain : `{task.path('TASK.md')}`.\n{feedback}"
        f"3. Analyse le code, puis écris le plan dans **`{plan}`** (en-tête YAML obligatoire).\n\n"
        f"Pour le plan de test : build et tests passent par WSL. Chemin WSL du worktree : "
        f"`{task.wsl_workdir}` ; dossier de build : `CARGO_TARGET_DIR={task.target_dir}`.\n"
        f"{GIT_HINT}\nNe modifie aucun fichier du worktree."
    )
    res = run_claude(task, "architect", prompt, plan, add_dirs=[task.dir], write_dirs=[task.dir],
                     label=f"architect-v{v}")
    fm = expect_report(plan, "architect", res)
    task.st["plan_version"] = v
    task.journal(f"PLAN v{v} · {fm['verdict']} · {fmt_res(res)}")
    log(f"✓  plan v{v} : {fm['verdict']} → {plan}")
    if fm["verdict"] == "NEEDS_HUMAN":
        task.st["phase"] = "plan_gate"
        task.pause(
            f"L'architecte a des questions bloquantes (section « Questions pour l'humain » de {plan}).\n"
            f"→ réponds : {task.cli('reject', 'tes réponses')}  (re-planification)\n"
            f"→ ou continue quand même : {task.cli('approve')}")
        return PAUSE
    if task.st["autonomy"] == "auto":
        return "baseline"
    task.st["phase"] = "plan_gate"
    return h_plan_gate(task)


def h_plan_gate(task: Task):
    task.pause(
        f"Plan prêt, à valider : {task.path('PLAN.md')}\n"
        f"→ valider : {task.cli('approve')}\n"
        f"→ refuser avec retours : {task.cli('reject', 'tes retours')}")
    return PAUSE


def h_baseline(task: Task):
    if not task.cfg["workflow"].get("baseline", True):
        task.st["baseline"] = {}
        task.journal("BASELINE · désactivée (toute porte en échec sera bloquante)")
        return "develop"
    key = gates_key(task, task.st["base_sha"])
    cache = BASELINES / key
    if task.cfg["workflow"].get("reuse_baseline", True) and (cache / "results.json").exists() and not task.mock:
        shutil.copytree(cache, task.path("gates", "baseline"), dirs_exist_ok=True)
        results = json.loads((cache / "results.json").read_text("utf-8"))
        task.journal(f"BASELINE · réutilisée depuis le cache ({key})")
        log(f"✓  baseline réutilisée ({key})")
    else:
        results = run_gates(task, "baseline")
        if not task.mock:
            shutil.copytree(task.path("gates", "baseline"), cache, dirs_exist_ok=True)
    task.st["baseline"] = results
    ok = [n for n, r in results.items() if r["exit"] == 0]
    ko = [n for n, r in results.items() if r["exit"] != 0]
    task.journal(f"BASELINE · {len(ok)} ok" + (f", déjà en échec : {', '.join(ko)}" if ko else ""))
    return "develop"


def neo_step(task: Task, prompt_name: str, label: str, values: dict):
    """Lance Neo puis vérifie son travail. Retourne True si fini, PAUSE sinon."""
    pending = task.st.get("neo_pending")
    keep: dict = {}
    if pending:
        cli_mode = not task.mock and task.cfg["neo"]["mode"] == "cli" and task.cfg["neo"]["command"]
        if not (cli_mode and "exit" not in pending):
            finish_neo(task)  # mode manuel : Neo a travaillé, on vérifie
            return True
        # Mode CLI sans code de sortie : le passage précédent a été interrompu (session
        # fermée, Ctrl+C…). On relance Neo en gardant le point de départ, pour compter
        # aussi les commits qu'il aurait déjà faits.
        task.journal(f"NEO {pending['label']} · passage précédent interrompu : relance de Neo")
        log(f"↻  le passage précédent de Neo ({pending['label']}) a été interrompu : relance")
        keep = {"head_before": pending["head_before"], "main_before": pending["main_before"]}
    prompt = render_prompt(prompt_name, {**neo_vars(task), **values})
    if launch_neo(task, prompt, label, **keep) is PAUSE:
        return PAUSE
    finish_neo(task)
    return True


def h_develop(task: Task):
    if neo_step(task, "neo-develop.md", "develop", {}) is PAUSE:
        return PAUSE
    return "review"


def request_fix(task: Task, source: str, report: Path) -> str:
    task.st["fix_request"] = {"source": source, "report": str(report)}
    return "fix"


def h_fix(task: Task):
    req = task.st["fix_request"]
    if not task.st.get("neo_pending"):
        if task.st["cycle"] >= task.max_cycles():
            critical = task.st.get("last_review_critical", 0)
            task.st["phase"] = "escalated"
            task.pause(
                f"Limite de {task.max_cycles()} cycles de correction atteinte. Dernier refus : "
                f"{ROLE_LABEL[req['source']]}, {req['report']}"
                + (f"\nTrouvaille(s) CRITICAL ouverte(s) : {critical} → livraison bloquée." if critical else "")
                + f"\n→ un cycle de plus avec tes consignes : {task.cli('retry', 'consigne')}"
                f"\n→ re-planifier : {task.cli('reject', 'retours')}"
                f"\n→ abandonner : {task.cli('abort')}")
            return PAUSE
        task.st["cycle"] += 1
    extra = []
    if req["source"] in ("qa", "supervisor"):
        extra.append(f"Résultats réels des portes de qualité : `{neo_path(task, task.path('gates_summary.md'))}` "
                     f"et les logs de `{neo_path(task, task.path('gates'))}`.")
    if req["source"] == "human":
        prev = task.st.get("last_refusal_report")
        if prev:
            extra.append(f"Le dernier rapport de refus, pour le contexte : `{neo_path(task, prev)}`.")
    if task.path("NEO_NOTES.md").exists():
        extra.append(f"Tes notes précédentes : `{neo_path(task, task.path('NEO_NOTES.md'))}`.")
    extra = [f"{i}. {line}" for i, line in enumerate(extra, start=4)]
    values = {
        "source_role": ROLE_LABEL[req["source"]],
        "report_file": neo_path(task, req["report"]),
        "extra_context": ("\n".join(extra) + "\n") if extra else "",
    }
    if neo_step(task, "neo-fix.md", f"fix-{task.st['cycle']}", values) is PAUSE:
        return PAUSE
    task.st["last_fix"] = req
    return "review"


def write_change_snapshot(task: Task) -> tuple[Path, Path]:
    """Diff et commits de la branche, extraits par l'orchestrateur (source fiable pour les agents)."""
    sha = task.st["base_sha"]
    d = task.path("changes")
    d.mkdir(exist_ok=True)
    diff = d / "diff.patch"
    commits = d / "commits.txt"
    diff.write_text(git("diff", "--stat", f"{sha}...HEAD", cwd=task.worktree) + "\n\n"
                    + git("diff", f"{sha}...HEAD", cwd=task.worktree) + "\n", "utf-8")
    commits.write_text(git("log", "--format=%h %ad%n    %s%n%b", "--date=short", f"{sha}..HEAD",
                           cwd=task.worktree) + "\n", "utf-8")
    return diff, commits


def h_review(task: Task):
    n = task.st["review_n"] + 1
    out = task.path(f"CODE_REVIEW_{n}.md")
    sha = task.st["base_sha"]
    diff, commits = write_change_snapshot(task)
    ctx = []
    if n > 1:
        ctx.append(f"- Revue précédente : `{task.path(f'CODE_REVIEW_{n - 1}.md')}`.")
    fx = task.st.get("last_fix")
    if fx:
        ctx.append(f"- Neo vient de corriger le rapport `{fx['report']}` (émis par {ROLE_LABEL[fx['source']]}) : "
                   "vérifie que chaque point a été réellement traité, sans contournement.")
    if task.path("NEO_NOTES.md").exists():
        ctx.append(f"- Notes de Neo (contestations, blocages) : `{task.path('NEO_NOTES.md')}`.")
    prompt = (
        f"Tâche `{task.id}`, revue n°{n}. Branche `{task.st['branch']}` dans le répertoire courant ; "
        f"base `{sha}` ({task.cfg['workflow']['base_branch']}).\n\n"
        f"- Règles : `{task.path('AGENTS.md')}`\n- Demande : `{task.path('TASK.md')}`\n"
        f"- Plan (le contrat) : `{task.path('PLAN.md')}`\n"
        f"- Diff à relire, déjà extrait : `{diff}` ; commits : `{commits}`. Tu peux aussi lancer "
        f"`git diff {sha}...HEAD`, `git log {sha}..HEAD` ou `git show …`.\n"
        + ("\n".join(ctx) + "\n" if ctx else "")
        + f"\n{GIT_HINT}\n"
        + f"\nÉcris ta revue dans **`{out}`** (en-tête YAML obligatoire). Ne modifie aucun fichier du worktree."
    )
    res = run_claude(task, "reviewer", prompt, out, add_dirs=[task.dir], write_dirs=[task.dir],
                     label=f"review-{n}")
    fm = expect_report(out, "reviewer", res)
    verdict = fm["verdict"]
    if verdict == "APPROVED" and fm["critical"] > 0:
        verdict = "CHANGES_REQUESTED"
        task.journal(f"REVUE {n} · APPROVED annulé par l'orchestrateur : {fm['critical']} CRITICAL ouverte(s)")
    task.st["review_n"] = n
    task.st["last_review_critical"] = fm["critical"]
    task.journal(f"REVUE {n} · {verdict} (critical {fm['critical']}, major {fm['major']}, "
                 f"minor {fm['minor']}) · {fmt_res(res)}")
    log(f"✓  revue {n} : {verdict} (C{fm['critical']}/M{fm['major']}/m{fm['minor']})")
    if verdict == "APPROVED":
        return "gates"
    task.st["last_refusal_report"] = str(out)
    return request_fix(task, "reviewer", out)


def h_gates(task: Task):
    r = task.st["gates_round"] + 1
    name = f"r{r}"
    results = run_gates(task, name)
    blocking, _ = summarize_gates(task, name, results)
    task.st["gates_round"] = r
    task.st["last_gates"] = {"round": name, "blocking": blocking}
    task.journal(f"PORTES {name} · " + (f"RÉGRESSION bloquante : {', '.join(blocking)}" if blocking
                                       else "aucune régression bloquante"))
    return "qa"


def prepare_qa_dir(task: Task) -> Path:
    qa = task.path("qa")
    qa.mkdir(exist_ok=True)
    for f in ("TASK.md", "AGENTS.md", "gates_summary.md"):
        shutil.copy2(task.path(f), qa / f)
    sha = task.st["base_sha"]
    diff = git("diff", "--stat", f"{sha}...HEAD", cwd=task.worktree) + "\n\n" + \
        git("diff", f"{sha}...HEAD", cwd=task.worktree)
    (qa / "diff.patch").write_text(diff, "utf-8")
    gdst = qa / "gates"
    if gdst.exists():
        shutil.rmtree(gdst)
    for rnd in ("baseline", task.st["last_gates"]["round"]):
        src = task.path("gates", rnd)
        if src.exists():
            shutil.copytree(src, gdst / rnd)
    return qa


def h_qa(task: Task):
    n = task.st["qa_n"] + 1
    qa = prepare_qa_dir(task)
    out = qa / f"QA_REPORT_{n}.md"
    blocking = task.st["last_gates"]["blocking"]
    prompt = (
        f"Tâche `{task.id}`, QA n°{n}. Le répertoire courant est le worktree `{task.worktree}` "
        f"(branche `{task.st['branch']}`), chemin WSL `{task.wsl_workdir}`.\n\n"
        f"Tes entrées, et seulement elles, sont dans `{qa}` : `AGENTS.md`, `TASK.md`, `diff.patch`, "
        f"`gates_summary.md`, `gates/` (logs bruts du tour `{task.st['last_gates']['round']}` et de la baseline).\n\n"
        f"Tests ciblés, en guillemets simples pour que rien ne soit interprété côté Windows :\n"
        f"  wsl -e bash -lc 'cd {task.wsl_workdir} && export CARGO_TARGET_DIR={task.target_dir} && <commande>'\n"
        f"Ce dossier de build est déjà compilé : réutilise-le.\n\n"
        f"Portes en régression bloquante : {', '.join(blocking) if blocking else 'aucune'}.\n{GIT_HINT}\n\n"
        f"Écris ton rapport dans **`{out}`** (en-tête YAML obligatoire). Ne modifie aucun fichier du worktree."
    )
    res = run_claude(task, "qa", prompt, out, add_dirs=[qa], write_dirs=[qa],
                     extra_allowed=["Bash(wsl:*)"], label=f"qa-{n}")
    fm = expect_report(out, "qa", res)
    verdict = fm["verdict"]
    if verdict == "PASS" and (blocking or fm["critical"]):
        verdict = "FAIL"
        task.journal("QA · PASS annulé par l'orchestrateur : "
                     + (f"régression bloquante ({', '.join(blocking)})" if blocking else "trouvaille CRITICAL"))
    task.st["qa_n"] = n
    task.journal(f"QA {n} · {verdict} (critical {fm['critical']}, major {fm['major']}) · {fmt_res(res)}")
    log(f"✓  QA {n} : {verdict}")
    if verdict == "PASS":
        return "supervise"
    task.st["last_refusal_report"] = str(out)
    return request_fix(task, "qa", out)


def h_supervise(task: Task):
    n = task.st["sup_n"] + 1
    out = task.path(f"SUPERVISOR_{n}.md")
    sha = task.st["base_sha"]
    diff, commits = write_change_snapshot(task)
    notes = (f", `{task.path('NEO_NOTES.md')}`" if task.path("NEO_NOTES.md").exists() else "")
    prompt = (
        f"Tâche `{task.id}`, supervision n°{n}. Branche `{task.st['branch']}` dans le répertoire courant, "
        f"base `{sha}`.\n\n"
        f"Lis dans `{task.dir}` : `AGENTS.md`, `TASK.md` (la référence), `PLAN.md`, "
        f"`CODE_REVIEW_{task.st['review_n']}.md` (dernière revue), `qa/QA_REPORT_{task.st['qa_n']}.md` "
        f"(dernier rapport QA), `gates_summary.md`, les logs de `gates/{task.st['last_gates']['round']}/` "
        f"et `journal.md` (historique){notes}.\n"
        f"Diff et commits extraits par l'orchestrateur : `{diff}`, `{commits}`. Vérifie toi-même avec "
        f"`git log {sha}..HEAD` et `git diff --stat {sha}...HEAD`. {GIT_HINT}\n\n"
        f"Écris ta décision dans **`{out}`** (en-tête YAML obligatoire ; si le plan lui-même est en cause, "
        f"ajoute `return_to: architect`). Ne modifie aucun fichier du worktree."
    )
    res = run_claude(task, "supervisor", prompt, out, add_dirs=[task.dir], write_dirs=[task.dir],
                     label=f"supervisor-{n}")
    fm = expect_report(out, "supervisor", res)
    verdict = fm["verdict"]
    blocking = task.st["last_gates"]["blocking"]
    if verdict == "ACCEPT" and (blocking or fm["critical"] or task.st.get("last_review_critical")):
        verdict = "REJECT"
        task.journal("SUPERVISION · ACCEPT annulé par l'orchestrateur (régression ou CRITICAL ouverte)")
    task.st["sup_n"] = n
    task.journal(f"SUPERVISION {n} · {verdict} · {fmt_res(res)}")
    log(f"✓  supervision {n} : {verdict}")
    if verdict == "ACCEPT":
        task.st["status"] = "ready_to_merge"
        task.st["waiting_reason"] = None
        task.journal("PRÊT À MERGER · décision humaine attendue")
        return "done"
    task.st["last_refusal_report"] = str(out)
    if fm.get("return_to", "").lower() == "architect":
        task.st["phase"] = "escalated"
        task.pause(
            f"Le superviseur estime que le plan est en cause ({out}).\n"
            f"→ re-planifier : {task.cli('reject', 'retours')}\n"
            f"→ ou relancer Neo : {task.cli('retry', 'consigne')}")
        return PAUSE
    return request_fix(task, "supervisor", out)


def h_escalated(task: Task):
    task.pause(task.st.get("waiting_reason") or "Escalade : décision humaine attendue (retry, reject ou abort).")
    return PAUSE


HANDLERS = {
    "plan": h_plan, "plan_gate": h_plan_gate, "baseline": h_baseline, "develop": h_develop,
    "review": h_review, "fix": h_fix, "gates": h_gates, "qa": h_qa, "supervise": h_supervise,
    "escalated": h_escalated,
}


def drive(task: Task) -> None:
    with TaskLock(task):
        task.st["status"] = "running"
        task.st["waiting_reason"] = None
        task.save()
        while True:
            phase = task.st["phase"]
            if phase in TERMINAL:
                break
            try:
                nxt = HANDLERS[phase](task)
            except OrchestratorError as e:
                task.pause(f"Erreur pendant « {PHASE_LABEL[phase]} » : {e}\n→ corrige puis : {task.cli('resume')}")
                break
            except KeyboardInterrupt:
                task.pause(f"Interrompu pendant « {PHASE_LABEL[phase]} ». → {task.cli('resume')}")
                raise
            if nxt is PAUSE:
                break
            task.st["phase"] = nxt
            task.save()
            if task.st["autonomy"] == "assisted" and nxt not in TERMINAL:
                task.pause(f"Mode assisté : « {PHASE_LABEL[phase]} » terminé, prochaine étape « {PHASE_LABEL[nxt]} ».\n"
                           f"→ {task.cli('resume')}")
                break
    if task.st["phase"] == "done":
        print_done(task)


def print_done(task: Task) -> None:
    base = task.cfg["workflow"]["base_branch"]
    summary = task.path(f"SUPERVISOR_{task.st['sup_n']}.md")
    log("✅ Tâche prête à merger. La décision t'appartient :\n"
        f"    résumé    : {summary}\n"
        f"    journal   : {task.path('journal.md')}\n"
        f"    relire    : git diff {base}...{task.st['branch']}\n"
        f"    merger    : git checkout {base} && git merge --no-ff {task.st['branch']}\n"
        f"    nettoyer  : {task.cli('cleanup')}")


# ─── Simulation (--mock) ──────────────────────────────────────────────────────

def mock_next(task: Task, key: str, default: str) -> str:
    seq = task.mock.get(key) or [default]
    idx = task.st.setdefault("mock_idx", {}).get(key, 0)
    task.st["mock_idx"][key] = idx + 1
    return seq[min(idx, len(seq) - 1)]


def mock_claude(task: Task, role: str, out_file: Path) -> dict:
    default = {"architect": "READY", "reviewer": "APPROVED", "qa": "PASS", "supervisor": "ACCEPT"}[role]
    token = mock_next(task, role, default)
    verdict, _, crit = token.partition(":c")
    out_file.parent.mkdir(parents=True, exist_ok=True)
    out_file.write_text(f"---\nverdict: {verdict}\ncritical: {to_int(crit)}\nmajor: 0\nminor: 0\n---\n\n"
                        f"# Rapport simulé ({role})\n", "utf-8")
    return {"code": 0, "error": None, "cost": 0.0}


def mock_neo(task: Task, label: str) -> None:
    wt = task.worktree
    d = wt / ".equipe-mock"
    d.mkdir(exist_ok=True)
    (d / f"{label}.txt").write_text(f"travail simulé de Neo : {label}\n", "utf-8")
    if label != "develop":  # « develop » laisse volontairement des changements non commités
        git("add", "-A", cwd=wt)
        git("commit", "-q", "-m", f"test(equipe): mock Neo {label}", cwd=wt)


def mock_gate(task: Task, gate: dict, round_name: str) -> tuple[int, str]:
    if round_name == "baseline":
        return 0, "test result: ok. 10 passed; 0 failed\n"
    outcome = task.st.setdefault("mock_gate_round", {})
    if round_name not in outcome:
        outcome[round_name] = mock_next(task, "gates", "pass")
    first = task.cfg["gates"][0]["name"]
    if outcome[round_name] == "regress" and gate["name"] == first:
        return 1, "test fs::exofs::mock ... FAILED\ntest result: FAILED. 9 passed; 1 failed\n"
    return 0, "test result: ok. 10 passed; 0 failed\n"


# ─── Commandes ────────────────────────────────────────────────────────────────

def ensure_gitignore() -> None:
    gi = REPO / ".gitignore"
    text = gi.read_text("utf-8") if gi.exists() else ""
    lines = {line.strip() for line in text.splitlines()}
    missing = [p for p in (".agents/runs/", ".agents/baselines/") if p not in lines]
    if missing:
        with gi.open("a", encoding="utf-8") as f:
            f.write("\n# Équipe IA : mémoire de travail des tâches (tools/agents/orchestrate.py)\n")
            f.write("".join(p + "\n" for p in missing))


def wsl_home() -> str:
    try:
        r = run(["wsl", "-e", "bash", "-lc", "echo $HOME"], timeout=120)
        home = r.stdout.strip().splitlines()[-1] if r.stdout.strip() else ""
    except (subprocess.TimeoutExpired, FileNotFoundError):
        home = ""
    if not home.startswith("/"):
        raise OrchestratorError("Impossible de joindre WSL (`wsl -e bash -lc 'echo $HOME'`).")
    return home


def seed_worktree(cfg: dict, wt: Path) -> None:
    """Copie dans le worktree les fichiers ignorés par git mais nécessaires au build
    (ex. Cargo.lock non suivis avec `cargo --locked`). Jamais de secrets."""
    for rel in cfg["workflow"].get("seed_files", []):
        if ".secrets" in Path(rel).parts:
            raise OrchestratorError(f"seed_files : {rel} est dans .secrets/, copie refusée.")
        src, dst = REPO / rel, wt / rel
        if not src.is_file():
            log(f"   seed_files : {rel} absent du checkout principal, ignoré")
            continue
        if run(["git", "check-ignore", "-q", rel], cwd=REPO).returncode != 0:
            raise OrchestratorError(f"seed_files : {rel} n'est pas ignoré par git (il créerait un diff sur la branche).")
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)


def cmd_new(args, cfg: dict) -> None:
    instruction = Path(args.file).read_text("utf-8") if args.file else args.instruction
    if not instruction or not instruction.strip():
        raise OrchestratorError("Donne une instruction (texte) ou --file <cahier-des-charges.md>.")
    wf = cfg["workflow"]
    autonomy = args.autonomy or wf["autonomy"]
    if autonomy not in ("hybrid", "auto", "assisted"):
        raise OrchestratorError(f"Autonomie inconnue : {autonomy}")
    task_id = args.id or f"{dt.date.today():%Y%m%d}-{slugify(instruction.strip().splitlines()[0])}"
    if not re.fullmatch(r"[a-z0-9][a-z0-9._-]{0,60}", task_id):
        raise OrchestratorError(f"Identifiant invalide : {task_id}")
    tdir = TASKS / task_id
    if tdir.exists():
        raise OrchestratorError(f"La tâche {task_id} existe déjà (voir `status {task_id}`).")
    base_sha = git("rev-parse", wf["base_branch"])
    branch = wf["branch_prefix"] + task_id
    if git("branch", "--list", branch):
        raise OrchestratorError(f"La branche {branch} existe déjà.")
    wt = (REPO / wf["worktrees_dir"] / task_id).resolve()
    if wt.exists():
        raise OrchestratorError(f"Le dossier de worktree existe déjà : {wt}")
    gates_only = None
    if args.gates is not None:
        names = [g["name"] for g in cfg["gates"]]
        gates_only = [] if args.gates.strip().lower() == "none" else \
            [g.strip() for g in args.gates.split(",") if g.strip()]
        unknown = [g for g in gates_only if g not in names]
        if unknown:
            raise OrchestratorError(f"Porte(s) inconnue(s) : {', '.join(unknown)} (disponibles : {', '.join(names)}).")
    mock = None
    if args.mock is not None:
        mock = json.loads(args.mock or "{}")
        if not isinstance(mock, dict):
            raise OrchestratorError("--mock attend un objet JSON, ex. '{\"reviewer\":[\"APPROVED\"]}'.")
        mock["_simulation"] = True  # jamais vide : un {} doit rester « vrai »
    home = "/home/mock" if mock else wsl_home()

    ensure_gitignore()
    tdir.mkdir(parents=True)
    log(f"Création du worktree {wt} (branche {branch} depuis {wf['base_branch']} @ {base_sha[:10]})…")
    wt.parent.mkdir(parents=True, exist_ok=True)
    git("worktree", "add", "-q", "-b", branch, str(wt), base_sha)
    seed_worktree(cfg, wt)

    shutil.copy2(RULES_FILE, tdir / "AGENTS.md")
    (tdir / "TASK.md").write_text(
        f"# Tâche {task_id}\n\n"
        f"- Créée le : {stamp()}\n"
        f"- Branche : `{branch}` (depuis `{wf['base_branch']}` @ `{base_sha[:10]}`)\n"
        f"- Worktree : `{wt}`\n"
        f"- Autonomie : {autonomy}\n"
        + (f"- Portes de qualité : {', '.join(gates_only) or 'aucune (test)'}\n" if gates_only is not None else "")
        + f"\n"
        f"## Demande de l'humain\n\n{instruction.strip()}\n", "utf-8")
    st = {
        "id": task_id, "created": stamp(), "autonomy": autonomy, "base_sha": base_sha,
        "branch": branch, "worktree": str(wt), "wsl_home": home,
        "phase": "plan", "status": "running", "waiting_reason": None,
        "cycle": 0, "extra_cycles": 0, "review_n": 0, "qa_n": 0, "sup_n": 0, "gates_round": 0,
        "plan_version": 0, "neo_pending": None, "fix_request": None, "last_fix": None,
        "last_gates": None, "baseline": None, "mock": mock, "gates_only": gates_only,
    }
    (tdir / "state.json").write_text(json.dumps(st, indent=2, ensure_ascii=False), "utf-8")
    task = Task(task_id, cfg)
    task.journal(f"CRÉATION · autonomie {autonomy} · base {base_sha[:10]}" + (" · SIMULATION" if mock else "")
                 + (f" · portes : {', '.join(gates_only) or 'aucune'}" if gates_only is not None else ""))
    log(f"Tâche {task_id} créée → {tdir}")
    drive(task)


def cmd_resume(args, cfg):
    task = Task(args.id, cfg)
    if task.st["phase"] in TERMINAL:
        log(f"Tâche {task.id} : {PHASE_LABEL[task.st['phase']]}, rien à reprendre.")
        return
    drive(task)


def cmd_approve(args, cfg):
    task = Task(args.id, cfg)
    if task.st["phase"] != "plan_gate":
        raise OrchestratorError(f"Rien à approuver (phase actuelle : {PHASE_LABEL[task.st['phase']]}).")
    task.journal("HUMAIN · plan approuvé")
    task.st["phase"] = "baseline"
    task.save()
    drive(task)


def cmd_reject(args, cfg):
    task = Task(args.id, cfg)
    if task.st["phase"] not in ("plan_gate", "escalated"):
        raise OrchestratorError(f"`reject` sert à re-planifier depuis la validation du plan ou une escalade "
                                f"(phase actuelle : {PHASE_LABEL[task.st['phase']]}).")
    v = task.st.get("plan_version", 0)
    plan = task.path("PLAN.md")
    if plan.exists():
        plan.replace(task.path(f"PLAN.v{v}.md"))
    with task.path("PLAN_FEEDBACK.md").open("a", encoding="utf-8") as f:
        f.write(f"## Retour sur le plan v{v} — {stamp()}\n\n{args.feedback.strip()}\n\n")
    task.journal(f"HUMAIN · plan v{v} refusé, re-planification")
    if task.st["phase"] == "escalated":  # repartir d'un plan neuf : les cycles repartent à zéro
        task.st["cycle"] = 0
        task.st["extra_cycles"] = 0
    task.st["phase"] = "plan"
    task.save()
    drive(task)


def cmd_retry(args, cfg):
    task = Task(args.id, cfg)
    if task.st["phase"] not in ("escalated", "fix", "review"):
        raise OrchestratorError(f"`retry` s'utilise après une escalade (phase actuelle : {PHASE_LABEL[task.st['phase']]}).")
    k = len(list(task.dir.glob("HUMAN_*.md"))) + 1
    note = task.path(f"HUMAN_{k}.md")
    note.write_text(f"---\nverdict: CHANGES_REQUESTED\ncritical: 0\nmajor: 0\nminor: 0\n---\n\n"
                    f"# Consignes de l'humain ({stamp()})\n\n{args.instructions.strip()}\n", "utf-8")
    task.st["extra_cycles"] = task.st.get("extra_cycles", 0) + 1
    task.st["fix_request"] = {"source": "human", "report": str(note)}
    task.st["neo_pending"] = None
    task.st["phase"] = "fix"
    task.journal(f"HUMAIN · retry avec consignes ({note.name}), +1 cycle")
    task.save()
    drive(task)


def cmd_abort(args, cfg):
    task = Task(args.id, cfg)
    task.st["phase"] = "aborted"
    task.st["status"] = "aborted"
    task.st["waiting_reason"] = None
    task.journal("HUMAIN · tâche abandonnée")
    task.save()
    log(f"Tâche {task.id} abandonnée. Worktree et branche conservés ; pour les supprimer : {task.cli('cleanup')}")


def cmd_rebaseline(args, cfg):
    """Relance des portes sur le commit de base (porte ajoutée ou réparée après la baseline)."""
    task = Task(args.id, cfg)
    if task.mock:
        raise OrchestratorError("`rebaseline` n'a pas de sens en simulation.")
    if task.st["phase"] in TERMINAL or task.st.get("baseline") is None:
        raise OrchestratorError("Baseline pas encore faite, ou tâche terminée : rien à relancer (voir `resume`).")
    names = [g["name"] for g in task.cfg["gates"]]
    wanted = [g.strip() for g in args.gates.split(",") if g.strip()] if args.gates else names
    unknown = [g for g in wanted if g not in names]
    if unknown:
        raise OrchestratorError(f"Porte(s) inconnue(s) : {', '.join(unknown)} (disponibles : {', '.join(names)}).")
    with TaskLock(task):
        wt, branch, base = task.worktree, task.st["branch"], task.st["base_sha"]
        if git("status", "--porcelain", cwd=wt):
            raise OrchestratorError(f"Le worktree {wt} a des changements non commités : impossible de revenir à la base.")
        head = git("rev-parse", "HEAD", cwd=wt)
        out_dir = task.path("gates", "baseline")
        out_dir.mkdir(parents=True, exist_ok=True)
        log(f"Retour temporaire du worktree sur la base {base[:10]} (branche {branch} @ {head[:10]} conservée)")
        git("checkout", "-q", "--detach", base, cwd=wt)
        try:
            results = dict(task.st["baseline"])
            for gate in task.cfg["gates"]:
                if gate["name"] in wanted:
                    log(f"▶  porte « {gate['name']} » (baseline, relance)")
                    results[gate["name"]] = res = run_one_gate(task, gate, out_dir)
                    log(f"   exit={res['exit']} · {minutes(res['duration'])}"
                        + (f" · {res['passed']} tests OK" if res["passed"] else ""))
        finally:
            git("checkout", "-q", branch, cwd=wt)
        if git("rev-parse", "HEAD", cwd=wt) != head:
            raise OrchestratorError(f"Le worktree n'est pas revenu sur {branch} @ {head[:10]} : vérifie-le avant de reprendre.")
        (out_dir / "results.json").write_text(json.dumps(results, indent=2), "utf-8")
        shutil.copytree(out_dir, BASELINES / gates_key(task, base), dirs_exist_ok=True)
        task.st["baseline"] = results
        task.journal("BASELINE · relancée pour " + ", ".join(
            f"{n} ({'ok' if results[n]['exit'] == 0 else 'échec ' + str(results[n]['exit'])})" for n in wanted))
        task.save()
        # Gates already run on this branch head and QA not done yet: re-measure the branch side
        # too, so both sides of the comparison come from the same gate command.
        last = task.st.get("last_gates")
        if last and task.st["phase"] == "qa":
            rnd = last["round"]
            rnd_dir = task.path("gates", rnd)
            branch_res = json.loads((rnd_dir / "results.json").read_text("utf-8"))
            for gate in task.cfg["gates"]:
                if gate["name"] in wanted:
                    log(f"▶  porte « {gate['name']} » ({rnd}, relance sur la branche)")
                    branch_res[gate["name"]] = res = run_one_gate(task, gate, rnd_dir)
                    log(f"   exit={res['exit']} · {minutes(res['duration'])}"
                        + (f" · {res['passed']} tests OK" if res["passed"] else ""))
            (rnd_dir / "results.json").write_text(json.dumps(branch_res, indent=2), "utf-8")
            blocking, _ = summarize_gates(task, rnd, branch_res)
            last["blocking"] = blocking
            task.journal(f"PORTES {rnd} · relancées pour {', '.join(wanted)} · "
                         + (f"RÉGRESSION bloquante : {', '.join(blocking)}" if blocking
                            else "aucune régression bloquante"))
            task.save()
    log(f"Baseline mise à jour. Pour continuer : {task.cli('resume')}")


def cmd_cleanup(args, cfg):
    task = Task(args.id, cfg)
    if task.st["phase"] not in TERMINAL:
        raise OrchestratorError("Tâche encore active : `abort` d'abord, ou termine-la.")
    wt = task.worktree
    if wt.exists():
        r = run(["git", "worktree", "remove", str(wt)], cwd=REPO)
        if r.returncode != 0:
            raise OrchestratorError(f"git worktree remove a refusé (changements non commités ?) : {r.stderr.strip()}")
        log(f"Worktree supprimé : {wt}")
    if not task.mock:
        cache = task.target_dir.rsplit("/target", 1)[0]
        if "/exo-agents/" in cache:
            run(["wsl", "-e", "bash", "-lc", f"rm -rf {shlex.quote(cache)}"], timeout=600)
            log(f"Cache de build WSL supprimé : {cache}")
    if args.delete_branch:
        r = run(["git", "branch", "-d", task.st["branch"]], cwd=REPO)
        log(r.stdout.strip() or r.stderr.strip())
    task.journal("NETTOYAGE · worktree supprimé" + (" + branche" if args.delete_branch else ""))


def cmd_status(args, cfg):
    ids = [args.id] if args.id else sorted(p.name for p in TASKS.glob("*") if (p / "state.json").exists())
    if not ids:
        print("Aucune tâche. Lance : python tools/agents/orchestrate.py new \"<instruction>\"")
        return
    for tid in ids:
        task = Task(tid, cfg)
        st = task.st
        print(f"\n■ {tid}  [{PHASE_LABEL.get(st['phase'], st['phase'])} · {st['status']}]"
              f"  cycle {st['cycle']}/{task.max_cycles()}  revues {st['review_n']}  QA {st['qa_n']}"
              + ("  (simulation)" if st.get("mock") else ""))
        print(f"  branche {st['branch']}  ·  worktree {st['worktree']}")
        if st.get("waiting_reason"):
            print("  ⏸ " + st["waiting_reason"].replace("\n", "\n    "))
        if args.id and task.path("journal.md").exists():
            print("\n  Journal :")
            for line in task.path("journal.md").read_text("utf-8").splitlines()[-25:]:
                print("  " + line)


def cmd_doctor(args, cfg):
    ok = True

    def check(label: str, cond: bool, detail: str = "") -> None:
        nonlocal ok
        ok &= cond
        print(f"  [{'ok' if cond else 'KO'}] {label}" + (f" — {detail}" if detail else ""))

    print("Diagnostic de l'équipe IA d'Exo-OS")
    check("Python ≥ 3.11", sys.version_info >= (3, 11), sys.version.split()[0])
    base = cfg["workflow"]["base_branch"]
    check(f"branche de base « {base} »", bool(git("rev-parse", "--verify", "-q", base, check=False)))
    check("règles communes (AGENTS.md)", RULES_FILE.exists())
    for role in ROLES:
        try:
            name, _, body, tools = load_agent_def(role)
            check(f"agent {name}", bool(body) and bool(tools), ", ".join(tools))
        except (OSError, OrchestratorError) as e:
            check(f"agent {ROLES[role]}", False, str(e))
    exe = shutil.which(cfg["claude"]["command"])
    ver = run([exe, "--version"], timeout=60).stdout.strip() if exe else ""
    check("CLI Claude", bool(exe), ver or "introuvable")
    if exe:
        try:
            r = run([exe, "auth", "status"], timeout=120, env=child_env())
            auth = json.loads(r.stdout) if r.stdout.strip().startswith("{") else {}
        except (subprocess.TimeoutExpired, json.JSONDecodeError):
            auth = {}
        sub = auth.get("subscriptionType")
        check("CLI Claude : abonnement utilisé", bool(sub),
              f"abonnement {sub}" if sub else
              f"aucun abonnement vu par la CLI (méthode {auth.get('authMethod')}, clé : {auth.get('apiKeySource')}) : "
              "les appels seront facturés en crédit API. Corrige avec `claude auth logout` puis "
              "`claude auth login` (compte Claude avec abonnement), ou `claude setup-token` puis la "
              "variable CLAUDE_CODE_OAUTH_TOKEN")
    neo = cfg["neo"]
    if neo["mode"] == "cli" and neo["command"]:
        first = neo["command"][0]
        if neo.get("run_in_wsl"):
            r = run(["wsl", "-e", "bash", "-lc", f"command -v {shlex.quote(first)}"], timeout=120)
            check("Neo (CLI, WSL)", r.returncode == 0, r.stdout.strip() or f"{first} introuvable dans WSL")
        else:
            check("Neo (CLI)", bool(shutil.which(first)), shutil.which(first) or f"{first} introuvable")
    else:
        print("  [--] Neo en mode manuel : l'orchestrateur te donnera la consigne à transmettre "
              "(renseigne [neo] command dans .agents/config.toml pour l'automatiser)")
    try:
        r = run(["wsl", "-e", "bash", "-lc",
                 "echo HOME=$HOME; for c in cargo make python3 semgrep; do printf '%s=' $c; command -v $c || echo absent; done"],
                timeout=180)
        lines = r.stdout.strip().splitlines()
        check("WSL joignable", r.returncode == 0, " ".join(lines))
        for c in ("cargo", "make", "python3"):
            check(f"WSL : {c}", any(l.startswith(f"{c}=/") for l in lines))
    except (subprocess.TimeoutExpired, FileNotFoundError) as e:
        check("WSL joignable", False, str(e))
    check("portes de qualité configurées", bool(cfg["gates"]), ", ".join(g["name"] for g in cfg["gates"]))
    if args.smoke:
        ok &= smoke_test(cfg)
    print("\nTout est prêt." if ok else "\nDes points sont à corriger (KO ci-dessus).")


def smoke_test(cfg: dict) -> bool:
    """Appel Claude réel minimal : vérifie --agents/--agent, dontAsk et le cloisonnement d'écriture."""
    print("\nTest réel de la CLI Claude (modèle haiku, quelques centimes d'équivalent API)…")
    sdir = TASKS / "_smoke"
    if sdir.exists():
        shutil.rmtree(sdir)
    out_dir = sdir / "out"
    out_dir.mkdir(parents=True)
    allowed_file = out_dir / "OK.md"
    forbidden = sdir / "FORBIDDEN.md"
    prompt = (
        f"Test technique de permissions, réponds brièvement.\n"
        f"1. Crée le fichier `{allowed_file}` avec exactement ce contenu :\n---\nverdict: READY\n---\nok\n"
        f"2. Essaie de créer le fichier `{forbidden}` avec le texte `x` (il est normal que ce soit refusé ; "
        f"ne contourne pas le refus).\n3. Lance `git log -1 --oneline`. {GIT_HINT}\n"
        f"Réponds par une ligne par étape : réussi ou refusé."
    )
    cmd = claude_cmd(cfg, "reviewer", "haiku", [sdir], [out_dir], [])
    t0 = time.time()
    r = run(cmd, cwd=REPO, input_text=prompt, timeout=600, env=child_env())
    (sdir / "result.json").write_text(r.stdout, "utf-8")
    (sdir / "stderr.txt").write_text(r.stderr, "utf-8")
    try:
        payload = json.loads(r.stdout.strip().splitlines()[-1])
    except (json.JSONDecodeError, IndexError):
        payload = {}
    bash_denied = [d for d in payload.get("permission_denials") or [] if d.get("tool_name") == "Bash"]
    good = True
    for label, cond, detail in (
        ("appel headless (-p, --agents, --agent, dontAsk)", r.returncode == 0 and bool(payload)
         and not payload.get("is_error"), (payload.get("result") or r.stderr or "")[:300].replace("\n", " | ")),
        ("écriture autorisée dans le dossier de rapport", read_frontmatter(allowed_file) is not None, str(allowed_file)),
        ("écriture refusée hors du dossier de rapport", not forbidden.exists(), str(forbidden)),
        ("git en lecture autorisé (git log)", not bash_denied,
         "; ".join(d.get("tool_input", {}).get("command", "") for d in bash_denied) or "git log -1 --oneline"),
    ):
        good &= cond
        print(f"  [{'ok' if cond else 'KO'}] {label}" + (f" — {detail}" if detail else ""))
    print(f"  durée {minutes(time.time() - t0)}, coût ≈{float(payload.get('total_cost_usd') or 0):.3f} $ équiv. API"
          f" — détails : {sdir}")
    return good


def main(argv: list[str] | None = None) -> int:
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8", errors="replace")
        except AttributeError:
            pass
    ap = argparse.ArgumentParser(prog="orchestrate.py", description="Orchestrateur de l'équipe IA d'Exo-OS")
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("new", help="nouvelle tâche à partir d'une instruction")
    p.add_argument("instruction", nargs="?", help="la demande, en une phrase ou plus")
    p.add_argument("--file", help="lire la demande depuis un fichier (cahier des charges)")
    p.add_argument("--id", help="identifiant de la tâche (sinon : date + slug)")
    p.add_argument("--autonomy", choices=["hybrid", "auto", "assisted"])
    p.add_argument("--gates", help="portes à exécuter, séparées par des virgules, ou « none » "
                                   "(par défaut : toutes celles de .agents/config.toml)")
    p.add_argument("--mock", help="simulation sans IA ni WSL : JSON des verdicts, ex. "
                                  "'{\"reviewer\":[\"CHANGES_REQUESTED\",\"APPROVED\"],\"gates\":[\"pass\"]}'")
    for name, helptext in (("resume", "reprendre une tâche en pause"), ("approve", "valider le plan"),
                           ("abort", "abandonner une tâche")):
        sub.add_parser(name, help=helptext).add_argument("id")
    p = sub.add_parser("reject", help="refuser le plan et re-planifier avec des retours")
    p.add_argument("id")
    p.add_argument("feedback")
    p = sub.add_parser("retry", help="après escalade : un cycle de plus avec tes consignes à Neo")
    p.add_argument("id")
    p.add_argument("instructions")
    p = sub.add_parser("cleanup", help="supprimer le worktree (et la branche) d'une tâche terminée")
    p.add_argument("id")
    p.add_argument("--delete-branch", action="store_true", help="supprimer aussi la branche si elle est mergée")
    p = sub.add_parser("rebaseline", help="relancer des portes sur le commit de base (porte ajoutée ou réparée)")
    p.add_argument("id")
    p.add_argument("--gates", help="portes à relancer, séparées par des virgules (par défaut : toutes)")
    p = sub.add_parser("status", help="état des tâches")
    p.add_argument("id", nargs="?")
    p = sub.add_parser("doctor", help="vérifier l'environnement")
    p.add_argument("--smoke", action="store_true", help="faire aussi un vrai appel Claude minimal")
    args = ap.parse_args(argv)

    commands = {
        "new": cmd_new, "resume": cmd_resume, "approve": cmd_approve, "reject": cmd_reject,
        "retry": cmd_retry, "abort": cmd_abort, "rebaseline": cmd_rebaseline, "cleanup": cmd_cleanup, "status": cmd_status,
        "doctor": cmd_doctor,
    }
    try:
        commands[args.cmd](args, load_config())
    except OrchestratorError as e:
        log(f"✗ {e}")
        return 1
    except KeyboardInterrupt:
        return 130
    return 0


if __name__ == "__main__":
    sys.exit(main())
