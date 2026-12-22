# Survie à une faute Ring 0 par mise à mort de la tâche — 22 décembre 2026

Suite de [`phoenix_pure_injection_2026-12-22`](../phoenix_pure_injection_2026-12-22/) (même banc, noyau d'avant la correction).
Suivi des corrections : [`docs/CORRECTIONS-REGISTRE.md`](../../CORRECTIONS-REGISTRE.md).

| Élément | Valeur |
|---|---|
| Construction | `make iso-release`, profil par défaut `pure`, 2 passes, noyau non signé |
| Noyau (SHA-256) | `2e877157b4beebaf87575478f8a8943be8453d9309f0cc12c76ff28bbffc9d61` (28 989 104 octets) |
| ISO (SHA-256) | `b06104aa15779745e1f3f526f6233a6f6274d6da8e7c7619d32d9747c66e20cf` |
| Hygiène | `run_security_audit.py --s0-only` : `S0 PASS` |
| Émulateur | QEMU 8.2.2, TCG, `q35`, `intel-iommu`, 2 Gio |
| Tests unitaires du noyau | 1 710 réussis, 0 échec (1 699 avant) |
| Qualification existante F1–F9 | 9 réussis, 0 échec (`run_phoenix_qualification.py`, TCG, `-smp 4`, build `compat` avec injection) |

`<cas>-smp<N>.txt` : rapport du banc. `<cas>-smp<N>-e9.txt` : sortie complète de l'invité.
`ud2-x20` : vingt fautes de suite, puis une bascule ExoPhoenix volontaire.
