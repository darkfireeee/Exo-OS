# ExoFS : ce qui reste à corriger

- **Code de référence :** `main` à `07bce8ca` (23 décembre 2026).
- **Usage :** cocher une ligne quand elle est corrigée, avec le commit en face. Même principe que
  [CORRECTIONS-REGISTRE.md](CORRECTIONS-REGISTRE.md).
- **Tests :** chaque ligne cochée a au moins un test dans `kernel/src/fs/exofs/tests/test_save.rs` ou dans le fichier corrigé,
  vu en échec avant la correction, sauf FS-27 (`mmap`, corrigé après lecture : les tests sur PC n'ont pas de mémoire physique).

**Niveau de preuve :** `QEMU` = vu sur un vrai démarrage. `Mesuré` = reproduit par un test avec les vrais appels du noyau
et un disque simulé. `Lu` = lu dans le code, non exécuté.
**Gravité :** celle d'`AGENTS.md` §5 (CRITICAL, MAJOR, MINOR).

---

## 1. Pertes et corruptions de données

### Sans aucune coupure

- [x] **FS-01 · CRITICAL · Mesuré — Recréer un fichier après `mv` écrase le fichier déplacé.**
  `mv a b`, puis créer `a` : `b` prend le contenu du nouveau `a`. L'identifiant d'un fichier vient de son chemin de création,
  et `allocate_fresh_file_blob` le redonne sans regarder s'il sert encore sous un autre nom.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-12 · CRITICAL · Mesuré — Renommer un dossier fait disparaître son contenu.**
  `mv x y` : `y` existe, mais tout ce qu'il contenait est introuvable. Le contenu d'un dossier est cherché par le hachage de son
  chemin, qui vient de changer. Recréer `x` ensuite efface l'ancienne liste pour de bon.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-02 · CRITICAL · Mesuré — Ce qui change pendant un enregistrement est oublié.**
  Un fichier modifié pendant son écriture sur le disque est marqué « à jour » (`mark_clean`) : l'ancienne version revient au
  redémarrage. Un fichier créé pendant l'écriture de son dossier disparaît de la liste.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-03 · CRITICAL · Mesuré — Supprimer un lien efface les modifications visibles sous l'autre nom.**
  `ln a l`, modifier `a`, `rm a` : `l` retrouve l'ancien contenu. `fs_unlink` vide le cache sans compter les autres noms.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-04 · CRITICAL · Mesuré — `sync` répond « réussi » sans avoir enregistré.**
  Si un enregistrement est déjà en cours, `sync` et `fsync` rendent 0 tout de suite. Une coupure juste après perd le fichier.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-05 · MAJOR · Mesuré — Un fichier trop gros pour le disque bloque tous les autres.**
  L'enregistrement s'arrête à la première erreur : 20 petits fichiers modifiés en même temps, 0 retrouvé au redémarrage.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-06 · MAJOR · Mesuré — `rm` ne libère jamais la place.**
  Les blocs et l'entrée de catalogue restent pris, même après le ramasse-miettes et un redémarrage.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-07 · MAJOR · Mesuré — Les tubes et sockets ouverts sont écrits sur le disque.**
  10 tubes ouverts pendant un enregistrement : 10 entrées de catalogue prises pour toujours, sur 8 190 au maximum.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-08 · MAJOR · Mesuré — Un enregistrement de plus de 500 fichiers se termine en erreur** (`EpochFull`).
  Les données sont écrites, mais l'époque n'avance pas ; au-delà de 1 024, des noms apparaissent sans leur fichier.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-13 · MAJOR · Mesuré — Un programme déplacé ou recréé ne se lance plus.**
  `resolve_blob_id` cherchait le programme par le hachage de son chemin, pas par les dossiers.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-15 · CRITICAL · Mesuré — L'ouverture native d'un fichier vide son dossier.**
  Si la liste du dossier n'est pas dans le cache, `OBJECT_OPEN` et `OBJECT_CREATE` en écrivent une neuve : seul le nouveau nom
  reste. Aucun programme de l'image n'utilise ces appels aujourd'hui.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-17 · CRITICAL · Mesuré — Un disque rempli par les fichiers ne peut plus enregistrer ses dossiers.**
  Plus un bloc libre : la liste des noms ne peut plus être écrite, et une coupure laisse un nom sans contenu.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-18 · CRITICAL · Mesuré — Deux programmes qui modifient le même dossier perdent des noms.**
  Créer, renommer ou supprimer lit la liste, la modifie, puis la réécrit, sans verrou : le dernier efface le travail de l'autre.
  Deux `mkdir` du même dossier vident celui qui vient d'être rempli.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-19 · CRITICAL · Mesuré — Une écriture faite pendant qu'un autre programme charge le fichier est perdue.**
  La copie lue sur le disque remplace dans le cache le contenu plus récent. Même chose pour un nom ajouté à un dossier en
  cours de chargement. Possible même avec un seul processeur : la lecture du disque laisse la main aux autres programmes.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-27 · MAJOR · Lu — `mmap` partagé d'un fichier sorti du cache montre des zéros**, qui sont ensuite écrits dans le
  fichier. Une erreur de lecture avait le même effet.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-28 · MAJOR · Mesuré — Le cache répond « plus de place » alors qu'il peut en faire.**
  Il n'examine que les 4 contenus les plus anciens ; si ces 4 ne sont pas encore enregistrés, l'écriture ou la lecture
  échoue. Il s'arrête aussi après 256 contenus libérés.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-29 · CRITICAL · Mesuré — Le ramasse-miettes peut effacer un vrai fichier.**
  Toutes les 5 s, il supprime du disque tout contenu qui commence par les octets `42 4D 4F 54` s'il ne trouve pas son nom dans
  les dossiers **du cache**. Rien dans le noyau n'écrit cette marque : il ne pouvait effacer que des fichiers d'utilisateur
  (une image BMP d'une certaine taille, par exemple). Il relisait aussi tout le cache, ce qui faussait le choix des contenus à libérer.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-14 · MAJOR · Mesuré — `mmap` partagé : les modifications n'étaient pas enregistrées.**
  Elles ne passaient dans le fichier que s'il était relu ; `msync` répondait 0 sans rien enregistrer, et raccourcir le fichier
  après coup pouvait faire revenir l'ancien contenu.
  Corrigé : `fix(fs)` du 23 décembre 2026.
- [x] **FS-16 · MAJOR · Mesuré — Les appels natifs et POSIX ne voyaient pas les mêmes fichiers.**
  Un fichier créé par `OBJECT_CREATE` était pris pour un dossier par l'autre couche, un fichier déplacé restait ouvert sous son
  ancien nom, et `OBJECT_DELETE` laissait un nom sans contenu. Les appels natifs contournaient aussi (lu) la protection des dossiers
  du système.
  Corrigé : `fix(fs)` du 23 décembre 2026.
- [x] **FS-26 · MINOR · Mesuré — Un programme réécrit gardait son ancienne version** jusqu'au redémarrage, et un programme tout
  juste écrit ne se lançait qu'après l'enregistrement suivant. Le fichier d'un programme déjà lancé ne change plus : son nom
  reçoit un nouveau contenu, et l'ancien reste sur le disque pour les processus en cours. S'il a plusieurs noms (`ln`),
  l'écriture est refusée (`ETXTBSY`).
  Corrigé : `fix(fs)` du 23 décembre 2026.
- [x] **FS-30 · MINOR · Mesuré — Un fichier supprimé pendant qu'il est ouvert gardait ses blocs pour toujours** si le système
  s'arrêtait avant sa fermeture. Les suppressions en attente sont maintenant notées sur le disque et reprises au démarrage.
  Corrigé : `fix(fs)` du 23 décembre 2026.
- [ ] **FS-31 · MINOR · Lu — Les pages d'un `mmap` partagé ne sont jamais rendues à la mémoire** (`SHARED_BLOB_FRAMES`), même
  quand plus aucun programme ne les utilise. Aucune donnée n'est en jeu. Il faut que la mémoire virtuelle compte les
  utilisateurs de chaque page.

### Après une coupure

- [x] **FS-09 · CRITICAL · QEMU — Un dossier entier devient illisible.**
  Sa liste est réécrite sur place avant le catalogue, qui garde l'ancienne taille : 584 points de coupure sur 1 272.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-10 · CRITICAL · Mesuré — Un fichier réécrit mélange ancien et nouveau contenu** (9 points de coupure sur 22).
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-11 · CRITICAL · Mesuré — Un déplacement perd le fichier.**
  Entre deux dossiers : dans aucun des deux (4 sur 180). En remplaçant un fichier existant (`mv conf.tmp conf`) : `conf`
  absent (2 sur 14).
  Corrigé : `fix(exofs)` du 23 décembre 2026.

---

## 2. Fonctions absentes ou inutilisables

Rien n'est perdu à cause d'elles, mais elles manquent. Chacune demande une décision avant d'être écrite.

- [ ] **FS-20 · Lu — Aucun outil de réparation (`fsck`).** Un dossier déjà abîmé, ou la place perdue par FS-06 et FS-07 sur un
  disque existant, le reste. Une coupure au moment exact où un fichier est créé peut aussi laisser un contenu vide sans nom.
- [ ] **FS-21 · Lu — Aucune somme de contrôle sur le contenu des fichiers.** Demande un changement du format du disque.
- [ ] **FS-22 · Lu — Chiffrement inutilisable.** Rien ne déverrouille un volume (`unlock_encrypted_volume` sans appelant), et la
  même suite chiffrante sert pour deux versions d'un même fichier. **À corriger avant toute activation.**
- [ ] **FS-23 · Lu — Instantanés et relations entre objets en mémoire seulement**, perdus au redémarrage.
- [ ] **FS-24 · Lu — Droits et dates des fichiers en mémoire seulement** (`FILE_MODE_TABLE`), perdus au redémarrage.
- [ ] **FS-25 · Lu — Compression, déduplication et arbres d'extents non branchés.**

## 3. Limites de conception

- Chaque fichier occupe un seul espace continu et est réécrit en entier, même pour un octet.
- Un disque contient environ 8 190 entrées au plus, fichiers, dossiers et données internes compris.
- Les fichiers passent par un cache de 256 Mio. Écrire plus que cela entre deux enregistrements (5 s) échoue avec `NoSpace`.
- Réécrire un fichier demande la place des deux versions pendant l'enregistrement.
