# Démarrage vérifié — 23 décembre 2026

Corrections SEC-03, SEC-04, FS-01 et HW-04 de
[`docs/CORRECTIONS-REGISTRE.md`](../../CORRECTIONS-REGISTRE.md).

| Élément | Valeur |
|---|---|
| Noyau (SHA-256) | `896f69e84b57313d9b259a7e5148c8f68aa2e2da4a1cccdc883bd5c56ab994f8` (31 469 168 octets), profil `pure` |
| Émulateur | QEMU 8.2.2 TCG, OVMF, 4 cœurs, `intel-iommu`, un disque GPT (partition EFI et racine ExoFS) |
| Clés | Jetables, générées par le banc ; clés de test publiques d'OVMF pour Secure Boot |
| Tests unitaires du noyau | 1 770 (6 nouveaux) |
| Non-régression par GRUB | 20 cas du banc Phoenix conformes ; F1 à F9 : 9 sur 9 (image d'injection) |

Rien n'a été essayé sur une vraie machine.

## Chaîne de démarrage (`make test-verified-boot`)

| Cas | Secure Boot | Résultat |
|---|---|---|
| `signed` : noyau signé | Non | Shell atteint ; le noyau signale que Secure Boot est inactif |
| `tampered` : un octet modifié | Non | Refusé par `exo-boot` |
| `other-key` : signé par une autre clé | Non | Refusé par `exo-boot` |
| `unsigned` | Non | Refusé par défaut |
| `unsigned-dev` : `secure_boot_required=false` | Non | Shell atteint ; le noyau signale qu'il n'est pas vérifié |
| `sb-signed` : tout est signé | Oui | Shell atteint, « chaine de demarrage verifiee » |
| `sb-unsigned` : noyau non signé, `secure_boot_required=false` | Oui | Refusé quand même |
| `sb-loader` : `exo-boot` non signé | Oui | Refusé par le firmware |

## Reprise après faute par ce chemin (`exophoenix/`)

Cas `control`, `switch`, `deadlock` et `text` du banc Phoenix, à 4 cœurs : même résultat que par GRUB.

## Avant correction

Un noyau correctement signé ne démarrait pas : `exo-boot` affichait sa vérification, puis plus rien. Ce
constat vient des essais de mise au point, dont les journaux n'ont pas été gardés.

## Limites

- La racine ExoFS n'est pas signée (SEC-05), et n'est trouvée que sur un disque VirtIO ou IDE (HW-09).
- Le noyau doit pouvoir occuper 1 à 95 Mio. OVMF réserve une partie de cette zone quand la mise en
  veille est active : elle est coupée dans le banc.
- Le chemin BIOS d'`exo-boot` ne peut pas charger le noyau actuel, et le dit.
