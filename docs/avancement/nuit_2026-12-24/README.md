# Rapport de la nuit du 23 au 24 décembre 2026

## En bref

La liste est faite jusqu'au Wi-Fi, avec deux réserves :

- **Le Wi-Fi ne marche pas encore.** Sa partie logicielle est faite et vérifiée contre le vrai programme des bornes, mais il n'y a aucun pilote de carte. Ni QEMU ni Bochs n'ont de carte Wi-Fi : j'aurais dû l'écrire sans jamais pouvoir l'essayer.
- **Rien n'a été essayé sur un vrai PC.** QEMU et Bochs restent des émulateurs.

Vérification complète de `a59b4e16` : **69 contrôles sur 69**, 2 431 tests unitaires. Un essai long a ensuite montré deux défauts critiques que ces contrôles ne voyaient pas. Ils sont corrigés, et l'essai est devenu un contrôle permanent.

La PR : [darkfireeee/Exo-OS#15](https://github.com/darkfireeee/Exo-OS/pull/15).

## La liste, point par point

| # | Correction | État | Ce qui manque encore |
|---|---|---|---|
| 1 | Politique réseau en `enforce` | Fait | |
| 2 | Disques NVMe et SATA | Fait | |
| 3 | Mémoire pleine : tuer le plus gros programme | Fait | |
| 4 | USB : clavier, souris, concentrateurs | Fait | Clés USB |
| 5 | Cartes réseau de PC récents | Intel seulement | Realtek : aucun émulateur ne l'a. Des Intel ajoutées, seule la 82574L est essayée |
| 6 | Programmes signés, ancien noyau refusé | Fait | Adresse aléatoire du noyau (KASLR) |
| 7 | Réseau rapide et connexions non devinables | Fait | IPv6, heure par le réseau, multicast |
| 8 | Fichiers contrôlés, droits et dates gardés | Fait | Réparer un disque abîmé |
| 9 | Appels Linux manquants (minuteries, signaux, `pidfd`) | Fait | `clone3`, `getrusage` |
| 10 | Shell, commandes, journal sur disque | Fait | `$( )`, fonctions, `sed`, `awk`, éditeur de texte |
| 11 | Utiliser tous les cœurs, aussi pour les fils d'un même programme | Fait | Un seul cœur à la fois dans le noyau |
| 12 | Wi-Fi | **À moitié** | Pilote d'une carte, WPA3 |

## Les défauts les plus graves trouvés en attaquant

Aucun n'était dans la liste : ce sont les attaques qui les ont montrés.

- **Un programme pouvait faire prendre au noyau ses propres données à une adresse de son choix**, dès que l'horloge sonnait au mauvais instant. Seule une protection du processeur (SMAP) l'empêchait de prendre le contrôle de la machine.
- **La machine se figeait** pendant une bascule ExoPhoenix sous forte charge.
- **Un programme pouvait bloquer toute la machine 10 s** avec une seule instruction interdite.
- **Une page partagée pouvait être remplacée par des zéros** quand le noyau y écrivait après un `fork`.
- **`exo-boot` effaçait la première entrée de démarrage du PC** : Windows ou un autre système aurait pu ne plus démarrer.
- **Les numéros de connexion étaient les mêmes à chaque démarrage** : un attaquant pouvait les deviner.
- **Le premier cœur était occupé à 100 % sans rien faire**, à cause d'un disque et d'une carte réseau sur la même ligne d'interruption.
- **`poweroff` et `reboot` ne marchaient pas.**

Tout est dans [CORRECTIONS-REGISTRE.md](../../CORRECTIONS-REGISTRE.md) et [CORRECTIONS-EXOFS.md](../../CORRECTIONS-EXOFS.md).

## Comment chaque correction a été attaquée

- **37 paliers d'attaque** dans le système en marche, sur quatre cœurs. Les huit derniers sont nouveaux : pages partagées, signaux, fichiers privés, minuteries, programmes simultanés, fautes sous interruptions, appareils demandés par un programme ordinaire, fils simultanés.
- **Un essai long** : quatre cœurs chargés, des bascules ExoPhoenix et des attaques ensemble.
- **Coupures de courant** pendant l'écriture, sur quatre sortes de disques.
- **17 essais de démarrage** : noyau modifié, programme ou réglage modifié, ancien noyau, clé USB, etc.
- **Un vrai Linux en face** pour le réseau, avec 20 ms de distance et 1 % de paquets perdus.
- **Le vrai `sh`** et les vraies commandes de Linux, pour comparer les résultats du shell.
- **Le vrai `hostapd`** pour le Wi-Fi, avec un attaquant au milieu.
- **Bochs**, plus strict que QEMU, à deux processeurs. Lui seul a montré que `/tmp` manquait.

## Mesures

| | Avant | Après |
|---|---|---|
| Trois calculs lancés ensemble (4 cœurs) | 131 s | 55 s |
| Réception réseau à 20 ms de distance | 0,7 Mo/s | 8 Mo/s |

Ces temps viennent d'un émulateur : seul le rapport entre les deux compte.

Un cas est plus lent : remplir toute la mémoire à plusieurs programmes prend 38 s au lieu de 18, car un seul cœur à la fois peut être dans le noyau.

## Ce que tu as à faire

1. **Relire et fusionner la PR**, avec « Create a merge commit ». Les fichiers à relire en premier sont dans sa description.
2. **Refaire le disque** si tu utilises `exo-boot` : il refuse maintenant un disque sans liste signée.
3. **Essayer sur un vrai PC** avec une clé de démarrage. C'est maintenant l'information la plus utile. Prends une machine sans données importantes.
4. **Pour le Wi-Fi**, trouver une carte PCIe Atheros `ath9k` : [WIFI.md](../../WIFI.md) dit pourquoi celle-là.
