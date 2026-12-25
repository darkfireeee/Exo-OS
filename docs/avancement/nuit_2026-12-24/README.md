# Rapport du 24 et du 25 décembre 2026

La PR : [darkfireeee/Exo-OS#15](https://github.com/darkfireeee/Exo-OS/pull/15).

## En bref

- **La liste est faite jusqu'au Wi-Fi**, et les limites de la première version de la PR sont levées, sauf deux :
  - **Le Wi-Fi ne marche pas encore.** Sa partie logicielle est vérifiée contre le vrai programme des bornes, mais il n'y a aucun pilote de carte. Aucun émulateur n'a de carte Wi-Fi.
  - **Rien n'a été essayé sur un vrai PC.** QEMU et Bochs restent des émulateurs.
- **`main` a une faille critique que cette PR corrige** : n'importe quel programme peut prendre la place du noyau en mémoire (SEC-23). C'est la première raison de fusionner.

Vérification complète de `354e6b85` : **77 contrôles sur 77**, 2 521 tests unitaires. Les bancs de GitHub passent tous sur le même commit.

## La liste, point par point

| # | Correction | État | Ce qui manque encore |
|---|---|---|---|
| 1 | Politique réseau en `enforce` | Fait | |
| 2 | Disques NVMe et SATA | Fait | |
| 3 | Mémoire pleine : tuer le plus gros programme | Fait | |
| 4 | USB : clavier, souris, concentrateurs, clés FAT et exFAT | Fait | |
| 5 | Cartes réseau de PC récents, Intel et Realtek | Fait, peu essayé | QEMU n'a que la 82574L (Intel) et la RTL8139C+ (Realtek). Les autres sont écrites d'après la documentation |
| 6 | Programmes et réglages signés, ancien noyau refusé, aussi avec GRUB | Fait | |
| 7 | Réseau : rapide, connexions non devinables, IPv6, heure par le réseau | Fait | Multicast, fragments en IPv6 |
| 8 | Fichiers contrôlés, droits et dates gardés, disque abîmé réparé | Fait | Un fichier en plusieurs morceaux (FS-42) |
| 9 | Appels Linux manquants (minuteries, signaux, `pidfd`) | Fait | `clone3`, `getrusage` |
| 10 | Shell, commandes, journal sur disque | Fait | `$( )`, fonctions, `sed`, `awk`, éditeur de texte |
| 11 | Utiliser tous les cœurs, aussi pour les fils d'un même programme | Fait | Un seul cœur à la fois dans le noyau |
| 12 | Wi-Fi | **À moitié** | Pilote d'une carte, WPA3 |

## Les limites levées ensuite

| Limite | Maintenant |
|---|---|
| Bancs QEMU et Bochs absents de la CI | GitHub les lance à chaque envoi |
| Cartes Realtek, IPv6, heure par le réseau, clés USB, réparation de disque | Faits |
| Adresse aléatoire du noyau (KASLR) | Faite : 260 000 places, une nouvelle à chaque démarrage |
| Réglages de `/etc` non signés, ISO GRUB qui ne vérifie rien | Signés, et vérifiés aussi après GRUB |
| Mémoire au-delà de 4 Gio inutilisée | Toute la mémoire sert, essayé avec 6, 12 et 64 Gio |
| Un appareil pouvait écrire partout en mémoire | Chaque appareil n'atteint que les pages de son pilote (Intel VT-d ; pas AMD) |

## Les choix d'architecture

- **NVMe et SATA restent dans le noyau.** Il a besoin de la racine avant tout serveur.
- **Les fils d'un programme se répartissent sur tous les cœurs.** Les garder sur un seul était plus simple, mais un programme n'allait pas plus vite.
- **`fixup.rs` reste supprimé.** Il causait un blocage, et rien d'autre ne s'en servait.
- **Le noyau se déplace lui-même**, plutôt que `exo-boot` : le résultat est le même avec GRUB.
- **Un fichier sans place d'un seul tenant est refusé tout de suite**, plutôt que perdu à l'enregistrement.

## Les défauts les plus graves trouvés en attaquant

Aucun n'était dans la liste.

- **N'importe quel programme pouvait remplacer le noyau par sa propre mémoire** (SEC-23). La machine se figeait ; un programme malveillant pouvait sans doute prendre le contrôle. Présent dans `main`.
- **Un programme pouvait faire prendre au noyau ses propres données à une adresse de son choix** (SEC-17). Présent dans `main`.
- **`exo-boot` refusait de démarrer un PC de plus de 4 Gio** (HW-28), donc presque tous. Présent dans `main`.
- **Un programme de plus de 256 Mio pouvait arrêter la machine avec un seul `fork`** (MEM-09). Présent dans `main`.
- **La protection contre Meltdown ne cachait rien, et l'adresse aléatoire était factice** (SEC-24, SEC-25).
- **N'importe quel serveur contacté pouvait éteindre le réseau** d'un seul octet (NET-06).
- **Tuer un programme qui avait une connexion ouverte pouvait arrêter la machine** (SYS-07).
- **Sur un disque plein, une copie « réussie » disparaissait à l'extinction** (FS-40), et sur un disque morcelé aussi (FS-42).
- **Si la liste des droits était abîmée, les fichiers privés devenaient lisibles par tous** (FS-39).
- **`exo-boot` effaçait la première entrée de démarrage du PC** (HW-17) : Windows aurait pu ne plus démarrer.

Tout est dans [CORRECTIONS-REGISTRE.md](../../CORRECTIONS-REGISTRE.md) et [CORRECTIONS-EXOFS.md](../../CORRECTIONS-EXOFS.md).

## Comment chaque correction a été attaquée

- **42 paliers d'attaque** dans le système en marche, sur quatre cœurs.
- **Un essai long** : quatre cœurs chargés, des bascules ExoPhoenix et des attaques ensemble.
- **Coupures de courant** pendant l'écriture, sur quatre sortes de disques, et des disques abîmés au hasard.
- **Un vrai Linux en face** pour le réseau, avec 20 ms de distance et 1 % de paquets perdus, puis un correspondant qui ne respecte aucune règle.
- **Des appareils malveillants**, qui écrivent hors de leurs pages.
- **Le vrai `sh`** et les vraies commandes de Linux, pour comparer les résultats du shell.
- **Le vrai `hostapd`** pour le Wi-Fi, avec un attaquant au milieu.
- **Bochs**, plus strict que QEMU, à deux processeurs.

## Mesures

| | Avant | Après |
|---|---|---|
| Trois calculs lancés ensemble (4 cœurs) | 131 s | 55 s |
| Envoi réseau à 20 ms de distance | 0,7 Mo/s | 5 Mo/s |
| Réception réseau à 20 ms de distance | 0,7 Mo/s | 4,9 Mo/s |

Ces mesures viennent d'un émulateur : seul le rapport entre les deux compte. Une partie du gain profite à tout le système : chaque appel au noyau parcourait une table de 1 024 cases pour rien (CPU-08). Déplacer le noyau n'a pas de coût visible sur le réseau.

Un cas est plus lent : remplir toute la mémoire à plusieurs programmes prend 38 s au lieu de 18, car un seul cœur à la fois peut être dans le noyau.

## Ce que tu as à faire

1. **Fusionner la PR**, avec « Create a merge commit ».
2. **Refaire le disque** si tu utilises `exo-boot` : il refuse maintenant un disque sans liste signée.
3. **Essayer sur un vrai PC** avec une clé de démarrage. C'est maintenant l'information la plus utile. Prends une machine sans données importantes, si possible avec une carte réseau Realtek RTL8111 ou RTL8168.
4. **Pour le Wi-Fi**, trouver une carte PCIe Atheros `ath9k` : [WIFI.md](../../WIFI.md) dit pourquoi celle-là.
