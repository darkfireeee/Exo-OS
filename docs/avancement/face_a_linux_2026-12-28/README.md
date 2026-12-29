# Exo-OS face à Linux et aux systèmes de recherche (28 décembre 2026)

**Tout est mesuré dans un émulateur (QEMU, TCG), jamais sur une vraie machine.** Les deux systèmes tournent dans la même machine, avec
le même programme. Linux est le noyau 6.8 d'Ubuntu, avec les mêmes protections contre les lectures du processeur (`pti=on`).

## Vitesse, un seul programme

| | Linux | Exo-OS | Exo-OS est |
|---|---|---|---|
| Appel le plus simple (`getpid`) | 0,38 µs | 0,23 µs | 1,7 fois plus rapide |
| Lire 1 octet de `/dev/zero` | 0,74 µs | 1,14 µs | 1,6 fois plus lent |
| Écrire 1 octet dans `/dev/null` | 0,68 µs | 0,77 µs | 1,1 fois plus lent |
| Céder sa place | 1,11 µs | 0,59 µs | 1,9 fois plus rapide |
| Signal à soi-même | 5,11 µs | 4,09 µs | 1,2 fois plus rapide |
| Tube, aller-retour | 15,06 µs | 10,67 µs | 1,4 fois plus rapide |
| Socket local, aller-retour | 22,53 µs | 15,49 µs | 1,5 fois plus rapide |
| Futex, aller-retour | 15,20 µs | 5,70 µs | 2,7 fois plus rapide |
| `fork`, fin, attente | 266,25 µs | 148,97 µs | 1,8 fois plus rapide |
| `fork`, `execve`, fin, attente | 418,38 µs | 228,61 µs | 1,8 fois plus rapide |
| Réserver et rendre 1 Mio | 13,35 µs | 5,40 µs | 2,5 fois plus rapide |
| 1 024 pages neuves | 6,10 ms | 2,09 ms | 2,9 fois plus rapide |
| `poll` d'un fichier | 0,90 µs | 1,52 µs | 1,7 fois plus lent |
| `stat` | 7,77 µs | 6,72 µs | 1,2 fois plus rapide |
| Ouvrir et fermer un fichier | 10,32 µs | 15,04 µs | 1,5 fois plus lent |
| Lire 4 Kio déjà en mémoire | 2,27 µs | 2,25 µs | égal |
| Lire 1 Mio déjà en mémoire | 220,48 µs | 226,46 µs | égal |
| Écrire 4 Kio | 2,95 µs | 4,26 µs | 1,4 fois plus lent |
| Créer puis effacer un fichier | 89,77 µs | 67,96 µs | 1,3 fois plus rapide |
| Tube, débit | 967 Mio/s | 959 Mio/s | égal |
| TCP dans la machine, aller-retour | 39,54 µs | 57,20 µs | 1,4 fois plus lent |
| TCP dans la machine, débit | 1018 Mio/s | 458 Mio/s | 2,2 fois plus lent |

On compte des instructions, pas du temps : un vrai processeur a des caches et des prédictions que l'émulateur n'a pas. « Écrire 4 Kio et
attendre le disque » n'est pas dans le tableau : la comparaison ne serait pas juste, les deux ne demandent pas la même chose au disque.

```bash
python3 scripts/qemu/compare_with_linux.py --iso exo-os.iso --root racine --linux linux/boot/vmlinuz-6.8 --append pti=on
```

## Après une panne du noyau

La machine est arrêtée à un moment au hasard pendant qu'elle travaille dans le noyau, une chose y est abîmée de l'extérieur, et elle
repart. Sept programmes disent ensuite ce qu'ils ont perdu. Seules comptent les pannes qui ont eu un effet.

| | Linux 6.8 | Exo-OS |
|---|---|---|
| Pannes qui ont eu un effet | 274 | 529 |
| **Tout continue, ou un seul programme perdu** | **17,9 %** | **96,0 %** |

En détail, par nombre de pannes :

| | Linux 6.8 | Exo-OS |
|---|---|---|
| Personne ne perd rien | 5 | 441 |
| Un seul programme perdu | 44 | 67 |
| Le noyau est remplacé, les programmes sont perdus | | 6 |
| Plusieurs programmes perdus | 7 | 4 |
| Un programme reçoit une donnée fausse | 1 | 6 |
| Machine perdue | 217 | 5 |

Mêmes tirages, même outil et même ordinateur, le 28 décembre 2026, avec le noyau de `fda8dc03`. Sur les 217 machines Linux perdues, 189 ont
écrit une panique ou une erreur grave, et 28 n'ont plus rien dit pendant 60 s. Quand tout continue, le plus long moment sans réponse d'Exo-OS
est de 5 ms (médiane), et de 500 ms dans 95 % des cas. L'ordinateur faisait autre chose en même temps.

Une campagne plus petite avait donné 25,9 % sur 112 pannes pour Linux et 95,8 % sur 378 pour Exo-OS. **Ce qui n'est pas bon :** l'objectif est de
98,5 %, et les données fausses sont passées de 1 sur 378 à 6 sur 529. Ces 21 cas ne sont pas encore corrigés.

```bash
python3 scripts/qemu/run_fault_campaign.py --count 200
```

### Et les systèmes de recherche ?

Ces chiffres viennent de leurs auteurs. **Ils ne se comparent pas directement aux nôtres** : autres pannes, autres machines, autres programmes.

| Système | Survie annoncée | Durée de la reprise |
|---|---|---|
| Otherworld (2010), un second noyau reprend les programmes | 97 % | un redémarrage du noyau |
| NiLiHype (2018), hyperviseur, sans redémarrer | plus de 88 % | 22 ms |
| ReHype (2011), hyperviseur redémarré sous ses machines | plus de 90 % | 713 ms |
| Theseus (2020), noyau en Rust | 69 % | |

Ce qu'Otherworld fait et pas nous : garder les programmes quand le noyau est remplacé. Chez nous, ils repartent de zéro. En échange, ce cas est
rare : presque toujours, le même noyau continue et personne ne perd rien.

## Fichiers

Chaque heure et chaque jour, le disque garde ce que sont les fichiers (`/.versions/<date>/`). Un programme qui a tous les droits, et qui
change l'heure de la machine, ne peut ni les modifier ni les effacer (`run_versions_check.py`). **Contrepartie : la place d'un fichier effacé
n'est rendue qu'après 2 jours, ou 30 jours s'il était là au point du jour**, sauf si le disque est presque plein au moment de prendre le point.
