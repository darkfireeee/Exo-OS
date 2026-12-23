# Boucle du noyau, CET et x2APIC — 23 décembre 2026

Corrections PHX-04 (suite), HW-06, HW-07, SEC-01 et SEC-02 de
[`docs/CORRECTIONS-REGISTRE.md`](../../CORRECTIONS-REGISTRE.md).

| Élément | Valeur |
|---|---|
| Construction | `make iso-release`, profil par défaut `pure`, noyau non signé |
| Noyau (SHA-256) | `690a055719a41518cbb32087d6901c8698d4006c230a4fde7b7f6a42b3816823` (29 185 776 octets) |
| ISO (SHA-256) | `7caf2f4e92f8feed9bc8bd2bcae54787341d53201c7afeb7315738aa1f9381c4` |
| Noyau « avant » | commit `59a32ee`, reconstruit pour cet essai (`22296dcb…`), journaux dans `avant/` |
| Émulateurs | QEMU 8.2.2 TCG (banc), QEMU 10.2.1 TCG (x2APIC), Bochs 3.0 (CET) |
| Tests unitaires du noyau | 1 721 (3 nouveaux) |
| Qualification F1 à F9 (image d'injection, TCG, 4 cœurs) | 9 sur 9, aucune fausse alerte de blocage |

Rien n'a été mesuré sous KVM ni sur une vraie machine.

## 1. Boucle avec interruptions actives

| Cas | Résultat |
|---|---|
| `loop`, 4 cœurs, noyau « avant » | Système figé, rien de signalé |
| `loop`, 4 cœurs et 1 cœur | Tâche tuée au bout de 10 s, shell vivant |
| `loop --repeat 2`, puis une bascule | Deux tâches tuées, bascule réussie |
| `loop-lock` : un verrou noyau est tenu | Raison affichée ; le système reste figé tant que la tâche boucle |

## 2. Processeur avec CET (Bochs, modèle `tigerlake`)

| Noyau | Résultat |
|---|---|
| Avant | `#GP` pendant `exoseal`, arrêt du démarrage (`avant/cet.txt`) |
| Avant, modèle sans CET (`corei7_icelake_u`) | Démarrage complet (témoin) |
| Après | Démarrage complet, « CET présent mais non activé » (`cet-apres.txt`) |

L'ISO de cet essai ne contient que le noyau : l'émulation est trop lente pour lire le disque
ExoFS. Le démarrage va donc jusqu'au bout, puis constate l'absence d'init. Aucun changement de tâche n'a
été exécuté sur un processeur avec CET.

## 3. Firmware en mode x2APIC (QEMU 10.2.1, `-cpu qemu64,+x2apic`)

GRUB active le mode avant le noyau (`wrmsr 0x1b 0xfee00d00`), ce qui simule un tel firmware.

| Noyau | Résultat |
|---|---|
| Avant | `#GP` pendant l'initialisation de l'APIC (`avant/x2apic.txt`) |
| Après, 4 cœurs | Shell atteint ; cas `control`, `switch`, `ud2` et `deadlock` réussis (`x2apic/`) |

## 4. Défauts trouvés en chemin

- **`CR0.WP` à 0 sur les 4 cœurs** : le noyau ignorait la lecture seule des pages. Bochs l'a révélé en
  refusant d'activer CET. Relevé après correction : `CR0 = 0x8001003b` ou `0x80010033` partout.
- **Tampons ExoFS non vérifiés** : le cas `uptr` rejoue l'appel système 500 avec trois tampons.

| Tampon | Avant (`avant/uptr-smp4.txt`) | Après |
|---|---|---|
| Mémoire du programme (témoin) | Écrite, retour 0 | Écrite, retour 0 |
| Mémoire du noyau | **Écrite, retour 0** | Intacte, `EFAULT` |
| Page du programme en lecture seule | **Écrite, retour 0** | Intacte, `EFAULT` |

Tous les autres cas du banc donnent les mêmes résultats que pour
[`phoenix_stall_2026-12-23`](../phoenix_stall_2026-12-23/).

