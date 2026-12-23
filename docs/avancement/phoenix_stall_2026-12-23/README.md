# Détection des blocages avec interruptions coupées — 23 décembre 2026

Correction PHX-04 de [`docs/CORRECTIONS-REGISTRE.md`](../../CORRECTIONS-REGISTRE.md).

| Élément | Valeur |
|---|---|
| Construction | `make iso-release`, profil par défaut `pure`, noyau non signé |
| Noyau (SHA-256) | `4179eb5ed9e57c422830ae4cd5364fd2f3477b1772af58c3b83d7b7069a4bee7` (29 033 568 octets) |
| ISO (SHA-256) | `db0f9549f1d4b6b4bc0377db6bf4ca994c601dc91bfb23a7b5f2a8df90e4c646` |
| Émulateur | QEMU 8.2.2, TCG, `q35`, `intel-iommu`, 2 Gio |
| Tests unitaires du noyau | 1 718 (4 nouveaux) |

| Cas | Avant | Après |
|---|---|---|
| `deadlock`, 2 et 4 cœurs | Système figé, rien de signalé | Tâche tuée au bout de 10 s, shell vivant |
| `deadlock --repeat 2`, puis une bascule | Non testé | Deux tâches tuées, bascule réussie |
| `deadlock-lock` : un verrou noyau est tenu | Non testé | Arrêt franc, « verrou noyau tenu » |
| `deadlock`, 1 cœur | Système figé | Système figé ; le démarrage annonce « blocages non surveillés » |

Tous les autres cas du banc donnent les mêmes résultats que pour
[`phoenix_repair_2026-12-23`](../phoenix_repair_2026-12-23/).

## Marge avant une fausse alerte

Plus long silence du battement du cœur 0, mesuré depuis l'hôte (échantillon toutes les 20 ms environ) :

| Activité | Silence |
|---|---|
| Shell au repos, `ls`, `sync`, `tree`, `exo audit` | 19 à 38 ms |
| `cp`, `grep` et `wc` sur un fichier de 2 Mo | 61 à 63 ms |
| Bascule ExoPhoenix volontaire | 214 ms |
| **Seuil de détection** | **10 000 ms** |
