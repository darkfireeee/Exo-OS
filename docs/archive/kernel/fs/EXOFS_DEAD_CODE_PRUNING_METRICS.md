# Mesures de réduction — Élagage du code mort ExoFS (`refacto-exofs`)

- **Branche :** `equipe/refacto-exofs` (depuis `main` @ `97963db3`)
- **Périmètre :** `kernel/src/fs/exofs/` — Opération 1 (suppression des 7 modules morts + suppression de tous les `#[allow(dead_code)]` et du code mort révélé dans les modules vivants).

## 1. Synthèse avant / après

Commandes de mesure reproductibles (exécutées dans WSL depuis la racine du worktree) :

```bash
find kernel/src/fs/exofs -name '*.rs' | wc -l
find kernel/src/fs/exofs -name '*.rs' -exec cat {} + | wc -l
```

| Métrique | Avant (baseline) | Après | Delta | Objectif (CA-7) |
|---|---:|---:|---:|---|
| Fichiers `.rs` dans `kernel/src/fs/exofs/` | 336 | 267 | **-69 (-20,5 %)** | ≥ 65 fichiers |
| Lignes brutes dans `kernel/src/fs/exofs/` | 151 670 | 116 839 | **-34 831 (-23,0 %)** | ≥ 20 000 lignes |
| Occurrences `dead_code` (`#[allow(dead_code)]` / `#![allow(..., dead_code)]`) | 60 (dont 57 dans modules vivants) | **0** | **-60 (-100 %)** | 0 restant |
| Blocs `unsafe` sans `// SAFETY:` (`scan_unsafe_contracts.py --dir all`) | 1 049 | 1 038 | **-11** | Aucune régression |

## 2. Détail par opération

### 2.1 Modules morts supprimés (7 modules, 69 fichiers, 738 tests inline)

| Module | Fichiers supprimés | Lignes supprimées | Tests `#[test]` supprimés |
|---|---:|---:|---:|
| `numa/` | 7 | 3 095 | 86 |
| `relation/` | 11 | 4 847 | 121 |
| `observability/` | 11 | 5 393 | 137 |
| `quota/` | 8 | 4 527 | 92 |
| `audit/` | 8 | 3 617 | 99 |
| `export/` | 11 | 7 883 | 147 |
| `snapshot/` | 13 | 5 060 | 56 |
| `mod.rs` (`pub mod` retirés) | — | 7 | 0 |
| **Sous-total modules morts** | **69** | **34 429** | **738** |

### 2.2 Nettoyage des tests d'intégration (`tier_5_comprehensive.rs`)

- Suppression des imports `export::*` / `snapshot::*`, des helpers morts `SnapshotMapSource` / `SnapshotCollectSink`, et du seul test couvrant les modules supprimés : `snapshot_export_and_restore_roundtrip` (-138 lignes, -1 test).
- Les 3 tests couvrant des modules vivants (`multi_blob_object_roundtrip_uses_real_extent_map`, `object_range_reader_spans_chunk_boundaries_without_full_scan_loss`, `compression_crypto_and_dedup_roundtrip_stays_coherent`) sont conservés et passent.

### 2.3 Suppression des `#[allow(dead_code)]` dans les 12 modules vivants

Aucun test vivant supprimé. Tous les `#[allow(dead_code)]` / `#![allow(unused_imports, dead_code)]` ont été retirés :

- `storage/` : -27 lignes (constante, champ, méthodes et helper de test inutilisés ; attribut redondant sur `DedupReadPipeline::writer`)
- `cache/` : -11 lignes (champs `inserted_at` et static de test `ORDER` inutilisés)
- `crypto/` : -26 lignes nettes (champs/méthodes inutilisés ; `SecretReader::raw_key` placé sous `#[cfg(test)]`)
- `gc/` : -35 lignes (méthodes/champ/helpers de test inutilisés)
- `syscall/` : -62 lignes nettes (constantes, struct, static et helpers inutilisés ; `ReadArgs::defaults` et `WriteArgs::defaults` placés sous `#[cfg(test)]`)
- `dedup/` : -14 lignes (constante, méthode et champ inutilisés)
- `io/` : -8 lignes nettes (champs `AsyncIoSlot::kind` et `blob_id` inutilisés)
- `epoch/` : -1 ligne nette (garde RAII renommée `_pin: EpochPin`, sémantique `Drop` préservée)
- `recovery/` : -16 lignes (enum `BootStep` et champ `SlotCandidate::lba` inutilisés)
- `posix_bridge/` : -59 lignes nettes (champ `evict_cursor` et `#![allow(unused_imports, dead_code)]` + imports inutilisés dans `vfs_compat/`)
- `compress/` : -4 lignes nettes (champ `CompressWriter::threshold` inutilisé)
- `core/` : -1 ligne (attribut redondant sur `pub enum FsError`)

## 3. Réconciliation des tests (`PASS_FEWER_TESTS`)

- **Baseline `kernel-tests` :** 3 121 tests réussis.
- **Tests supprimés avec leur code mort :** 738 (inline dans les 7 modules morts) + 1 (`tier_5_comprehensive::snapshot_export_and_restore_roundtrip`) = **739 tests**, tous listés nominativement dans leurs commits respectifs.
- **Résultat `make test-exofs` :** `2157 passed; 0 failed; 0 ignored; 228 filtered out` (soit 2 385 tests total dans `exo-os-kernel`, dont 3 `#[ignore]` hors ExoFS → 2 382 tests exécutés = 3 121 - 739 exactement).

## 4. Vérifications et portes de qualité

- `cargo check --locked --target x86_64-unknown-none --offline -Z build-std=core,alloc,compiler_builtins -Z build-std-features=compiler-builtins-mem` (dans `kernel/`) : **OK** (0 erreur, 0 warning).
- `make test-exofs` : **OK** (`2157 passed; 0 failed; 0 ignored`, 0 warning).
- `python3 tools/check_crate_dag.py` : **OK** (67 manifests, 0 inversion).
- `python3 tools/check_abi_sync.py` : **OK** (322 `SYS_*`, 0 définition pirate).
- `python3 tools/check_ipc_policy_mirror.py` : **OK** (118 paires, miroir exact).
- `python3 tools/check_service_order.py` : **OK** (7/7 checks).
- `python3 tools/check_phoenix_strata.py` : **OK** (`errors: 0`).
- `python3 tools/audit_constants.py` : **OK** (`errors: 0`, `warnings: 0`).
- `python3 tools/scan_unsafe_contracts.py --dir all` : **1 038** (contre 1 049 sur la baseline, -11, aucune régression).
