# Miroir ExoPhoenix scellé au démarrage — 22 décembre 2026

Correction PHX-03 de [`docs/CORRECTIONS-REGISTRE.md`](../../CORRECTIONS-REGISTRE.md) : une corruption de `.text` survenue
avant la première bascule n'est plus prise pour la version saine.

| Élément | Valeur |
|---|---|
| Construction | `make iso-release`, profil par défaut `pure`, noyau non signé |
| Noyau (SHA-256) | `6e481415082b8514b078da719186e1d1701f189dc313ed28f95ce21f691ebea5` (28 994 824 octets) |
| ISO (SHA-256) | `52865a4b3ab90aaafbeb3e7e47e87fc9fcdc6889c074a5add3cce383f222c9ab` |
| Émulateur | QEMU 8.2.2, TCG, `q35`, `intel-iommu`, 2 Gio |
| Tests unitaires du noyau | 1 711 réussis, 0 échec |

| Cas `heal-cold` | Avant | Après |
|---|---|---|
| `.text` après la première bascule | Toujours corrompu | Réparé |
| Verdict du noyau | `HEALED=0`, `RESULT=PASS` | `HEALED=1`, `RESULT=PASS` |

Les 12 autres cas du banc, rejoués sur cette image, donnent les mêmes résultats qu'après la correction précédente
([`phoenix_task_kill_2026-12-22`](../phoenix_task_kill_2026-12-22/)) ; `text` et `deadlock` échouent toujours (PHX-02, PHX-04).
