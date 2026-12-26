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
| Clavier et souris USB, sans prise PS/2 | Marchent depuis le 24 décembre 2026 (HW-15) |
| Disque NVMe ou SATA | Marche depuis le 24 décembre 2026 (HW-09) |
| Carte réseau Intel d'un PC récent | Reconnue depuis le 24 décembre 2026. Seule la 82574L a été essayée : aucun émulateur ne propose les I217 à I219 |
| Carte réseau Realtek | Pilote écrit le 25 décembre 2026 (HW-25). Seule la RTL8139C+ a été essayée ; les RTL8168 et RTL8111 des vrais PC sont à essayer en premier. RTL8125 : non prise en charge |

Rien de tout cela n'a encore été essayé sur un vrai PC.

---

## 2. Réseau

| Élément | État | Priorité | Détail |
|---|---|---|---|
| Pilotes de cartes réelles (Intel récentes, Realtek) | ◐ | 1 | Voir §1 |
| IPv6 | ✅ | — | Fait le 24 décembre 2026, essayé contre un noyau Linux. Manquent les fragments (rares : UDP de plus de 1 452 octets), DHCPv6, et l'outil de diagnostic du bureau, encore en IPv4 seulement |
| Débit | ◐ | 2 | Mesuré contre Linux, dans un émulateur : 52 à 74 Mio/s de près, 24 à 41 à 20 ms, 13 à 18 à 80 ms. Manquent : plusieurs cœurs pour un même serveur réseau, le découpage par la carte (TSO), les interruptions MSI, et une mesure sur un vrai PC. Une connexion **acceptée** par la machine garde 256 Kio dans chaque sens |
| Nombre de connexions | ◐ | 2 | 64 sockets, 8 ports en écoute, 4 connexions en attente par port |
| Réglages : adresse fixe, état des connexions | ❌ | 2 | DHCP seulement ; ni `ip`, ni `netstat` |
| Client HTTP courant, SSH | ❌ | 2 | `tlsget` est un outil d'essai |
| Multicast, mDNS | ❌ | 3 | Les options sont acceptées, sans effet |
| Wi-Fi | ◐ | 3 | La partie logicielle (802.11 et WPA2) est faite et vérifiée contre `hostapd`. **Il manque un pilote de carte**, donc rien ne se connecte : voir [WIFI.md](WIFI.md) |
| Bluetooth | ❌ | 3 | Demande d'abord l'USB |
| mTLS, révocation des certificats | ❌ | 3 | |
| Barrière dans les pilotes | ❌ | 3 | La politique est appliquée dans `network_server` |

## 3. Pilotes et matériel

| Élément | État | Priorité | Détail |
|---|---|---|---|
| USB | ◐ | 1 | Claviers, souris, concentrateurs (HW-15) et clés (HW-22) sur contrôleur xHCI. Pas de son ni de réseau ; pas de contrôleur d'avant 2012 (EHCI, UHCI) |
| IOMMU | ◐ | 1 | Intel VT-d : chaque appareil est enfermé dans les pages de son pilote (HW-02, HW-03). AMD-Vi : code jamais mis en marche. Rien d'essayé sur vrai matériel |
| Mise en veille, batterie, température | ❌ | 2 | Seulement arrêt et redémarrage |
| Économie d'énergie du processeur | 🔌 | 2 | `scheduler/energy` : la fréquence n'est jamais changée |
| Son | ◐ | 2 | Bips et sons système. Les applications ne peuvent pas jouer de son ; ni micro, ni volume |
| Cartes graphiques | ◐ | 3 | Image du micrologiciel ou `virtio-gpu` en 2D. Pas de 3D |
| VirtIO Sound | ❌ | 3 | Fichier vide |
| ARM64 | ❌ | 3 | Emplacement réservé |

## 4. Stockage

| Élément | État | Priorité | Détail |
|---|---|---|---|
| Fichier en plusieurs morceaux, défragmentation | ❌ | 2 | FS-42 : un fichier est d'un seul tenant. Sur un disque usé, un gros fichier peut être refusé alors qu'il reste de la place |
| Chiffrement du disque | ✅ | — | Disque entier, mot de passe demandé par `exo-boot`, sur une image faite avec `exofs-mkroot --password-file`. Manquent le changement de mot de passe et le chiffrement d'un disque déjà installé |
| Monter un disque (`mount`) | ❌ | 2 | Aucun appel système |
| FAT et exFAT | ✅ | | Clés USB, dans `/mnt/usb` (HW-22) |
| ext4, NTFS | 🔌 | 2 | Un début de lecture d'ext4 existe (`exo-fs-formats`) ; son serveur répond toujours « aucun volume » et n'est pas lancé |
| Instantanés | ◐ | 3 | FS-23 : perdus au redémarrage |
| Compression, déduplication | 🔌 | 3 | FS-25 |
| Quotas | ❌ | 3 | |

## 5. Noyau : processeur et mémoire

| Élément | État | Priorité | Détail |
|---|---|---|---|
| Plusieurs cœurs dans le noyau à la fois | ❌ | 3 | Un seul verrou pour tout le noyau : les programmes qui l'appellent sans cesse s'attendent |
| Déplacer un fil déjà lancé vers un cœur plus libre | ❌ | 3 | Le cœur est choisi au lancement |
| Mémoire d'échange (swap) | 🔌 | 3 | Aucun disque ne s'y enregistre |

## 6. ExoPhoenix et sécurité

| Élément | État | Priorité | Détail |
|---|---|---|---|
| Protection matérielle des retours (CET) | ❌ | 2 | HW-08 |
| Puce TPM | ❌ | 2 | Les mesures de démarrage sont simulées en mémoire |
| Clés de protection de la mémoire (ExoVeil, PKS) | 🔌 | 2 | Les droits sont réglés, mais aucune page n'a de clé : rien n'est protégé |
| ExoShield | ◐ | 2 | Fait : ce que chaque commande fait de ses droits (prise en otage de fichiers, vidage, vol), fichiers rendus après une attaque, règles signées sur le contenu, modèle appris sur de vraies commandes, refus répétés, portes du réseau, plantages en série. copies gardées sur disque avec les fichiers abîmés, réponses gardées par programme. Manque : règles tenues à jour par le réseau, copies des fichiers d'une clé USB sur disque |
| Jetons (CapToken) pour les fichiers d'une personne | ✅ | 2 | Un programme n'a que les fichiers nommés dans la commande et ceux qu'il fait ; pour le reste, la personne répond. Manque : un droit pour les seuls noms d'un dossier, et suivre ce qu'un programme a lu |
| `pledge` : promesses `id`, `shm`, `signal`, `tty`, `dns` | ❌ | 3 | Acceptées, sans effet. Fichiers, réseau, `fork` et `exec` sont appliqués |
| Second noyau (Kernel B) | 🔌 | 2 | PHX-05 : le noyau se répare lui-même, le second ne tourne pas |
| Reconstruction par la forge | 🔌 | 2 | PHX-08 |
| Ménage après une tâche tuée, plafond de fautes | ❌ | 2 | PHX-09 |
| Comptes utilisateurs | 🔌 | 2 | Un utilisateur par serveur, un pour la console, `admin` pour changer le système avec un mot de passe. Manquent plusieurs personnes et l'ouverture de session |
| Isolement choisi par un programme (`seccomp`, `landlock`) | ❌ | 3 | |

## 7. Compatibilité Linux

| Élément | État | Priorité | Détail |
|---|---|---|---|
| Fuseau horaire | ❌ | 3 | Tout est en temps universel (UTC) |
| `clone3`, `waitid` sur un `pidfd` | ❌ | 3 | `timerfd`, `signalfd` et `pidfd` marchent depuis le 24 décembre 2026 |
| `getrusage`, `mlock`, `chroot`, attributs étendus | ❌ | 3 | |
| `io_uring`, `rseq` | ❌ | 3 | Les programmes savent s'en passer |
| Sémaphores et files de messages System V et POSIX | ❌ | 3 | |

## 8. Bureau, commandes et programmes

| Élément | État | Priorité | Détail |
|---|---|---|---|
| Applications Wayland courantes (GTK, Qt) | ◐ | 2 | 4 interfaces annoncées. Manquent `wl_output`, le presse-papiers, les sous-surfaces |
| Installer un programme | 🔌 | 2 | `exo-pkg` vérifie un paquet, aucun outil ne l'utilise |
| Installer Exo-OS sur un disque, le mettre à jour | ❌ | 2 | |
| Shell : `$( )`, `$(( ))`, fonctions, `case`, `<<` | ❌ | 3 | Refusés avec un message. Scripts, variables, `*`, `if`, `while`, `for`, tuyaux et tâches de fond marchent depuis le 24 décembre 2026, comparés à `sh` |
| Commandes : `df`, `mount`, `sed`, `awk`, `tar`, éditeur de texte | ❌ | 2 | `find`, `sort`, `head`, `tail`, `chmod`, `cut`, `uniq`, `tr`, `seq`, `tee`, `date`, `env` existent depuis le 24 décembre 2026 |
| Raison d'une panne du noyau dans le journal | ❌ | 3 | `/var/log/system.log` existe depuis le 24 décembre 2026, mais il lui manque les deux dernières secondes |

## 9. Tests

| Module | État | Priorité |
|---|---|---|
| `exo-boot` | Aucun test unitaire ; 15 cas sous QEMU | 1 |
| Pilotes `e1000`, `virtio-net`, `virtio-gpu` | Aucun test unitaire ; le réseau est couvert sous QEMU | 2 |
| Vraie machine | ❌ | 1 |

---

## 10. Ordre proposé pour la 0.3.0

1. **Essayer sur un vrai PC.** Tout est mesuré dans des émulateurs : c'est maintenant le plus grand inconnu.
2. **Regarder les bancs QEMU et Bochs de la CI** (`bench.yml`), qui tournent à chaque proposition.
3. **Le quotidien :** éditeur de texte, archives, installation sur un disque.

Le Wi-Fi attend une vraie carte pour écrire et essayer son pilote ([WIFI.md](WIFI.md)).
