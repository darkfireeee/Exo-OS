# Réparation du code noyau après une faute — 23 décembre 2026

Corrections PHX-02 et PHX-10 de [`docs/CORRECTIONS-REGISTRE.md`](../../CORRECTIONS-REGISTRE.md).

| Élément | Valeur |
|---|---|
| Construction | `make iso-release`, profil par défaut `pure`, noyau non signé |
| Noyau (SHA-256) | `20e203d1f4d2c41fdca5b64d7746cb2c24453ffee05af6051b08a882bb23c17d` (29 006 392 octets) |
| ISO (SHA-256) | `e72e54fa000edb1b63765ebb2c5b8ed1da765fdbf9da6249848ad35de79ac634` |
| Émulateur | QEMU 8.2.2, TCG, `q35`, `intel-iommu`, 2 Gio |
| Tests unitaires du noyau | 1 714 réussis, 0 échec |

| Cas | Avant | Après |
|---|---|---|
| `text` : fonction noyau corrompue, exécutée deux fois | Une tâche tuée à chaque exécution, code toujours corrompu | Une seule tâche tuée, 8 octets réparés, la 2e exécution répond |
| `mirror` : la copie de référence est corrompue aussi | Non testé | Arrêt franc, « code noyau irréparable » |

Les autres cas du banc donnent les mêmes résultats que pour
[`phoenix_mirror_seal_2026-12-22`](../phoenix_mirror_seal_2026-12-22/) ; `deadlock` échoue toujours (PHX-04).
