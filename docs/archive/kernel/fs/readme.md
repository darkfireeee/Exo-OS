# ExoFS : le système de fichiers d'Exo-OS

> **État décrit :** `main` à `1b92427e` (22 décembre 2026), d'après la lecture du code.
> **Référence détaillée (format disque, étapes, appels système) :** [`docs-en/kernel/exofs.md`](../../../docs-en/kernel/exofs.md).
> Cette page remplace le rapport du 22 mars 2026, qui présentait comme actives des fonctions absentes ou non branchées. L'ancien texte reste dans l'historique git.

---

## 1. Où en est ExoFS

| Domaine | État |
|---|---|
| Fichiers, dossiers, liens, droits, appels POSIX | **En service** |
| Montage : image brute, partition GPT, ramdisk, disques de moins de 512 Mo | **En service** |
| Reprise du numéro d'époque au démarrage | **En service** |
| Refus de monter un disque au catalogue illisible | **En service** |
| Remise à zéro des zones réservées, protégée des coupures | **En service** |
| Écriture du catalogue protégée des coupures | **En service** : deux copies alternées (v2), somme BLAKE3, compteur de génération |
| Détection de données abîmées dans les fichiers | **Manque** |
| Chiffrement du disque | **Inutilisable** : rien ne déverrouille un volume chiffré |
| Instantanés et relations entre objets | **En mémoire vive seulement** : perdus au redémarrage |
| Compression, déduplication, arbres d'extents | **Non branchés** : code présent, jamais appelé |
| Outil de réparation (`fsck`) | **Aucun** : les anciens modules ont été supprimés |

---

## 2. Comment un fichier arrive sur le disque

```text
Programme (Ring 3)
   │  appels POSIX                      appels natifs ExoFS 500 à 520
   ▼                                              ▼
kernel/src/syscall/fs_bridge/        kernel/src/fs/exofs/syscall/
   └──────────────┬───────────────────────────────┘
                  ▼
        BLOB_CACHE : fichiers entiers en mémoire vive (256 Mio au plus)
                  │  toutes les 5 s, ou sur fsync, sync et arrêt propre
                  ▼
        epoch_commit.rs : données → vidage → catalogue (copie inactive) → journal → époque
                  ▼
        object_store.rs : place de chaque fichier sur le disque (catalogue v2, libération différée)
                  ▼
        exofs_hal/ : VirtIO-Blk, sinon ramdisk, sinon ATA PIO
```

- **Lecture :** le fichier entier est chargé en mémoire, puis servi depuis le cache.
- **Écriture :** le fichier entier est réécrit, même pour un octet modifié. S'il tient toujours dans sa place, il est réécrit **au même endroit** (les écritures sur place en cours empêchent la réutilisation concurrente de leurs blocs) ; sinon, il est écrit dans de nouveaux blocs avant publication et avant écriture du catalogue, et son ancienne place n'est réutilisée qu'une fois qu'un catalogue qui ne la désigne plus est durable sur le disque.
- **Cache plein :** une donnée pas encore écrite n'est jamais jetée. L'appel échoue avec `NoSpace`.
- **Dossiers :** créer, renommer ou supprimer un élément réécrit toute la liste des noms.

---

## 3. Organisation du disque

| Position | Contenu |
|---|---|
| `0` | Superbloc principal |
| `4 Kio` et `8 Kio` | Slots d'époque A et B |
| `12 Kio` | Copie du superbloc |
| Bloc `64` | **Catalogue copie A** : `128` blocs (`64..192`) sur un disque ordinaire, `64` blocs (`64..128`) sur petit volume (`heap_end_lba <= 769`) |
| Bloc `192` | **Catalogue copie B** : `128` blocs (`192..320`) sur un disque ordinaire, `64` blocs (`128..192`) sur petit volume |
| Bloc `2048` | Début des données sur un disque ordinaire |
| Fin − `8 Kio` | Slot d'époque C |
| Fin − `4 Kio` | Dernière copie du superbloc |

- Le superbloc (512 octets), les slots d'époque (104 octets) et le catalogue v2 (en-tête 72 octets, deux copies alternées avec génération) ont une somme de contrôle BLAKE3. **Le catalogue a une somme BLAKE3. Les fichiers n'en ont pas.**
- Avec des blocs de 4 Kio, une copie du catalogue contient au plus **8 190 entrées** sur un disque ordinaire (`4 094` sur petit volume), dossiers, plages libres et données internes compris. Les anciens disques en version 1 se montent et sont convertis à la première écriture du catalogue.
- Chaque fichier occupe un seul espace continu.

---

## 4. Démarrage

`exofs_init()` écrit des repères sur le port `0xE9`. **Seul `#6` prouve que le montage est allé au bout** : des fichiers lisibles ne suffisent pas.

| Repère | Étape |
|---|---|
| `#0`, `#1` | Début, puis recherche du disque VirtIO |
| `#M`/`#m`, `#I`/`#i` | Ramdisk essayé/trouvé, ATA essayé/trouvé |
| `#g`, `#2` | Partition repérée, puis vidage du cache disque branché |
| `#R` | **Reprise dégradée du catalogue** : une copie v2 était incomplète, montage sur l'autre copie valide |
| `#C` | **Montage refusé** : catalogue illisible (aucune copie valide, erreur de lecture, version inconnue ou entrée sur une zone de catalogue) |
| `#3`, `#4` | Reprise terminée, puis couche POSIX prête |
| `#5`, `#6` | Étapes de lancement du ramasse-miettes, puis de l'écriture en arrière-plan |

La reprise restaure un **numéro d'époque**. Elle ne rejoue pas de journal et ne ramène pas les fichiers à une version antérieure.

---

## 5. En cas de coupure de courant

| Moment de la coupure | Conséquence |
|---|---|
| Pendant l'écriture d'un slot d'époque | Sans danger : un autre slot est utilisé |
| Pendant la remise à zéro des zones réservées | Sans danger : reprise au montage suivant |
| Après le retour de `fsync` | Le fichier a été écrit |
| Dans les 5 secondes environ après une écriture sans `fsync` | L'écriture peut être perdue |
| Pendant la réécriture d'un fichier au même endroit | **Limite connue (B6) :** mélange possible d'ancien et de nouveau contenu, non détecté (les fichiers n'ont pas de somme de contrôle) |
| Pendant l'écriture du catalogue | **Sans danger :** les deux copies alternées v2 (génération + BLAKE3) garantissent au démarrage soit l'ancien catalogue complet, soit le nouveau complet (vérifié sur disque simulé : dans l'ordre, au milieu d'un bloc de 4 Kio et cache réordonné) |
| Pendant un enregistrement qui crée, déplace ou supprime des fichiers | **Sans danger :** les données sont écrites et vidées avant le catalogue, et les blocs libérés restent retenus jusqu'à ce qu'un catalogue qui ne les désigne plus soit durable (vérifié sur disque simulé dans les trois modèles de coupure) |

Ces garanties sont couvertes par la matrice de coupure de `tests/test_catalog_v2_crash.rs`. La réécriture sur place d'un fichier à taille égale ou inférieure (B6) et la corruption silencieuse du contenu d'un fichier restent des limites connues.

---

## 6. Limites à connaître avant de développer

1. **Des tests verts ne prouvent pas qu'une fonction est branchée.** `gc/`, `objects/` et la plus grande partie de `storage/` (compression, déduplication, allocateur, `BlobWriter`) ont des tests, mais le noyau en marche ne les appelle pas. Le vrai ramasse-miettes est `syscall/gc_trigger.rs`. Au total, 86 fichiers sur 209, soit environ 42 000 lignes sur 90 000 (tests inclus), sont dans ce cas.
2. **`BLOB_CACHE.insert()` ne prévoit pas d'écriture sur le disque.** Il faut appeler `mark_dirty()` ensuite. Les instantanés et les relations ne le font pas : c'est pour cela qu'ils disparaissent.
3. **Chiffrement : à corriger avant de l'activer.** Un fichier réécrit garde le même flux de chiffrement. Avec deux versions du disque, on peut en déduire une partie du contenu.
4. **Plus de 500 fichiers modifiés d'un coup :** à la lecture du code, la validation renvoie `EpochFull` une fois les données écrites, et le numéro d'époque n'avance qu'à la validation suivante. Aucun test ne l'a encore reproduit.
5. **NVMe et AHCI :** les pilotes existent à part, mais le noyau ne les relie pas à ExoFS.
6. **Changer le format du disque** oblige à modifier ensemble `syscall/object_store.rs` et `tools/exofs_mkroot/src/main.rs`.

---

## 7. Tests

À lancer dans WSL, depuis la racine du dépôt :

```bash
make test-exofs   # suite ExoFS
make test         # invariants et tests du noyau
```

Les cas de coupure et de refus de montage sont dans `kernel/src/fs/exofs/tests/` : `test_catalog_safety.rs`, `test_catalog_v2_crash.rs`, `test_heap_bound.rs`, `test_epoch_restore.rs` et `test_mount_size.rs`.

---

## 8. Autres documents

- [`arborescence fs.txt`](<arborescence fs.txt>) : fichiers réels, avec ceux que le noyau utilise.
- [`EXOFS_DEAD_CODE_PRUNING_METRICS.md`](EXOFS_DEAD_CODE_PRUNING_METRICS.md) : mesures du nettoyage de décembre 2026.
- [`docs/DRIVERS-STOCKAGE.md`](../../DRIVERS-STOCKAGE.md) : pilotes de stockage.
