# Injection de fautes externe sur l'image `pure` — 22 décembre 2026

Analyse et corrections : [`docs/CORRECTIONS-REGISTRE.md`](../../CORRECTIONS-REGISTRE.md).

| Élément | Valeur |
|---|---|
| Commit testé | `d2e3a5a` |
| Construction | `make iso-release`, profil par défaut `pure`, 2 passes, noyau non signé |
| Noyau (SHA-256) | `8196dbfbbfb7897490e2a460e980c897c42f5f8b198674f4d897755dd11ca09b` (27 929 304 octets) |
| ISO (SHA-256) | `7b689dbc3dc585054fe3192fc64f01e6a0c6f0d33de9c5387026394c25489139` |
| Hygiène | `run_security_audit.py --s0-only` : `S0 PASS` ; aucun symbole `phoenix_inject` ni `fault_inject` |
| Émulateur | QEMU 8.2.2, TCG, `q35`, `intel-iommu`, 2 Gio |
| Banc | [`scripts/qemu/run_phoenix_pure_injection.py`](../../../scripts/qemu/run_phoenix_pure_injection.py) |

Pour chaque cas, `<cas>-smp<N>.txt` contient le rapport (injection, état des vCPU, verdict) et
`<cas>-smp<N>-e9.txt` la sortie complète de l'invité sur le port `0xE9`, sans les codes ANSI.

Les `Cargo.lock` manquants (correction CI-01) ont été générés au moment de la construction :
les SHA-256 ne sont donc pas garantis identiques lors d'une reconstruction.
