# Exo-OS 0.3.0 « Alpha & Omega » — plan de travail

**État : brouillon.** À développer avec l'analyse des correctifs en cours et des modules en place.
Les parties marquées *À développer* attendent cette analyse.

**But :** une version alpha que d'autres peuvent essayer, où chaque module a de vrais tests et où
chaque frontière du système a été attaquée.

**Numéro de version :** `0.3.0-alpha.1`, puis `alpha.2`… « Alpha & Omega » est le nom de code, comme
« Strata » pour la 0.2.0 (`&` n'est pas permis dans un numéro de version Cargo).

---

## 1. Avant de commencer

| Ordre | Travail | État |
|---|---|---|
| 1 | Correctif ExoFS (§6) | Fait, dans `main` |
| 2 | PR 10 : démarrage vérifié | Faite, dans `main` |
| 3 | Lancer les tests dans la CI (§4, étape 0) | Fait : job `tests` de `audit.yml` |
| 4 | Pile réseau, écrite avec ses tests | Première version dans `main` : politique signée, TLS 1.3 (§7) |
| 5 | Base commune aux sessions : un seul contrôle pour tout | Fait : `scripts/verify_base.py`, voir [BASE-STABLE.md](BASE-STABLE.md) |

---

## 2. Point de départ, mesuré

Ce qui manque à chaque module, avec les priorités : [MANQUES-PAR-MODULE.md](MANQUES-PAR-MODULE.md).

Mesure du 23 décembre 2026 au commit `332ca5f`, **avant la fusion du correctif ExoFS** (qui a ajouté
environ 85 tests au système de fichiers). Sur les fichiers Rust suivis par git, hors code
importé (`libs/vendors`, `libs/wayland-rs`, `library`). Un test est une fonction `#[test]`. Un fichier
« sans test » n'en contient aucun lui-même : il peut être couvert en partie par un test placé ailleurs.

| Zone | Fichiers | Fonctions | Tests | Fichiers sans test |
|---|---:|---:|---:|---:|
| `kernel/fs` | 199 | 5 384 | 1 519 | 77 |
| `servers` | 253 | 3 175 | 140 | 228 |
| `kernel/memory` | 143 | 1 817 | 32 | 134 |
| `kernel/arch` | 83 | 1 061 | 8 | 79 |
| `kernel/ipc` | 56 | 955 | 17 | 50 |
| `kernel/syscall` | 77 | 867 | 60 | 67 |
| `libs` | 120 | 832 | 102 | 81 |
| `kernel/security` | 56 | 800 | 93 | 33 |
| `drivers` | 68 | 655 | 70 | 53 |
| `kernel/process` | 47 | 448 | 10 | 41 |
| `kernel/scheduler` | 44 | 438 | 12 | 40 |
| `kernel/exophoenix` | 17 | 353 | 25 | 11 |
| `exo-boot` | 35 | 205 | 0 | 35 |
| `kernel/drivers` | 11 | 177 | 4 | 11 |
| `loader` | 25 | 174 | 22 | 11 |
| `userspace` | 47 | 148 | 1 | 46 |
| `tools` | 2 | 60 | 5 | 0 |
| `kernel` (racine) | 5 | 25 | 0 | 5 |
| `tests` (suites séparées) | — | — | 76 | — |
| **Total** | **1 288** | **17 574** | **2 196** | **1 002** |

- **86 % des tests exécutés du noyau portent sur le système de fichiers** (1 592 sur 1 855 après la fusion ExoFS).
- **La CI ne lance aucun test.** Elle compile, audite et cherche des motifs dangereux.
- **La suite des serveurs `tests/ring1-unit` n'est lancée par aucune commande `make`**, ni par la CI.
- **Aucun fuzzing.** `proptest` est déclaré en dépendance, sans outil de fuzzing ni Miri ou Loom.

---

## 3. Ce que les dernières failles nous apprennent

Aucune n'a été trouvée par un test unitaire, alors qu'il y en avait déjà environ 1 700.

| Faille | Comment elle est apparue | Sorte de test qui l'aurait trouvée |
|---|---|---|
| SEC-01 : ExoFS écrivait dans la mémoire du noyau pour un programme | Relecture, puis attaque dans QEMU | Adverse, sur chaque appel système |
| SEC-02 : le noyau ignorait la lecture seule des pages | Bochs, en cherchant autre chose | Contrôle de l'état du processeur au démarrage |
| SEC-03 : `exo-boot` ne savait pas démarrer un noyau valide | Premier essai réel | Démarrage dans QEMU |
| SEC-04 : tables ACPI écrasées avant d'être lues | Comparaison de deux journaux | Démarrage, en comptant les cœurs |
| HW-06, HW-07 : plantage en x2APIC et avec CET | Émulation d'un autre processeur | Démarrage sur plusieurs modèles |
| HW-10 : partition GPT jamais trouvée | Premier disque réel | Unitaire, avec la vraie taille de bloc |
| Les 5 défauts ExoFS du §6 | Mesures et QEMU | Panne : coupure à chaque instant |

HW-10 avait pourtant ses tests : le disque simulé utilisait des blocs de 512 octets, le vrai pilote
4 096. **Un test doit reprendre les conditions réelles, sinon il rassure à tort.**

---

## 4. Étapes

### Étape 0 — Rendre les tests obligatoires

- Lancer dans la CI : noyau, serveurs (`ring1-unit`), `libs`, pilotes, chargeur, programmes utilisateur.
- Ajouter les démarrages QEMU courts : shell atteint, `make test-verified-boot`, cas clés du banc Phoenix.
- Publier à chaque PR le nombre de tests et la couverture par zone.

### Étape 1 — Attaquer les frontières

Ordre proposé, du plus exposé au moins exposé :

1. Appels système : **231 servis directement**, plus 20 par la couche POSIX.
2. Mémoire : pagination, copie sur écriture, `mmap`, partage entre processus.
3. Messages entre serveurs : 122 routes autorisées, et tous les couples qui doivent être refusés.
4. Démarrage : `exo-boot`, carte mémoire, ACPI, plusieurs modèles de processeur.
5. Réseau, avec la nouvelle pile.

### Étape 2 — Couvrir chaque module

Zones presque vides aujourd'hui : `arch`, `process`, `scheduler`, `memory`, `ipc`, `servers`, `exo-boot`.

*À développer :* une fiche par module (rôle réel, code mort, invariants, tests à écrire, failles connues).

### Étape 3 — Durée et vrai matériel

- Endurance de 24 heures, fuites de mémoire, de processus et de descripteurs.
- Liste `F10` de [`HARDWARE_COMPATIBILITY.md`](HARDWARE_COMPATIBILITY.md).

---

## 5. Sortes de tests

| Sorte | Ce qu'elle vérifie | Outil envisagé |
|---|---|---|
| Unitaire | Une fonction, ses limites et ses erreurs | `cargo test` |
| Adverse | Le refus : mauvaise adresse, taille énorme, droit manquant, appel concurrent | Programme d'attaque dans QEMU, à la manière du cas `uptr` |
| Aléatoire (fuzzing) | Les formats lus par le système : ELF, GPT, ExoFS, paquets, messages | `cargo-fuzz`, `proptest` |
| Concurrence | L'ordre des opérations entre cœurs | Loom, QEMU à plusieurs cœurs |
| Panne | Coupure, blocage, corruption, mémoire épuisée | Banc Phoenix, disque simulé |
| CVE | Une vraie faille d'un autre système, rejouée contre Exo-OS | Programme d'attaque dans QEMU |

### Attaques à appliquer à chaque appel système

1. Adresse du noyau, adresse non mappée, page en lecture seule, plage qui déborde.
2. Taille nulle, maximale, négative une fois convertie.
3. Droit absent, droit retiré pendant l'appel.
4. Descripteur ou PID d'un autre processus, déjà fermé ou réutilisé.
5. Même appel depuis deux threads à la fois.
6. Mémoire épuisée au milieu de l'appel.

Appliquées aux 251 appels, ces six familles donnent à elles seules environ **1 500 tests**.

### CVE à rejouer — liste de départ

Relire la source officielle de chaque CVE avant d'écrire son test.

| CVE | Principe | Partie d'Exo-OS visée |
|---|---|---|
| CVE-2016-5195 (Dirty COW) | Écrire dans une page en lecture seule par une course | Copie sur écriture, `memory/virtual/fault` |
| CVE-2022-0847 (Dirty Pipe) | Écrire dans le cache d'un fichier en lecture seule | Tubes, cache ExoFS |
| CVE-2017-5754 (Meltdown) | Lire la mémoire du noyau par exécution spéculative | KPTI ; demande un vrai processeur |
| CVE-2017-1000364 (Stack Clash) | Faire se toucher la pile et une autre zone | Croissance de la pile, `mmap` |
| CVE-2014-3153 (Towelroot) | Tromper la remise en file d'un futex | `memory/utils/futex` |
| CVE-2016-0728 | Faire déborder un compteur de références | Capacités, descripteurs, pages partagées |
| CVE-2022-0185 | Taille qui passe sous zéro, puis débordement du tas | Lecture des paramètres d'appels système |
| CVE-2021-4034 (PwnKit) | Lancer un programme avec une liste d'arguments vide | `execve`, pile initiale |
| CVE-2019-11477 (SACK Panic) | Faire planter le noyau par des paquets TCP | Pile réseau |

*À développer :* choix final, et résultat attendu pour chacune.

---

## 6. Correctifs ExoFS — faits

Fusionnés dans `main` le 23 décembre 2026 (24 défauts, commits `65195a56`, `979d1875`, `47faf7e9`). Le
détail et les preuves sont dans [`CORRECTIONS-EXOFS.md`](CORRECTIONS-EXOFS.md). Chaque défaut coché a au
moins un test dans `kernel/src/fs/exofs/tests/test_save.rs` (vu en échec avant la correction).

| Famille | Ce qui est corrigé |
|---|---|
| Coupure de courant | Un enregistrement passe en entier ou pas du tout : plus de dossier illisible ni de fichier mélangé |
| `mv`, `rm`, `ln` | Renommer un dossier garde son contenu ; `rm` rend vraiment la place |
| `sync`, `fsync` | Ne répondent « réussi » qu'une fois tout sur le disque |
| Concurrence | Deux programmes ne s'effacent plus leurs fichiers dans un même dossier |
| `mmap` partagé | Ce qu'un programme y modifie est enregistré |
| Natif / POSIX | Les deux couches voient les mêmes fichiers |
| Programme remplacé | Se lance tout de suite dans sa nouvelle version |

**Vérifié à part dans cette session**, sur l'image fusionnée (QEMU 8.2.2, disque VirtIO) :

- 60 coupures de courant au hasard (`blklogwrites`, deux jeux de points), reconstruction partielle du
  disque, redémarrage : 60 sur 60 saines. Le même banc sur `main` juste avant le correctif (`6b31d19`)
  casse 16 fois sur 24 (fichiers mélangés, déplacements perdus).
- Noms conservés après `mv` de dossier, après redémarrage ; place rendue par `rm` (l'ancien noyau répond
  `errno -5` au troisième gros fichier).
- Un `sync` lent, 12 Mo sur un disque bridé à 400 Ko/s, prend 32 s sans arrêter la machine (FS-32). L'essai
  avec 188 Mo est celui de l'autre session.

**Trouvés ensuite et corrigés :** un fichier de plus de 16 Mo ne se rouvrait pas (FS-33), copier un fichier de
12 Mo arrêtait la machine (FS-34), `rmdir` sur un gros fichier la figeait (FS-35).
*Leçon pour les tests :* les essais avec `/dev/zero` ne prouvaient rien, car une page vide n'est pas gardée en
mémoire. Un test de stockage écrit un contenu qui n'est ni vide ni répété, et le relit octet par octet.
Les tests sur PC n'ont pas non plus les limites de l'allocateur du noyau : il faut les y reproduire.

**Test instable à réparer avant de compter les tests :** `ipc::rpc::raw::tests::test_call_raw_roundtrip_stress`
échoue parfois quand le PC est chargé (3 fois sur 24 sur `1c61112`, avant ces corrections ; jamais sur 6 essais
seul). `recv_raw` abandonne après un nombre de tours de boucle, pas après une durée.

**Restent ouverts** (décision de l'humain) :

- **FS-31 · MINOR :** la mémoire des `mmap` partagés n'est jamais rendue.
- **FS-20 à FS-25 :** fonctions absentes (réparation `fsck`, chiffrement utilisable, sommes de contrôle
  du contenu, droits et dates persistants, instantanés sur disque, compression).

À reprendre aussi dans [`CORRECTIONS-REGISTRE.md`](CORRECTIONS-REGISTRE.md) : racine non signée (SEC-05),
racine introuvable sur NVMe ou SATA par `exo-boot` (HW-09), CET (HW-08), stockage et USB non confinés
par VT-d, Kernel B qui ne tourne pas (PHX-05).

---

## 7. Pile réseau

Dans `main` depuis le 23 décembre 2026 : `servers/network_server` (sur `smoltcp`), la politique signée
(`net_policy_server`) et TLS 1.3 client et serveur. `scripts/qemu/run_network_check.py` les vérifie ensemble,
y compris après une bascule ExoPhoenix et après la mort de chaque processus réseau.

*À développer :* IPv6, mTLS, barrière dans les pilotes. Exigences pour chaque ajout :

- chaque format de paquet lu a son test aléatoire ;
- aucune taille ni aucun compteur venu du réseau n'est utilisé sans contrôle ;
- un paquet ne peut faire planter que le serveur réseau, jamais le noyau, et `init` le relance ;
- une limite de mémoire et de connexions par source.

---

## 8. Combien de tests ?

L'ordre de grandeur visé est **8 000**. C'est une conséquence, pas le but : 1 519 tests sur le système
de fichiers n'ont pas empêché les cinq défauts du §6.

Règles pour qu'un test compte :

1. Il échoue si on retire la protection qu'il vérifie (à constater une fois à l'écriture).
2. Il vérifie un résultat, pas seulement l'absence de plantage.
3. Il reprend les conditions réelles : tailles de bloc, nombre de cœurs, droits.
4. Il ne copie pas un test voisin en changeant une valeur sans intérêt.

*À développer :* objectif par zone, après les fiches de module.

---

## 9. Quand l'alpha est-elle prête ?

« Zéro faille » ne se prouve pas. Critères vérifiables proposés :

- [ ] Tous les tests tournent dans la CI et bloquent la fusion.
- [ ] Chaque appel système a subi les six familles d'attaques du §5.
- [ ] Chaque format lu a tourné en fuzzing pendant une durée fixée, sans plantage restant.
- [ ] Chaque CVE retenue a son test, avec le résultat attendu.
- [ ] Aucune faille `CRITICAL` connue n'est ouverte.
- [ ] Toute faille trouvée est devenue un test permanent.
- [ ] Aucun fichier de `memory`, `syscall`, `ipc` et `security` n'est sans test, sauf raison écrite.
- [ ] 24 heures sans fuite ni arrêt.
- [ ] Un essai complet sur une vraie machine, journal à l'appui.

---

## 10. Questions à trancher

1. L'essai sur vrai matériel est-il exigé pour l'alpha, ou pour la version suivante ?
2. Quel profil d'usage vise l'alpha : démonstration dans QEMU, ou installation sur un PC ?
3. Le code mort trouvé dans les modules est-il supprimé ou terminé ?
4. Quelle durée de fuzzing est acceptable dans la CI, et quelle durée la nuit ?
