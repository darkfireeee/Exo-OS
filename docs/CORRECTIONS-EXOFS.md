# ExoFS : ce qui reste à corriger

- **Code de référence :** `main` à `07bce8ca` (23 décembre 2026), avant ces corrections.
- **Usage :** cocher une ligne quand elle est corrigée, avec le commit en face. Même principe que
  [CORRECTIONS-REGISTRE.md](CORRECTIONS-REGISTRE.md).
- **Tests :** chaque ligne cochée a au moins un test dans `kernel/src/fs/exofs/tests/test_save.rs` ou dans le fichier corrigé,
  vu en échec avant la correction (FS-29 et FS-30 : en la retirant). Exception : FS-27 (`mmap`), corrigé après lecture, car les
  tests sur PC n'ont pas de mémoire physique.
- **Vérifié le 23 décembre 2026 sur `979d1875` :** `make test-exofs` 1 584 tests, `make test` 1 825, plus de 80 000 coupures
  simulées au hasard, 52 erreurs volontaires détectées sur 53, 11 démarrages QEMU jusqu'à `#6` (image neuve et ancien format),
  dont 3 après un arrêt brutal pendant des écritures : aucun dossier illisible, aucun fichier déjà enregistré perdu.

**Niveau de preuve :** `QEMU` = vu sur un vrai démarrage. `Mesuré` = reproduit par un test avec les vrais appels du noyau
et un disque simulé. `Lu` = lu dans le code, non exécuté.
**Gravité :** celle d'`AGENTS.md` §5 (CRITICAL, MAJOR, MINOR).

---

## 1. Pertes et corruptions de données

### Sans aucune coupure

- [x] **FS-01 · CRITICAL · Mesuré — Recréer un fichier après `mv` écrase le fichier déplacé.**
  `mv a b`, puis créer `a` : `b` prend le contenu du nouveau `a`. L'identifiant d'un fichier vient de son chemin de création,
  et `allocate_fresh_file_blob` le redonne sans regarder s'il sert encore sous un autre nom.
  Corrigé : `65195a56`.
- [x] **FS-12 · CRITICAL · Mesuré — Renommer un dossier fait disparaître son contenu.**
  `mv x y` : `y` existe, mais tout ce qu'il contenait est introuvable. Le contenu d'un dossier est cherché par le hachage de son
  chemin, qui vient de changer. Recréer `x` ensuite efface l'ancienne liste pour de bon.
  Corrigé : `65195a56`.
- [x] **FS-02 · CRITICAL · Mesuré — Ce qui change pendant un enregistrement est oublié.**
  Un fichier modifié pendant son écriture sur le disque est marqué « à jour » (`mark_clean`) : l'ancienne version revient au
  redémarrage. Un fichier créé pendant l'écriture de son dossier disparaît de la liste.
  Corrigé : `65195a56`.
- [x] **FS-03 · CRITICAL · Mesuré — Supprimer un lien efface les modifications visibles sous l'autre nom.**
  `ln a l`, modifier `a`, `rm a` : `l` retrouve l'ancien contenu. `fs_unlink` vide le cache sans compter les autres noms.
  Corrigé : `65195a56`.
- [x] **FS-04 · CRITICAL · Mesuré — `sync` répond « réussi » sans avoir enregistré.**
  Si un enregistrement est déjà en cours, `sync` et `fsync` rendent 0 tout de suite. Une coupure juste après perd le fichier.
  Corrigé : `65195a56`.
- [x] **FS-05 · MAJOR · Mesuré — Un fichier trop gros pour le disque bloque tous les autres.**
  L'enregistrement s'arrête à la première erreur : 20 petits fichiers modifiés en même temps, 0 retrouvé au redémarrage.
  Corrigé : `65195a56`.
- [x] **FS-06 · MAJOR · Mesuré — `rm` ne libère jamais la place.**
  Les blocs et l'entrée de catalogue restent pris, même après le ramasse-miettes et un redémarrage.
  Corrigé : `65195a56`.
- [x] **FS-07 · MAJOR · Mesuré — Les tubes et sockets ouverts sont écrits sur le disque.**
  10 tubes ouverts pendant un enregistrement : 10 entrées de catalogue prises pour toujours, sur 8 190 au maximum.
  Corrigé : `65195a56`.
- [x] **FS-08 · MAJOR · Mesuré — Un enregistrement de plus de 500 fichiers se termine en erreur** (`EpochFull`).
  Les données sont écrites, mais l'époque n'avance pas ; au-delà de 1 024, des noms apparaissent sans leur fichier.
  Corrigé : `65195a56`.
- [x] **FS-13 · MAJOR · Mesuré — Un programme déplacé ou recréé ne se lance plus.**
  `resolve_blob_id` cherchait le programme par le hachage de son chemin, pas par les dossiers.
  Corrigé : `65195a56`.
- [x] **FS-15 · CRITICAL · Mesuré — L'ouverture native d'un fichier vide son dossier.**
  Si la liste du dossier n'est pas dans le cache, `OBJECT_OPEN` et `OBJECT_CREATE` en écrivent une neuve : seul le nouveau nom
  reste. Aucun programme de l'image n'utilise ces appels aujourd'hui.
  Corrigé : `65195a56`.
- [x] **FS-17 · CRITICAL · Mesuré — Un disque rempli par les fichiers ne peut plus enregistrer ses dossiers.**
  Plus un bloc libre : la liste des noms ne peut plus être écrite, et une coupure laisse un nom sans contenu.
  Corrigé : `65195a56`.
- [x] **FS-18 · CRITICAL · Mesuré — Deux programmes qui modifient le même dossier perdent des noms.**
  Créer, renommer ou supprimer lit la liste, la modifie, puis la réécrit, sans verrou : le dernier efface le travail de l'autre.
  Deux `mkdir` du même dossier vident celui qui vient d'être rempli.
  Corrigé : `65195a56`.
- [x] **FS-19 · CRITICAL · Mesuré — Une écriture faite pendant qu'un autre programme charge le fichier est perdue.**
  La copie lue sur le disque remplace dans le cache le contenu plus récent. Même chose pour un nom ajouté à un dossier en
  cours de chargement. Possible même avec un seul processeur : la lecture du disque laisse la main aux autres programmes.
  Corrigé : `65195a56`.
- [x] **FS-27 · MAJOR · Lu — `mmap` partagé d'un fichier sorti du cache montre des zéros**, qui sont ensuite écrits dans le
  fichier. Une erreur de lecture avait le même effet.
  Corrigé : `65195a56`.
- [x] **FS-28 · MAJOR · Mesuré — Le cache répond « plus de place » alors qu'il peut en faire.**
  Il n'examine que les 4 contenus les plus anciens ; si ces 4 ne sont pas encore enregistrés, l'écriture ou la lecture
  échoue. Il s'arrête aussi après 256 contenus libérés.
  Corrigé : `65195a56`.
- [x] **FS-29 · CRITICAL · Mesuré — Le ramasse-miettes peut effacer un vrai fichier.**
  Toutes les 5 s, il supprime du disque tout contenu qui commence par les octets `42 4D 4F 54` s'il ne trouve pas son nom dans
  les dossiers **du cache**. Rien dans le noyau n'écrit cette marque : il ne pouvait effacer que des fichiers d'utilisateur
  (une image BMP d'une certaine taille, par exemple). Il relisait aussi tout le cache, ce qui faussait le choix des contenus à libérer.
  Corrigé : `65195a56`.
- [x] **FS-14 · MAJOR · Mesuré — `mmap` partagé : les modifications n'étaient pas enregistrées.**
  Elles ne passaient dans le fichier que s'il était relu ; `msync` répondait 0 sans rien enregistrer, et raccourcir le fichier
  après coup pouvait faire revenir l'ancien contenu.
  Corrigé : `979d1875`.
- [x] **FS-16 · MAJOR · Mesuré — Les appels natifs et POSIX ne voyaient pas les mêmes fichiers.**
  Un fichier créé par `OBJECT_CREATE` était pris pour un dossier par l'autre couche, un fichier déplacé restait ouvert sous son
  ancien nom, et `OBJECT_DELETE` laissait un nom sans contenu. Les appels natifs contournaient aussi (lu) la protection des dossiers
  du système.
  Corrigé : `979d1875`.
- [x] **FS-26 · MINOR · Mesuré — Un programme réécrit gardait son ancienne version** jusqu'au redémarrage, et un programme tout
  juste écrit ne se lançait qu'après l'enregistrement suivant. Le fichier d'un programme déjà lancé ne change plus : son nom
  reçoit un nouveau contenu, et l'ancien reste sur le disque pour les processus en cours. S'il a plusieurs noms (`ln`),
  l'écriture est refusée (`ETXTBSY`).
  Corrigé : `979d1875`.
- [x] **FS-30 · MINOR · Mesuré — Un fichier supprimé pendant qu'il est ouvert gardait ses blocs pour toujours** si le système
  s'arrêtait avant sa fermeture. Les suppressions en attente sont maintenant notées sur le disque et reprises au démarrage.
  Corrigé : `979d1875`.
- [x] **FS-32 · CRITICAL · QEMU — Un gros `sync` arrête la machine** (2 cœurs ou plus).
  Un appel système tourne sans interruptions : pendant l'écriture de 188 Mo, l'horloge se fige, et la surveillance des blocages
  d'ExoPhoenix (`stall_watch`) arrête tout après 10 s, 3 essais sur 3. Le transfert laisse maintenant passer les interruptions
  20 fois par seconde. Autre défaut vu au même moment : `sync` répondait une erreur après 60 s d'attente d'un enregistrement
  lent ; il n'abandonne plus que si rien n'avance. Les autres programmes attendent toujours la fin d'un gros `sync`.
  Corrigé : `fix(exofs)` du 23 décembre 2026, sur la réunion avec GitHub.
- [x] **FS-33 · MAJOR · QEMU — Un fichier de plus de 16 Mo environ ne se rouvre pas après un redémarrage** (`errno -12`).
  Il est bien enregistré, mais le noyau le chargeait dans une seule allocation, et la plus grande possible fait 16 Mo
  (`BUDDY_MAX_ORDER`). Vu avec 45 Mo et 188 Mo. Il est maintenant chargé page par page, et `read`, `pread` et `mmap` le
  copient par morceaux. Cela ne suffisait pas : voir FS-34.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-34 · CRITICAL · QEMU — Copier un fichier de 12 Mo arrête la machine** (`ALLOC ERROR size=4096`).
  Le registre des grandes allocations du noyau a 4 096 places pour tout le système, et chaque page du cache de fichiers en
  prenait une (et 8 Ko de mémoire pour 4) : pas plus de 16 Mo de contenu en mémoire, tous fichiers réunis, au lieu des
  256 Mo prévus. Une page vide n'est pas gardée : les essais avec `/dev/zero` ne pouvaient pas le voir. Une allocation d'une
  page prend maintenant directement une page physique. Le cache est aussi limité au quart de la mémoire, et une lecture ou une
  écriture de fichier qui ne trouve plus de page répond une erreur, sans rien changer au fichier.
  Corrigé : `fix(memory)` du 23 décembre 2026.
- [x] **FS-35 · CRITICAL · QEMU — `rmdir` sur un gros fichier fige la machine**, sans aucun droit particulier. Pour savoir si
  c'était un dossier, le noyau essayait de le lire d'un bloc ; l'échec passait pour un fichier absent du cache, et il
  recommençait sans fin, interruptions coupées. Même chemin pour `cat gros/x` ou `mkdir gros/x`. Seul l'en-tête est lu
  maintenant (réponse : `ENOTDIR`), et un manque de mémoire n'est plus pris pour une absence.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [x] **FS-37 · MAJOR · Bochs — `/tmp` n'existait pas tant que le bureau ne l'avait pas créé.** L'outil qui fabrique le disque
  (`tools/exofs_mkroot`) oubliait les dossiers vides. *Corrigé :* ils y sont.
- [x] **FS-36 · MAJOR · Lu — Un `mmap` privé donnait des zéros à la place du fichier** quand sa lecture échouait, par exemple
  au-delà de 16 Mo d'un coup. L'appel échoue maintenant.
  Corrigé : `fix(exofs)` du 23 décembre 2026.
- [ ] **FS-31 · MINOR · Lu — Les pages d'un `mmap` partagé ne sont jamais rendues à la mémoire** (`SHARED_BLOB_FRAMES`), même
  quand plus aucun programme ne les utilise. Aucune donnée n'est en jeu. Il faut que la mémoire virtuelle compte les
  utilisateurs de chaque page.

### Après une coupure

- [x] **FS-09 · CRITICAL · QEMU — Un dossier entier devient illisible.**
  Sa liste est réécrite sur place avant le catalogue, qui garde l'ancienne taille : 584 points de coupure sur 1 272.
  Corrigé : `65195a56`.
- [x] **FS-10 · CRITICAL · Mesuré — Un fichier réécrit mélange ancien et nouveau contenu** (9 points de coupure sur 22).
  Corrigé : `65195a56`.
- [x] **FS-11 · CRITICAL · Mesuré — Un déplacement perd le fichier.**
  Entre deux dossiers : dans aucun des deux (4 sur 180). En remplaçant un fichier existant (`mv conf.tmp conf`) : `conf`
  absent (2 sur 14).
  Corrigé : `65195a56`.

---

## 2. Fonctions absentes ou inutilisables

Rien n'est perdu à cause d'elles, mais elles manquent. Chacune demande une décision avant d'être écrite.

- [x] **FS-20 · Lu — Aucun outil de réparation (`fsck`).** Un dossier abîmé le restait, et avec les deux copies du catalogue abîmées le
  système refusait le disque.
  *Corrigé :* au démarrage, les contenus sont retrouvés un par un, chacun prouvé par sa propre somme de contrôle. `exo disk check` nomme ce
  qui est abîmé ; `exo disk repair` réécrit les dossiers avec les noms lisibles et range dans `/lost+found` ce qui a perdu le sien. *Limites :*
  un fichier abîmé ne peut pas être réparé, il est nommé ; si le catalogue **et** un dossier sont abîmés, les fichiers de ce dossier vont dans
  `/lost+found`. Essayé dans QEMU sur VirtIO, NVMe et SATA (`run_storage_check.py --only damaged`).
- [x] **FS-38 · MAJOR · Vu — Un nom dont le contenu avait disparu s'ouvrait comme un fichier vide.** Un programme pouvait alors le croire neuf.
  *Corrigé :* c'est une erreur d'entrée-sortie.
- [x] **FS-39 · CRITICAL · Vu — Si la liste des droits était abîmée, les fichiers privés devenaient lisibles par tous.**
  *Corrigé :* ce qui reste lisible de la liste ne vaut que pour les propriétaires, et les fichiers dont les droits sont perdus reviennent à
  `root`. *Limite :* un fichier privé créé dans `/etc`, `/bin` ou un autre dossier du système reste lisible dans ce cas.
- [x] **FS-40 · CRITICAL · Vu — Sur un disque plein, une copie « réussie » disparaissait à l'extinction.** L'écriture allait en mémoire sans demander s'il restait de la place ; seul `sync` disait non. Au redémarrage, le fichier était vide.
  *Corrigé :* l'écriture est refusée tout de suite (`blob_load.rs::with_room`), après avoir récupéré la place des fichiers effacés. `statfs` donne la vraie place. Banc : disque de 64 Mio rempli trois fois, tout ce qui a été accepté est intact après un redémarrage. *Limite :* un fichier est réécrit en entier à chaque enregistrement ; il lui faut donc sa taille en place libre.
- [x] **FS-41 · MAJOR · Lu — Après 1 024 dossiers visités, le noyau oubliait le chemin des suivants.** `openat` depuis un dossier échouait et `fchdir` menait à `/`.
  *Corrigé :* seuls les dossiers que plus personne n'a ouverts sont oubliés (`fs_bridge/cwd.rs`).
- [x] **FS-42 · MAJOR · Exécuté — Sur un disque presque plein et morcelé, un fichier accepté pouvait être perdu.** Un fichier est d'un seul tenant sur le disque ; le noyau comptait les blocs libres sans regarder s'ils se suivaient. Le programme n'était pas prévenu, seul `sync` le disait. Trouvé par la CI, sur un disque IDE.
  *Corrigé :* avant d'accepter une écriture, le noyau place tout ce qui attend d'être enregistré, du plus grand au plus petit, comme il le fera (`could_save`). Tests : un disque troué, et 12 disques usés au hasard ; les deux échouent sur l'ancien code.
  *Limite :* un fichier plus grand que le plus grand trou est refusé, même s'il reste assez de place en tout. Rien ne rassemble les morceaux libres.
- [x] **FS-21 · Lu — Aucune somme de contrôle sur le contenu des fichiers.**
  *Corrigé :* CRC32C de chaque fichier, dans un champ libre du catalogue ; un fichier abîmé donne une erreur au lieu d'un faux contenu. Les disques d'avant restent lisibles, sans contrôle tant que le fichier n'est pas réécrit. Ne protège pas d'une modification voulue : voir SEC-05.
- [x] **FS-22 · Exécuté — Chiffrement inutilisable.** Rien ne déverrouillait un volume, et la même suite chiffrante servait pour deux versions d'un même fichier.
  *Corrigé :* l'ancien chiffrement, fichier par fichier, est retiré. Le disque entier est chiffré sous ExoFS (`exofs_hal/encrypted_disk.rs`, `libs/exo-fscrypt`), bloc par bloc avec sa place : noms, tailles et blocs libres compris. `exo-boot` demande le mot de passe, le noyau ne le voit jamais. Sans la clé, le disque n'est pas touché. Attaques : mauvais mot de passe, abandon, un bit changé, indicateur effacé (`run_verified_boot.py`, cas `enc*`).
  *Limite :* une copie plus ancienne du disque, ou d'un bloc à sa place, est acceptée.
- [ ] **FS-23 · Lu — Instantanés et relations entre objets en mémoire seulement**, perdus au redémarrage.
- [x] **FS-24 · Exécuté — Droits et dates des fichiers en mémoire seulement**, perdus au redémarrage. Aucune date à l'écriture, le numéro du processus à la place du propriétaire, et un fichier `0600` lisible par un autre utilisateur.
  *Corrigé :* `exofs/syscall/attributes.rs`, une liste enregistrée dans le même commit que les fichiers. Coupure simulée à chaque écriture : jamais le contenu d'une version avec les droits d'une autre. Attaque VAR-28.
- [x] **FS-25 · Lu — Compression, déduplication et arbres d'extents non branchés.** *Corrigé :* ce code, que rien n'appelait, est retiré.

## 3. Limites de conception

- Chaque fichier occupe un seul espace continu et est réécrit en entier, même pour un octet.
- Un disque contient environ 8 190 entrées au plus, fichiers, dossiers et données internes compris.
- Les fichiers passent par un cache de 256 Mio. Écrire plus que cela entre deux enregistrements (5 s) échoue avec `NoSpace`.
- Réécrire un fichier demande la place des deux versions pendant l'enregistrement.
