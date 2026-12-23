# Ce qui manque, module par module

Inventaire du 23 décembre 2026, fait **dans le code** et non dans la documentation, au commit `bbc7258b`.
Il sert à choisir le contenu de la 0.3.0 ([PLAN-V0.3.0.md](PLAN-V0.3.0.md)). Les défauts, eux, sont dans
[CORRECTIONS-REGISTRE.md](CORRECTIONS-REGISTRE.md) et [CORRECTIONS-EXOFS.md](CORRECTIONS-EXOFS.md).

| Signe | Sens |
|---|---|
| ❌ | Absent : rien dans le code |
| 🔌 | Écrit, mais **branché à rien** : le code existe et ne sert pas |
| ◐ | Marche en partie |

**Priorité :** 1 = bloque un essai sur un vrai PC, ou la sécurité ; 2 = attendu d'un système courant ; 3 = plus tard.

---

## 1. D'abord : un vrai PC

Essayé sous QEMU avec un matériel de PC récent, à partir de l'ISO :

| Matériel | Résultat |
|---|---|
| Clavier USB, sans prise PS/2 | Le système démarre, mais **aucune touche n'arrive** |
| Disque NVMe | Le système démarre depuis l'ISO, mais **les fichiers sont perdus au redémarrage** |
| Disque SATA | Pareil |
| Carte réseau d'un PC récent | Aucun pilote : seules `virtio-net` et l'ancienne Intel 82540EM (`e1000`) sont reconnues |

Aujourd'hui, Exo-OS est donc utilisable en machine virtuelle, pas sur un PC courant.

---

## 2. Réseau

| Élément | État | Priorité | Détail |
|---|---|---|---|
| Pilotes de cartes réelles (Intel récentes, Realtek) | ❌ | 1 | Voir §1 |
| Politique bloquante par défaut | ◐ | 1 | `config/exonet/pacts.conf` est en mode `observe` : les refus sont notés, **pas appliqués** |
| IPv6 | ❌ | 2 | `AF_INET6` refusé. Demande l'adressage automatique, ICMPv6 et des règles IPv6 dans la politique signée |
| Contrôle de congestion TCP | ❌ | 2 | Aucun algorithme activé dans `smoltcp` |
| Débit | ◐ | 2 | Tampons TCP de 16 Kio : au mieux 0,8 Mo/s vers un serveur à 20 ms. Jamais mesuré |
| Nombre de connexions | ◐ | 2 | 64 sockets, 8 ports en écoute, 4 connexions en attente par port |
| Heure par le réseau (NTP) | ❌ | 2 | Et aucun appel pour régler l'heure (§7). TLS en dépend |
| Réglages : adresse fixe, état des connexions | ❌ | 2 | DHCP seulement ; ni `ip`, ni `netstat` |
| Client HTTP courant, SSH | ❌ | 2 | `tlsget` est un outil d'essai |
| Grands paquets UDP (fragmentation IP) | ❌ | 3 | Option de `smoltcp` non activée |
| Multicast, mDNS | ❌ | 3 | Les options sont acceptées, sans effet |
| Wi-Fi | ❌ | 3 | Demande un pilote par puce, le chargement de micrologiciels (absent), 802.11 et WPA2/WPA3 |
| Bluetooth | ❌ | 3 | Demande d'abord l'USB |
| mTLS, révocation des certificats | ❌ | 3 | |
| Barrière dans les pilotes | ❌ | 3 | La politique est appliquée dans `network_server` |

## 3. Pilotes et matériel

| Élément | État | Priorité | Détail |
|---|---|---|---|
| USB | ◐ | 1 | `usb_server` démarre le contrôleur, puis ne cherche aucun appareil : ni clavier, ni souris, ni clé |
| NVMe, SATA | 🔌 | 1 | Pilotes écrits et testés (47 tests), utilisés par rien. Le noyau ne connaît que VirtIO, IDE et l'image en mémoire |
| IOMMU sur vrai matériel | ◐ | 1 | Bus PCI 0 à 3 seulement, règles permissives (HW-01 à HW-03) |
| Mise en veille, batterie, température | ❌ | 2 | Seulement arrêt et redémarrage |
| Économie d'énergie du processeur | 🔌 | 2 | `scheduler/energy` : la fréquence n'est jamais changée |
| Son | ◐ | 2 | Bips et sons système. Les applications ne peuvent pas jouer de son ; ni micro, ni volume |
| Cartes graphiques | ◐ | 3 | Image du micrologiciel ou `virtio-gpu` en 2D. Pas de 3D |
| VirtIO Sound | ❌ | 3 | Fichier vide |
| ARM64 | ❌ | 3 | Emplacement réservé |

## 4. Stockage

| Élément | État | Priorité | Détail |
|---|---|---|---|
| Racine sur NVMe ou SATA | ❌ | 1 | HW-09 |
| Réparation (`fsck`) | ❌ | 1 | FS-20 |
| Somme de contrôle du contenu des fichiers | ❌ | 1 | FS-21 : un disque qui s'abîme ne se voit pas |
| Droits et dates gardés au redémarrage | ❌ | 2 | FS-24 |
| Droits selon le propriétaire | ◐ | 2 | À lire un fichier `0600`, un autre utilisateur n'est pas refusé (`path_ops/operations.rs:168`). Sans effet tant que tout tourne en `uid 0` |
| Chiffrement du disque | 🔌 | 2 | FS-22 : rien ne déverrouille un volume |
| Monter un disque (`mount`) | ❌ | 2 | Aucun appel système |
| FAT32, ext4 | 🔌 | 2 | Le décodage existe (`exo-fs-formats`) ; les deux serveurs répondent toujours « aucun volume » et ne sont pas lancés |
| Instantanés | ◐ | 3 | FS-23 : perdus au redémarrage |
| Compression, déduplication | 🔌 | 3 | FS-25 |
| Quotas | ❌ | 3 | |

## 5. Noyau : processeur et mémoire

| Élément | État | Priorité | Détail |
|---|---|---|---|
| Utiliser tous les cœurs | 🔌 | 1 | **Tous les programmes tournent sur le cœur 0** (`sched_cpus = 1`). L'équilibrage entre cœurs est écrit |
| Agir quand la mémoire est pleine | ◐ | 1 | Le programme qui demande la page de trop est tué, même si un autre a tout pris. Le choix du plus gros (`oom_kill`) est écrit, mais appelé par personne |
| Adresse du noyau aléatoire (KASLR) | 🔌 | 1 | `exo-boot` sait le faire, mais le noyau est lié à une adresse fixe |
| Mémoire d'échange (swap) | 🔌 | 3 | Aucun disque ne s'y enregistre |

## 6. ExoPhoenix et sécurité

| Élément | État | Priorité | Détail |
|---|---|---|---|
| Racine ExoFS signée | ❌ | 1 | SEC-05 : qui écrit sur le disque peut remplacer un serveur |
| Refus d'un ancien noyau signé | ❌ | 1 | Un vieux noyau vulnérable, mais bien signé, démarre |
| Protection matérielle des retours (CET) | ❌ | 2 | HW-08 |
| Puce TPM | ❌ | 2 | Les mesures de démarrage sont simulées en mémoire |
| Second noyau (Kernel B) | 🔌 | 2 | PHX-05 : le noyau se répare lui-même, le second ne tourne pas |
| Reconstruction par la forge | 🔌 | 2 | PHX-08 |
| Ménage après une tâche tuée, plafond de fautes | ❌ | 2 | PHX-09 |
| Comptes utilisateurs | ❌ | 2 | Pas de connexion ni de mot de passe : tout tourne en `uid 0`. La séparation se fait par service |
| Isolement choisi par un programme (`seccomp`, `landlock`) | ❌ | 3 | |

## 7. Compatibilité Linux

| Élément | État | Priorité | Détail |
|---|---|---|---|
| Régler l'heure (`clock_settime`) | ❌ | 2 | Et toujours en UTC |
| `timerfd`, `signalfd`, `pidfd`, `clone3` | ❌ | 2 | Attendus par beaucoup de programmes récents |
| Attente de signaux et minuteries POSIX (`sigsuspend`, `sigtimedwait`, `setitimer`, `timer_create`) | ❌ | 2 | |
| `getrusage`, `mlock`, `chroot`, attributs étendus | ❌ | 3 | |
| `io_uring`, `rseq` | ❌ | 3 | Les programmes savent s'en passer |
| Sémaphores et files de messages System V et POSIX | ❌ | 3 | |

## 8. Bureau, commandes et programmes

| Élément | État | Priorité | Détail |
|---|---|---|---|
| Applications Wayland courantes (GTK, Qt) | ◐ | 2 | 4 interfaces annoncées. Manquent `wl_output`, le presse-papiers, les sous-surfaces |
| Installer un programme | 🔌 | 2 | `exo-pkg` vérifie un paquet, aucun outil ne l'utilise |
| Installer Exo-OS sur un disque, le mettre à jour | ❌ | 2 | |
| Shell : scripts, variables, `*`, tâches de fond | ❌ | 2 | Un seul `\|` par commande |
| Commandes de base (`find`, `sort`, `head`, `tail`, `chmod`, `df`, `mount`, éditeur de texte) | ❌ | 2 | |
| Journal système gardé sur disque | ❌ | 2 | Après un arrêt brutal, rien ne dit pourquoi |

## 9. Tests

| Module | État | Priorité |
|---|---|---|
| `exo-boot` | Aucun test unitaire ; 8 cas sous QEMU | 1 |
| Pilotes `e1000`, `virtio-net`, `virtio-gpu`, USB | Aucun test unitaire ; le réseau est couvert sous QEMU | 2 |
| Bancs QEMU dans la CI | ❌ | 1 |
| Vraie machine | ❌ | 1 |

---

## 10. Ordre proposé pour la 0.3.0

1. **Brancher ce qui est déjà écrit :** NVMe et SATA, choix du programme à tuer quand la mémoire est pleine, KASLR,
   puis tous les cœurs.
2. **Rendre le PC utilisable :** USB (clavier, souris), puis une carte réseau récente.
3. **Fermer la chaîne de sécurité :** racine signée, refus d'un ancien noyau, politique réseau bloquante.
4. **IPv6**, le contrôle de congestion et l'heure par le réseau.
5. **Le quotidien :** journal sur disque, commandes et shell, installation.

Le Wi-Fi vient après : il a besoin du chargement de micrologiciels et d'un pilote par puce.
Faire marcher tous les cœurs est le plus risqué : beaucoup de code du noyau n'a jamais tourné en parallèle.
