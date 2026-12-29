# Base stable : le point de départ commun

Plusieurs sessions (humains et IA) travaillent sur Exo-OS en même temps. Ce document décrit la base commune :
ce qu'elle garantit, comment le vérifier, et ce qui reste ouvert. Si un module change une garantie, il change
aussi cette page.

## Vérifier la base

Une fois, après un clone neuf (les constructions n'utilisent jamais le réseau) :

```bash
make fetch
```

```bash
python3 scripts/verify_base.py --only audits,host
```

```bash
python3 scripts/verify_base.py
```

La première commande prend environ 5 minutes (sans QEMU), la seconde environ une heure sur 4 cœurs. Le résultat
est dans `target/verify/REPORT.md`, avec un journal par contrôle. `--list` donne les noms, `--only network` en
rejoue un seul.

| Groupe | Contenu |
|---|---|
| `audits` | Invariants, numéros d'appels système, routes IPC, dépendances, chiffres cités par la documentation |
| `host` | 18 suites de tests unitaires, noyau et serveurs. Aussi lancées par la CI à chaque push |
| `wifi` | La partie logicielle du Wi-Fi contre le vrai `hostapd`, sans carte (si `gcc` et le paquet Python `cryptography` sont là) |
| `images` | Les trois images : normale (`pure`), conformité (`compat`), injection de fautes |
| `qemu` | Le système en marche : voir ci-dessous |

Dernière vérification complète : 28 décembre 2026, 83 contrôles, 1 893 tests unitaires. 80 ont passé du premier coup sur
`a465f2bb`. Les trois autres (`storage-ide`, `phoenix-gi05`, `phoenix-uptr`) ont passé une fois rejoués : les deux premiers après
les corrections PHX-32 à PHX-34 (`fda8dc03`), le troisième au calme, parce que le banc manquait de temps. GitHub lance les mêmes bancs à chaque
envoi, sauf `link`.

Si QEMU lui-même plante, le contrôle est rejoué une fois, et le rapport le dit (`second try`).

## Ce que la base garantit

Tout est mesuré sous QEMU (émulation TCG). **Rien n'est vérifié sur une vraie machine.**

| Domaine | Garantie | Contrôle |
|---|---|---|
| ExoFS | Un enregistrement passe en entier ou pas du tout, même coupé ; gros fichiers ; noms conservés ; un disque plein est annoncé pendant l'écriture | `storage*` |
| Clés USB | FAT et exFAT, relus par Linux ; une clé arrachée n'abîme que le fichier en cours | `usb-sticks` |
| Disques | Racine sur VirtIO, NVMe, SATA ou IDE ; un disque d'un autre système n'est jamais modifié ; une panne est signalée ; un disque abîmé est réparé, sauf le contenu perdu | `storage-*` |
| ExoPhoenix | Après une faute du noyau, presque toujours, personne ne perd rien : l'appel est refait ou le programme est prévenu. Si rien ne peut plus réparer le noyau, une copie intacte prend sa place ; les fichiers restent, et les programmes reprennent où ils en étaient, sauf ceux qui ont une connexion réseau, `epoll`, `eventfd` ou `memfd` | `phoenix-*`, `replace` |
| Anciennes versions | Chaque heure et chaque jour, le disque garde ce que sont les fichiers. Personne ne peut l'effacer avant sa date, même avec tous les droits | `versions` |
| Réseau | Les octets TCP vont d'un programme à la pile sans message, par une mémoire qu'aucun programme ne voit (VAR-41) ; politique signée appliquée, TLS 1.3 client et serveur ; survit à un correspondant qui ne respecte rien, et transmet tout ce qui est envoyé, même avec des pertes | `network`, `link` |
| Ensemble | Le réseau et sa politique reviennent après une bascule ExoPhoenix ou la mort d'un processus réseau | `network` |
| Date | Réglée par trois serveurs authentifiés ; ni un menteur ni un intermédiaire ne la change | `time` |
| Messages | Un message réveille tout de suite son destinataire, même sur un autre cœur ; celui qui attend le réseau est prévenu ; le travail du noyau pour chacun est compté et borné | `ipc-speed`, `security-audit` (VAR-39, VAR-40) |
| Mémoire | Toute la mémoire sert, au-delà de 4 Gio aussi ; un programme peut en prendre la plus grande part et faire un `fork` ; ce qu'il rend sert tout de suite aux autres | `memory`, `security-audit` (VAR-45) |
| Sécurité | 59 paliers d'attaque sur quatre cœurs, dont `mprotect`, droits des fichiers par toutes les portes, quarantaine, droits IPC, programmes et fils simultanés | `security-audit` |
| Vie des programmes | Un programme de dernière priorité avance toujours, 300 programmes peuvent s'attendre, une bombe de 6 000 programmes laisse travailler les autres, les limites (`setrlimit`) sont tenues | `security-audit` (VAR-51) |
| Limites entre programmes | Aucun ne prend toute la mémoire, toutes les boîtes aux lettres ou tout ce qui attend dans le noyau ; rien ne reste d'un socket, d'un verrou ou d'un programme disparu | `security-audit` (VAR-52 à VAR-54) |
| Longs appels | Un appel qui travaille sur des centaines de mégaoctets laisse avancer les autres programmes, sur tous les cœurs, et s'arrête si on tue le programme | `security-audit` (VAR-55) |
| Attaques sur les fichiers | Une commande qui prend en otage, vide ou envoie les fichiers d'une personne est retenue, sur le disque comme sur une clé USB, et une personne récupère tous ses fichiers, même si le courant est coupé avant sa réponse ; un fichier dangereux est fermé à tous | `shield` |
| Fichiers donnés | Un programme n'a que les fichiers que la commande nomme et ceux qu'il fait. Pour un autre, il est arrêté et la personne répond : non, oui, le dossier, ou toujours pour ce programme et pas un autre | `given-files`, `given-for-ever`, `VAR-50` |
| Session | Une personne à la console ne peut rien changer au système ; `admin` ouvre un seul droit à la fois, avec un mot de passe ; un programme de la personne ne profite pas du jeton | `user-session` |
| Place du noyau | Différente à chaque démarrage, dans la moitié haute ; rien n'est à la fois modifiable et exécutable, et son code n'est modifiable par aucune adresse ; la table d'un programme n'a que l'entrée du noyau | `kernel-place`, `security-audit` (VAR-36) |
| Processeur | Les programmes et leurs fils se répartissent sur tous les cœurs, et changent de cœur plutôt que d'attendre ; plusieurs cœurs travaillent ensemble dans le noyau : mémoire, fichiers déjà lus, tubes, sockets, messages | `security-audit` (VAR-30, VAR-42 à VAR-44), `load` |
| Shell | Mêmes résultats que `sh` et que les commandes de Linux, pour ce qui est connu ; le reste est refusé | `shell`, `coreutils` |
| Arrêt | `poweroff` et `reboot` enregistrent tout ; le journal dit si la machine s'est mal arrêtée | `stop-and-journal` |
| Démarrage | Un noyau modifié ou non signé est refusé par `exo-boot` ; un disque chiffré ne s'ouvre qu'avec son mot de passe, et un seul bit changé se voit | `verified-boot` |
| POSIX | Bibliothèque standard Rust, musl, fichiers, Wayland | `compliance` |

## Règles de travail

1. Partir de `main` à jour, une branche par sujet, et fusionner `main` dans sa branche avant de proposer.
2. Un défaut se corrige avec un contrôle qui échoue avant et passe après.
3. Un contrôle qui touche deux domaines va dans un banc QEMU (`scripts/qemu/`), pas seulement dans un test unitaire :
   les défauts trouvés en réunissant les branches étaient tous **entre** deux modules.
4. Dans un test de stockage, jamais de fichier de zéros : ExoFS ne garde pas les pages vides.
5. Les défauts vont dans [CORRECTIONS-REGISTRE.md](CORRECTIONS-REGISTRE.md), ceux d'ExoFS dans
   [CORRECTIONS-EXOFS.md](CORRECTIONS-EXOFS.md). Un numéro ne sert qu'une fois.

## Ce qui reste ouvert

Les défauts connus sont ci-dessous. Les fonctions absentes sont dans
[MANQUES-PAR-MODULE.md](MANQUES-PAR-MODULE.md).

| Numéro | Sujet |
|---|---|
| SEC-13, FS-31 | Partages `memfd` déjà ouverts après un scellement ; mémoire des `mmap` partagés jamais rendue |
| FS-23 | Instantanés |
| HW-08 | Protection matérielle du flot de contrôle (CET) coupée |
| PHX-05, PHX-07 à PHX-09 | Kernel B ne tourne pas ; test F1 peu probant ; reconstruction par la forge ; limites de la mise à mort |
| Réseau | Pas de mTLS, pas de fragments en IPv6, clés publiques de test à remplacer, pas de barrière dans les pilotes |
