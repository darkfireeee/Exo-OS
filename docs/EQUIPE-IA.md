# Équipe IA d'Exo-OS — mode d'emploi

Une seule instruction, par exemple `refactorise le fs d'exo`, et l'équipe analyse,
planifie, code, relit, corrige et teste. Tu n'interviens que pour les vraies
décisions : valider le plan, trancher une escalade, merger.

```
python tools/agents/orchestrate.py new "refactorise le fs d'exo"
```

Les règles que suivent tous les agents sont dans [AGENTS.md](../AGENTS.md).

---

## 1. Qui fait quoi

| Rôle | Agent | Ce qu'il produit |
|---|---|---|
| Architecte | Claude Opus (`.claude/agents/exo-architect.md`) | `PLAN.md` : critères d'acceptation, étapes, plan de test |
| Développeur et correcteur | **Neo** | les commits sur la branche `equipe/<id>` |
| Reviewer | Claude Opus (`exo-reviewer`) | `CODE_REVIEW_<n>.md`, trouvailles classées par gravité |
| Portes de qualité | l'orchestrateur lui-même, dans WSL | `gates/<tour>/*.log` et `gates_summary.md` |
| QA | Claude, contexte isolé (`exo-qa`) | `qa/QA_REPORT_<n>.md`, avec les commandes exécutées |
| Superviseur | Claude Opus (`exo-supervisor`) | `SUPERVISOR_<n>.md`, conformité à **ta** demande |

Le déroulé, en mode **hybride** (le réglage par défaut) :

```
new ─► ARCHITECTE ─► ⏸ tu valides le plan ─► BASELINE (portes sur main)
    ─► NEO code ─► REVIEW ─(refus)─► NEO corrige ─► REVIEW …
                     │ approuvé
                     ▼
              PORTES ─► QA ─(échec)─► NEO corrige ─► REVIEW …
                         │ réussi
                         ▼
                   SUPERVISEUR ─(refus)─► NEO corrige ─► REVIEW …
                         │ accepté
                         ▼
               ⏸ prêt à merger : c'est toi qui merges
```

## 2. Garde-fous

- **Les tests ne sont pas déclarés, ils sont exécutés.** Les portes de qualité
  (`cargo check --workspace`, `make test`, invariants, structure, contrats `unsafe`,
  semgrep) sont lancées par l'orchestrateur dans WSL, une fois sur `main` (la baseline)
  puis après chaque revue approuvée. Aucun agent ne peut contredire une porte.
- **Régression ou dette ?** Une porte qui passait sur la baseline et échoue sur la
  branche est une régression **bloquante**. Une porte déjà en échec sur `main` est
  signalée sans bloquer. Un nouveau test en échec, une erreur de compilation de plus,
  ou moins de tests réussis restent des régressions, même si la porte échouait déjà.
- **Verdicts verrouillés.** Une revue `APPROVED` avec une trouvaille CRITICAL est
  transformée en refus. Un `PASS` de QA ou un `ACCEPT` du superviseur est annulé s'il
  reste une régression bloquante ou une trouvaille CRITICAL.
- **Au plus 3 cycles de correction**, puis escalade humaine.
- **Seul Neo touche au code.** Les agents Claude tournent en `--permission-mode dontAsk`,
  avec une liste blanche d'outils et une écriture limitée au dossier de la tâche. Si l'un
  d'eux modifie quand même le worktree, ses changements partent dans `git stash` et
  l'incident est noté dans le journal. S'il commite, la tâche s'arrête.
- **`main` n'est jamais touchée.** Chaque tâche a son worktree
  (`../Exo-OS-worktrees/<id>`) et sa branche `equipe/<id>`. Rien n'est poussé. Le merge,
  c'est toi.
- **QA indépendante.** La QA ne reçoit que la demande, le diff et les logs des portes,
  ni le plan ni la revue. Elle peut lancer ses propres tests ciblés dans WSL.

## 3. Mise en route

### 3.1 Vérifier l'environnement

```powershell
python tools/agents/orchestrate.py doctor
```

`doctor --smoke` fait en plus un vrai appel Claude minimal (modèle haiku), pour
vérifier les options headless et le cloisonnement d'écriture.

**Prérequis : la CLI `claude` doit utiliser ton abonnement.** `doctor` le vérifie avec
`claude auth status`. Si `subscriptionType` est vide, `claude -p` facture du crédit API,
et échoue avec « Credit balance is too low » quand ce crédit est épuisé. Reconnecte la
CLI avec ton compte Claude :

```powershell
claude auth logout
```

```powershell
claude auth login
```

Autre solution : `claude setup-token`, puis la variable d'environnement
`CLAUDE_CODE_OAUTH_TOKEN`.

### 3.2 Neo = Gemini 4 Neon, via `agy`

Neo est **Gemini 4 Neon**, lancé par la CLI d'Antigravity
(`C:/Users/xavie/AppData/Local/agy/bin/agy.exe`). C'est **Claude, via l'orchestrateur, qui
donne les ordres à Gemini** : à chaque étape de développement ou de correction,
l'orchestrateur écrit la consigne dans `.agents/runs/<id>/prompts/<étape>.md`, puis lance
dans le worktree :

```
agy.exe --output-format json --model gemini-4-neon-high --add-dir <dossier de tâche> -p "Tu es Neo … lis {prompt_file} et exécute-la"
```

Réglages dans `.agents/config.toml`, section `[neo]` :

- `command` : la commande ci-dessus. Change `--model` pour un autre niveau
  (`agy models` liste `gemini-4-neon-low|medium|high|xhigh`…).
- `mode = "manual"` : pour reprendre la main. L'orchestrateur écrit alors la consigne et
  se met en pause ; tu la donnes toi-même à Neo dans Antigravity, puis
  `python tools/agents/orchestrate.py resume <id>`.
- Le quota Gemini se consulte avec `agy usage`.

`agy -p` accepte les éditions **et les commandes** (git, WSL) sans demander : le mode
`--mode auto` n'est pas disponible sur ton compte. Gemini agit donc avec tes droits
dans le worktree de la tâche. Les garde-fous sont ceux de l'orchestrateur : branche
dédiée, vérification de la branche et des commits, revue et portes de qualité.

Après le passage de Neo, l'orchestrateur vérifie qu'il est resté sur la bonne branche
et qu'il a produit des commits. Il commite lui-même ce que Neo aurait laissé non
commité, et alerte si `main` a bougé.

## 4. Utilisation

| Commande | Effet |
|---|---|
| `new "<demande>"` | crée la tâche (worktree et branche), lance l'architecte |
| `new --file cahier.md` | idem, avec un cahier des charges |
| `new … --autonomy auto` | sans pause de validation du plan (le merge reste manuel) |
| `new … --autonomy assisted` | pause après chaque étape |
| `new … --gates invariants,structure` | n'exécute que ces portes de qualité (`--gates none` : aucune, pour un test) |
| `approve <id>` | valide le plan, la suite s'enchaîne jusqu'à « prêt à merger » |
| `reject <id> "retours"` | refuse le plan, l'architecte re-planifie avec tes retours |
| `resume <id>` | reprend après une pause (Neo manuel, erreur, interruption) |
| `retry <id> "consigne"` | après une escalade : un cycle de plus, avec tes consignes à Neo |
| `status [<id>]` | état des tâches, avec le journal si tu donnes `<id>` |
| `rebaseline <id> [--gates a,b]` | relance des portes sur le commit de base (porte ajoutée ou modifiée après la baseline) ; si les portes ont déjà tourné sur la branche et que la QA attend, les remesure aussi sur la branche. Puis `resume` |
| `abort <id>` | abandonne (worktree et branche conservés) |
| `cleanup <id> [--delete-branch]` | supprime le worktree et le cache de build WSL d'une tâche terminée |

Toutes les commandes se lancent depuis la racine du repo :
`python tools/agents/orchestrate.py …`.

À la fin, l'orchestrateur affiche le résumé du superviseur et les commandes de relecture
et de merge (`git merge --no-ff equipe/<id>`), que tu lances toi-même.

Tout ce que les agents ont produit est dans `.agents/runs/<id>/` : `journal.md`
(chronologie), les rapports, les consignes données à Neo (`prompts/`), les sorties
brutes des agents (`logs/`) et des portes (`gates/`). Ce dossier est ignoré par git.

## 5. Durées et coûts, à savoir

- **Création du worktree : environ 3 min** (6 600 fichiers, dépôt de 1,6 Go).
- **Chaque commit déclenche ton hook `pre-commit`** (`.git/hooks/pre-commit` :
  audit_constants, cargo-deny, semgrep), soit environ 2 min dans un worktree. Neo fait
  un commit par étape du plan.
- **Baseline :** la première passe compile tout dans un dossier de build WSL natif
  (`~/.cache/exo-agents/<id>/target`, beaucoup plus rapide que `/mnt/c`). Ce dossier est
  ensuite réutilisé par Neo, les portes et la QA. Les résultats de baseline d'un même
  commit de `main` sont mis en cache dans `.agents/baselines/`.
- **Claude** est appelé en headless (`claude -p`) avec ton compte Claude Code : avec un
  abonnement, ces appels comptent dans tes limites d'usage. Le montant affiché dans le
  journal (« équiv. API ») est indicatif, il n'est pas facturé en plus.
- **Porte `boot-smoke`** (`make qemu-shell-smoke`) : construit l'ISO complète dans le
  `target/` du worktree puis démarre sous QEMU sur une image ExoFS fraîche (≈ 20 min). Les
  scripts `.sh` doivent être en LF (`.gitattributes`) : avec `core.autocrlf=true`, un
  worktree les extrait sinon en CRLF et `bash` échoue (`set: pipefail\r`). Les `Cargo.lock`
  ignorés par git (`userspace/`, `libs/`…) sont copiés du checkout principal dans chaque
  worktree (`seed_files` dans `.agents/config.toml`), car le Makefile compile en `--locked`.
- **Une tâche à la fois** de préférence : deux tâches en parallèle se disputent WSL
  et le CPU pour les builds.

## 6. Simulation

Pour tester le pipeline sans IA ni WSL, `--mock` donne la suite des verdicts. Neo est
alors simulé par de petits commits, et les portes par des sorties factices :

```powershell
python tools/agents/orchestrate.py new "test" --id sim-1 --mock '{"reviewer":["CHANGES_REQUESTED","APPROVED"],"qa":["PASS"],"gates":["pass"]}'
```

Les jetons : `READY`/`NEEDS_HUMAN` (architecte), `APPROVED`/`CHANGES_REQUESTED`
(reviewer), `PASS`/`FAIL` (QA), `ACCEPT`/`REJECT` (superviseur), et `pass`/`regress`
(portes). Le suffixe `:c1` ajoute une trouvaille CRITICAL (`APPROVED:c1`). Le dernier
jeton de chaque liste se répète.

## 7. Fichiers

```
AGENTS.md                         règles communes (Claude et Neo)
.claude/agents/exo-*.md           rôles Claude : architecte, reviewer, QA, superviseur
.agents/config.toml               réglages : autonomie, Neo, modèles, portes de qualité
.agents/prompts/neo-*.md          modèles de consignes pour Neo
.agents/runs/<id>/                mémoire de travail d'une tâche (ignorée par git)
.agents/baselines/                cache des résultats de baseline (ignoré par git)
tools/agents/orchestrate.py       l'orchestrateur (Python 3.11+, sans dépendance)
```

Les rôles Claude sont aussi utilisables à la main dans une session Claude Code, par
exemple : « demande à exo-reviewer de relire la branche X ».

> L'ancien workflow `exo_team.py` (construit en parallèle par Neon, branche unique), avec
> son `AGENTS.md` et son `CLAUDE.md`, a été archivé dans
> `scratch/archive-exo-team-neon-2026-12-06/` : il n'est plus chargé par Antigravity ni par
> Claude Code, ni utilisé.
