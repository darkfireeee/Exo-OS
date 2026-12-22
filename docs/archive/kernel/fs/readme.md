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
| Écriture du catalogue protégée des coupures | **Manque** : réécrit sur place, sans somme de contrôle |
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
        epoch_commit.rs : données → catalogue → journal → époque
                  ▼
        object_store.rs : place de chaque fichier sur le disque
                  ▼
        exofs_hal/ : VirtIO-Blk, sinon ramdisk, sinon ATA PIO
```

- **Lecture :** le fichier entier est chargé en mémoire, puis servi depuis le cache.
- **Écriture :** le fichier entier est réécrit, même pour un octet modifié. S'il tient toujours dans sa place, il est réécrit **au même endroit** ; sinon, il est déplacé. Son ancienne place peut resservir **aussitôt**, avant que le nouveau catalogue soit sur le disque.
- **Cache plein :** une donnée pas encore écrite n'est jamais jetée. L'appel échoue avec `NoSpace`.
- **Dossiers :** créer, renommer ou supprimer un élément réécrit toute la liste des noms.

---

## 3. Organisation du disque

| Position | Contenu |
|---|---|
| `0` | Superbloc principal |
| `4 Kio` et `8 Kio` | Slots d'époque A et B |
| `12 Kio` | Copie du superbloc |
| Bloc `64` | **Catalogue** : la place de chaque fichier (128 blocs au plus) |
| Bloc `2048` | Début des données sur un disque ordinaire |
| Fin − `8 Kio` | Slot d'époque C |
| Fin − `4 Kio` | Dernière copie du superbloc |

- Le superbloc (512 octets) et les slots d'époque (104 octets) ont une somme de contrôle BLAKE3. **Le catalogue et les fichiers n'en ont pas.**
- Avec des blocs de 4 Kio, le catalogue contient au plus **8 191 entrées**, dossiers et données internes compris.
- Chaque fichier occupe un seul espace continu.

---

## 4. Démarrage

`exofs_init()` écrit des repères sur le port `0xE9`. **Seul `#6` prouve que le montage est allé au bout** : des fichiers lisibles ne suffisent pas.

| Repère | Étape |
|---|---|
| `#0`, `#1` | Début, puis recherche du disque VirtIO |
| `#M`/`#m`, `#I`/`#i` | Ramdisk essayé/trouvé, ATA essayé/trouvé |
| `#g`, `#2` | Partition repérée, puis vidage du cache disque branché |
| `#C` | **Montage refusé** : catalogue illisible |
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
| Pendant la réécriture d'un fichier au même endroit | **Mélange possible d'ancien et de nouveau contenu**, non détecté |
| Pendant l'écriture du catalogue | **Mélange possible, accepté sans alerte au démarrage.** Des fichiers sans rapport avec l'opération peuvent disparaître, même avec un petit catalogue |
| Pendant un enregistrement qui déplace ou supprime des fichiers | **Un fichier peut désigner des données pas encore écrites, ou une place déjà reprise par un autre** |

Les deux derniers cas ont été reproduits sur `1b92427e` avec un disque simulé : tous les catalogues mélangés testés ont été acceptés. L'image système est déjà concernée, car son catalogue occupe deux blocs.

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

Les cas de coupure et de refus de montage sont dans `kernel/src/fs/exofs/tests/` : `test_catalog_safety.rs`, `test_heap_bound.rs`, `test_epoch_restore.rs` et `test_mount_size.rs`.

---

## 8. Autres documents

- [`arborescence fs.txt`](<arborescence fs.txt>) : fichiers réels, avec ceux que le noyau utilise.
- [`EXOFS_DEAD_CODE_PRUNING_METRICS.md`](EXOFS_DEAD_CODE_PRUNING_METRICS.md) : mesures du nettoyage de décembre 2026.
- [`docs/DRIVERS-STOCKAGE.md`](../../DRIVERS-STOCKAGE.md) : pilotes de stockage.
