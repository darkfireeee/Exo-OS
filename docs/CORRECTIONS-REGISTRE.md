# Corrections à apporter — registre de consensus et code

- **Source analysée :** « Registre Consolidé des Décisions — Consensus Multi-IA (Exo-OS) » (audit de `351d3f19`).
- **Code de référence :** `main` à `d2e3a5a` (22 décembre 2026) ; les numéros de ligne s'y rapportent. État mis à jour après la fusion des PR 6 et 7.
- **Usage :** cocher une ligne quand elle est corrigée, avec le commit en face.

**Niveau de preuve :** `Exécuté` = observé dans QEMU ou en lançant la commande. `Lu` = lu dans le code, non exécuté.
**Gravité :** celle d'`AGENTS.md` §5 (CRITICAL, MAJOR, MINOR).

---

## 1. Survie à une vraie faute Ring 0 : avant et après correction

Fautes injectées **depuis l'hôte** par le stub GDB de QEMU, dans l'image `make iso-release` par défaut (`EXO_PROFILE=pure`), sans aucun hook d'injection (`S0 PASS`).

| Cas | Ce qui est injecté | Avant (`d2e3a5a`) | Après |
|---|---|---|---|
| `control`, `switch` | Rien ; bascule volontaire | Shell vivant | Shell vivant |
| `ud2` | `#UD` dans un appel système | Système mort | **Tâche tuée, shell vivant** |
| `ud2 --repeat 20` | 20 fautes de suite, puis une bascule | Non testé | **Shell vivant** |
| `pf` | Défaut de page dans un appel système | Système mort | **Tâche tuée, shell vivant** |
| `panic` | `unwrap()` sur `None` dans le noyau | Non testé (arrêt, lu) | **Tâche tuée, shell vivant** |
| `server` | `#UD` dans un appel système de `crypto_server` | Non testé | **Serveur tué puis relancé par init** |
| `lock` | `#UD` avec un verrou noyau tenu | Non testé | **Verrou rendu, appel refait ou programme prévenu, shell vivant** |
| `irq` | `#UD` dans l'interruption timer | Non testé | **Interruption abandonnée, personne ne perd rien** |
| `counters` | Rien ; 2 794 entrées d'appels système | — | Aucun verrou resté à charge |
| `heal` | Corruption de `.text` entre deux bascules | `.text` réparé | `.text` réparé |
| `heal-cold` | Corruption **avant** la 1re bascule | **Non réparé**, `RESULT=PASS` | **`.text` réparé** (`HEALED=1`) |
| `text` | Fonction noyau corrompue, puis exécutée | Système mort | **Une seule tâche tuée, `.text` réparé**, la fonction remarche ensuite |
| `mirror` | Comme `text`, mais les trois copies sont corrompues | Non testé | **Une copie intacte du noyau prend sa place, avec la raison affichée** ; les fichiers restent, les programmes repartent de zéro |
| `deadlock` | Boucle infinie, interruptions coupées | Système mort, rien détecté | **Travail abandonné au bout d'environ 1 s, shell vivant** (un seul cœur aussi, avec un HPET) |
| `deadlock-lock` | Même blocage, avec un verrou noyau tenu | Non testé | **Verrou rendu, shell vivant** |
| `loop` | Boucle infinie, interruptions actives | Système mort, rien détecté | **Travail abandonné au bout de 3 s, shell vivant**, même sur un seul cœur |
| `loop-lock` | Même boucle, avec un verrou noyau tenu | Non testé | **Verrou rendu, shell vivant** |
| `uptr` | Un programme donne à ExoFS une adresse du noyau comme tampon, puis une page en lecture seule | **Les deux sont écrites** | **Refusé (`EFAULT`)**, shell vivant |

**Ce qui est défendable aujourd'hui (QEMU TCG) :** la survie à presque toutes les fautes du noyau, où qu'elles tombent (`run_fault_campaign.py`, comparée à Linux dans la même machine), la sortie d'un blocage, la réparation du code avant qu'il ne serve, et le remplacement du noyau par une copie intacte quand rien d'autre ne suffit (`run_replace_check.py`).
**Ce qui ne l'est pas :** survie à *toute* faute (une petite part perd encore un programme, plus rarement la machine), programmes gardés quand le noyau est remplacé, intégrité du flot de contrôle par le matériel (CET), et tout ce qui demande une vraie machine.

Rejouer un cas :

```bash
make iso-release
```

```bash
python3 scripts/qemu/run_phoenix_pure_injection.py --case ud2 --smp 4 --out target/qemu/injection
```

Sorties brutes : [avant](avancement/phoenix_pure_injection_2026-12-22/), [après](avancement/phoenix_task_kill_2026-12-22/), [miroir scellé](avancement/phoenix_mirror_seal_2026-12-22/), [réparation](avancement/phoenix_repair_2026-12-23/), [blocages](avancement/phoenix_stall_2026-12-23/).

**Limites du test :** QEMU en émulation (TCG), pas de KVM ni de matériel réel. Noyau non signé, faute de clé dans l'environnement de test. Les durées en TCG ne sont pas comparables aux mesures KVM. Le coût du comptage des verrous sur les performances n'est pas mesuré.

---

## 2. ExoPhoenix (code)

- [x] **PHX-01 · CRITICAL · Exécuté — Une vraie exception Ring 0 arrêtait le cœur en annonçant un succès.**
  *Corrigé :* la tâche fautive est tuée et le noyau continue (`task_kill.rs`). Si c'est dangereux (verrou tenu, interruption, PID 1, thread noyau, seconde faute), arrêt franc avec la raison. L'ancien chemin `RESURRECTION_OK` n'existe plus que dans la version de test `EXOPHOENIX_RESCUE_TEST=1`.
- [x] **PHX-02 · CRITICAL · Exécuté — Un `.text` corrompu n'était pas réparé après une faute.**
  *Corrigé :* après une faute, `.text` et `.rodata` sont comparés au miroir et réparés avant qu'une autre tâche ne tourne (`golden_mirror::repair_after_fault()`). Si la réparation est impossible, arrêt franc.
- [x] **PHX-03 · CRITICAL · Exécuté — Une corruption antérieure à la première bascule devient la référence.**
  Le miroir est scellé à la première bascule (`handoff/`) en copiant le `.text` vivant (`golden_mirror.rs:249`). Un code déjà corrompu est donc scellé comme sain.
  *Correction :* sceller au démarrage, avant le premier processus utilisateur, et ajouter `heal-cold` comme test de non-régression.
  *Corrigé :* scellement en fin de `kernel_init()`, avant le premier processus utilisateur. Le message de démarrage n'affiche `OK` que si le miroir est complet. `heal-cold` sert de test de non-régression.
- [x] **PHX-10 · CRITICAL · Exécuté (test unitaire) — Une référence abîmée était recopiée sur du code sain.**
  Dans l'image livrée, `heal_kernel_a_from_mirror()` réparait à partir du miroir même si son empreinte était mauvaise. La bascule échouait ensuite, mais le code sain était déjà écrasé.
  *Corrigé :* l'empreinte de la référence est vérifiée avant toute écriture (`heal_section()`).
- [x] **PHX-04 · MAJOR · Exécuté — Un blocage avec interruptions coupées n'était jamais détecté.**
  *Corrigé :* le cœur 1 surveille le battement du cœur 0 (`stall_watch.rs`). Après 10 s sans progrès, il lui envoie une NMI, et la tâche bloquée suit la même politique qu'une faute : tuée, ou arrêt franc si elle tient un verrou.
  *Marge :* sous TCG, le plus long silence mesuré du battement est de 63 ms pour des lectures et copies de 2 Mo, et de 214 ms pour une bascule.
  *Boucle avec interruptions actives :* le timer du cœur 0 la détecte lui-même après 10 s passées dans le noyau sans appel système, changement de tâche ni retour au programme. Même politique, sauf qu'une tâche impossible à tuer est signalée et laissée en place : elle peut encore finir, mais le système reste figé d'ici là.
  *Depuis le 28 décembre 2026 :* environ 1 s au lieu de 10 (`PHX-13`), et un compteur de la carte mère (HPET) surveille aussi une machine à un seul cœur, ou dont l'horloge est elle-même bloquée (`security/exonmi.rs`). Seule une machine sans ce compteur et avec un seul cœur n'est pas surveillée ; le démarrage le dit.
- [x] **SEC-01 · CRITICAL · Exécuté — Un programme pouvait faire écrire le noyau dans sa propre mémoire.** Les appels système ExoFS (500 et suivants) vérifiaient seulement que l'adresse du tampon était sous 128 To, or le noyau est chargé vers 1 Mo. L'écriture a été démontrée ; la lecture passait par la même vérification (lu). Une adresse non mappée tuait aussi le programme au lieu de renvoyer une erreur.
  *Corrigé :* ExoFS utilise la copie commune, qui vérifie chaque page (`exofs/syscall/validation.rs`). Cas `uptr` du banc.
- [x] **SEC-02 · CRITICAL · Exécuté — Le noyau ignorait la lecture seule des pages.** `CR0.WP` valait 0 sur les 4 cœurs : le noyau pouvait écraser son propre code, ou une page partagée entre processus. Sous QEMU, les autres cœurs tournaient aussi avec leurs caches coupés (`CR0.CD = 1`).
  *Corrigé :* `init_cr0()` sur chaque cœur. Vérifié sur les 4 cœurs.
- [x] **SEC-03 · CRITICAL · Exécuté — Le démarrage vérifié n'existait que sur le papier.** `exo-boot` refusait bien un noyau altéré, mais ne savait pas démarrer un noyau valide : mauvaise adresse de chargement, ni segments ni physmap pour le noyau, tables de pages actives déclarées libres. Aucune commande ne fabriquait d'image. Le noyau se disait pourtant protégé par Secure Boot, même lancé par GRUB.
  *Corrigé :* `make uefi-image` et `make test-verified-boot` (8 cas, avec et sans Secure Boot). Un noyau non signé est refusé par défaut, et le noyau affiche ce qui a été vérifié. L'attestation signée prévue est retirée : `exo-boot` n'a aucun endroit où cacher une clé privée.
- [x] **SEC-04 · MAJOR · Exécuté — Lancé par `exo-boot`, le noyau recyclait les tables ACPI avant de les lire.** Il ne voyait qu'un cœur sur quatre et pas de VT-d.
  *Corrigé :* cette mémoire n'est plus rendue à l'allocateur (`memory_map.rs`).
- [x] **SEC-05 · CRITICAL · Exécuté — La racine ExoFS n'était pas signée.** Qui pouvait écrire sur le disque pouvait remplacer `init` ou un serveur.
  *Corrigé :* un noyau vérifié par `exo-boot` n'exécute que les programmes d'une liste signée (`/etc/exo/system.signed`), au bon endroit et avec le bon contenu, bibliothèques comprises. `integrity_check/system_files.rs`. Sept attaques dans `run_verified_boot.py` : liste absente, d'une autre clé, trop ancienne, `init` altéré, programmes échangés, serveur altéré. *Suite :* les réglages (SEC-20) et l'ISO GRUB (SEC-21).
- [x] **SEC-15 · CRITICAL · Exécuté — Un ancien noyau vulnérable, bien signé, démarrait.**
  *Corrigé :* version de sécurité couverte par la signature (`config/security-version`). `exo-boot` retient la plus haute dans le micrologiciel, hors d'atteinte du système.
- [x] **SEC-11 · CRITICAL · Exécuté — `mprotect` rendait modifiable un fichier ouvert en lecture seule.** Le droit d'écrire n'était vérifié qu'au moment du `mmap`. Un programme pouvait mapper en partage un fichier qu'il n'a que le droit de lire, puis demander l'écriture : le noyau acceptait. Depuis FS-14, ce qui est écrit ainsi est aussi enregistré sur le disque (lu). Même trou pour un `memfd` scellé, une zone SHM accordée en lecture, et une zone que `memory_server` a mise en lecture seule.
  *Corrigé :* chaque partage garde le droit obtenu au départ (`VmaFlags::MAY_WRITE`, `NEVER_WRITE`), contrôlé dans `mprotect` et dans le partage entre processus. Palier `VAR-21` de l'audit : refusé, alors que l'ancien noyau acceptait.
- [x] **SEC-12 · CRITICAL · Mesuré — Du code vérifié restait « vérifié » après avoir été rendu modifiable.** Passer une page de code en écriture, la changer, puis la remettre en exécution contournait le contrôle des programmes (S2).
  *Corrigé :* l'écriture retire la marque `EXEC_VERIFIED`.
- [x] **MEM-01 · MAJOR · Mesuré — `mprotect` et `fork` ne s'entendaient pas.** Après un `mprotect`, les données d'un programme étaient prises pour de la mémoire partagée : parent et enfant écrivaient dans la même page. Et dans un enfant, une zone remise en lecture seule restait modifiable.
  *Corrigé :* les pages d'un programme sont privées, et la lecture seule retire l'autorisation de copie à l'écriture (`VmaDescriptor::flags_with`).
- [x] **SEC-14 · MAJOR · Exécuté — Un programme en quarantaine ne pouvait plus se terminer.** Le noyau lui refusait tous les appels système, même `exit` : il tournait à vide sans fin, et son parent l'attendait pour toujours.
  *Corrigé :* `exit` et `exit_group` sont toujours permis, rien d'autre (`verify_syscall`). Palier `VAR-22` : l'ancien noyau échoue au bout de 15 s.
- [ ] **SEC-13 · MAJOR · Lu — Sceller un `memfd` (`F_SEAL_WRITE`) n'annule pas les partages modifiables déjà ouverts.** Linux refuse le scellement dans ce cas (`EBUSY`). Il faut d'abord savoir quels programmes utilisent chaque page partagée (FS-31).
- [x] **HW-10 · MAJOR · Exécuté — La partition ExoFS d'un disque GPT n'était jamais trouvée** (d'abord notée `FS-01`, un numéro déjà pris dans [CORRECTIONS-EXOFS.md](CORRECTIONS-EXOFS.md)). La table était lue en blocs de 4096 octets au lieu de secteurs de 512.
  *Corrigé :* `partition_scan.rs`, 3 nouveaux tests.
- [x] **HW-11 · CRITICAL · Exécuté — Tuer le pilote de la carte réseau arrêtait la machine.** La carte gardait sa ligne d'interruption active, plus personne ne pouvait la faire taire, et le noyau la réactivait sans fin.
  *Corrigé :* la ligne reste coupée jusqu'à ce qu'un pilote se réinscrive (`irq/routing.rs`). Trouvé par `run_network_check.py`.
- [x] **HW-12 · MAJOR · Lu — Sept fonctions laissaient les interruptions coupées.** `irq_save()` renvoie un nombre, pris pour un garde qui les rétablirait.
  *Corrigé :* `irqs_off()` est un vrai garde, et `irq_save()` est devenue privée.
- [x] **NET-01 · MAJOR · Exécuté — Le réseau ne revenait pas après la mort de son pilote.** `init` le relançait, mais `network_server` ne voyait pas que c'était un nouveau processus et ne lui donnait pas ses tampons.
  *Corrigé :* `DriverLink::follow_driver`.
- [x] **NET-02 · MINOR · Exécuté — Un serveur relancé ne pouvait pas reprendre son nom** si son numéro de point d'accès contient son PID (`net_policy_server`).
  *Corrigé :* le nom d'un processus mort est libéré (`endpoints.rs`).
- [x] **PHX-05 · MAJOR · Lu + binaire — Kernel B ne tourne pas.**
  `stage0_init()` (`stage0/mod.rs:193`), seul point d'entrée de la boucle `sentinel::run_forever()`, n'a aucun appelant. Aucun symbole `sentinel::` ne figure dans le binaire `pure`, ce qui est cohérent avec du code éliminé à l'édition de liens. Le démarrage n'appelle que `stage0_init_all_steps(true)` (`boot_seq.rs:132`).
  *Fait le 28 décembre 2026 :* le code qui ne tournait pas est retiré, et les documents (README, CLAIMS, architecture, `docs-en`) disent qu'il n'y a qu'un noyau. Un vrai second noyau prend maintenant la suite quand le premier ne peut plus continuer (`PHX-16`).
- [x] **PHX-06 · MAJOR · Exécuté — Un `panic!` Rust arrêtait directement la machine.**
  *Corrigé :* même traitement que PHX-01. `alloc_error_handler` arrête toujours la machine.
- [x] **PHX-07 · MAJOR · Lu — Le test F1 ne prouve pas la survie.**
  `#UD` : la reprise est armée juste avant la faute (`fault_inject/`) et le gestionnaire saute l'instruction (`resurrection.rs:168`). Blocage : la boucle injectée attend un drapeau que le gestionnaire NMI positionne (`fault_inject/`), et la NMI est envoyée par le test lui-même.
  *Corrigé le 28 décembre 2026 :* la preuve vient de `run_fault_campaign.py`, qui abîme de l'extérieur le noyau livré, au hasard, et compare avec Linux. F1 ne sert plus qu'à vérifier les compteurs.
- [ ] **PHX-08 · MAJOR · Lu — Le chemin « reconstruction par la forge » ne peut pas réussir.**
  `register_ring1_driver_reload_hook` (`forge.rs:45`) n'est jamais appelé et la table des pilotes ne contient que `BlobId::ZERO` (`hardware_scan.rs:194`). `reconstruct_kernel_a()` échoue donc dès qu'un périphérique PCI existe.
  *Correction :* supprimer ce code ou le terminer.
- [x] **PHX-09 · MINOR · Lu — Limites connues de la mise à mort.** Les ressources de la tâche tuée fuyaient, et rien ne limitait le nombre de fautes survécues.
  *Corrigé le 28 décembre 2026 :* le programme n'est plus tué (`PHX-11`). Quatre fautes de suite en moins d'une seconde chacune finissent celui qui les provoque. *Reste :* quelques pages de mémoire perdues à chaque fois, et les écrivains `SeqLock` et les initialisations `Once`, que rien ne note.
- [x] **PHX-11 · CRITICAL · Exécuté (pannes au hasard) — Une faute du noyau arrêtait la machine dès qu'un verrou était tenu**, ou qu'elle tombait dans une interruption, une tâche du noyau, un changement de tâche ou `init`. Avec des pannes au hasard, c'était le cas le plus fréquent.
  *Corrigé :* `exophoenix/recovery.rs`. Le noyau abandonne ce qu'il faisait et tout le reste continue : le programme refait l'appel, ou reçoit une erreur (`EIO`), et une interruption revient à ce qu'elle avait interrompu. Les verrous savent à tout instant qui les a, les files de tâches sont refaites, un `fork` ou un `execve` à moitié fait est annulé, et les octets déjà passés dans un tube sont comptés.
- [x] **PHX-12 · MAJOR · Exécuté (pannes au hasard) — Un code du noyau abîmé n'était cherché qu'après une faute.** Il pouvait donner de mauvaises réponses pendant longtemps. *Corrigé :* l'horloge compare une page du code à chaque milliseconde ; tout le noyau est vu en moins d'une seconde. L'empreinte de chaque page dit si c'est le code ou sa copie qui est abîmé.
- [x] **PHX-13 · MAJOR · Exécuté — Un cœur bloqué arrêtait la machine pendant 10 s.** *Corrigé :* environ 1 s. Un premier signal (NMI) vérifie que le cœur tourne et n'a pas été mis en pause avec sa machine virtuelle ; le second abandonne son travail.
- [x] **SEC-89 · MAJOR · Exécuté — Une faute à l'entrée d'un appel aurait rendu des registres incomplets au programme**, avec une adresse du noyau dedans. *Trouvé par* la campagne pendant l'écriture de `PHX-11`, jamais envoyé. *Corrigé :* les registres disent s'ils sont complets.
- [x] **SEC-90 · CRITICAL · Exécuté (`VAR-57`) — Un programme sans aucun droit faisait copier le noyau à l'envers.** Il suffit de changer le sens des copies du processeur (`std`), puis de toucher une page neuve ou d'attendre l'horloge : ni les fautes ni les interruptions ne remettaient ce sens. Le noyau effaçait alors la mémoire voisine au lieu de la page. Sur la version d'avant, l'attaque bloque toute la machine en quelques secondes. La faille était là depuis le début ; la campagne de pannes l'a montrée, sur un `memmove` du noyau coupé au milieu.
  *Corrigé :* toutes les entrées du noyau remettent le bon sens, `NMI` compris. Elles referment aussi la mémoire des programmes (`AC`, que `popf` ouvrait et qui désarmait `SMAP` pendant une faute). Un gestionnaire de signal démarre dans le bon sens, comme sous Linux.
- [x] **PHX-14 · MAJOR · Exécuté — La reprise pouvait tourner sans fin, ou s'arrêter à sa première faute.** L'adresse de retour de l'interruption abandonnée restait en place, et la suivante revenait à elle-même. *Corrigé.* Une faute pendant la reprise n'arrête plus la machine : la reprise suivante saute l'étape qui a échoué.
- [x] **PHX-15 · MAJOR · Exécuté (pannes au hasard) — Après certaines reprises, la machine restait figée pour toujours.** Cinq causes, chacune reproduite par des fautes visées :
  une interruption coupée avant son acquittement, et l'horloge de ce cœur ne battait plus ; un cœur qui attendait son propre départ du noyau ; un verrou du pilote de disque que le noyau ne connaissait pas, donc un disque muet ; des adresses retirées qu'un autre cœur connaissait encore ; des comptes de la mémoire des fichiers laissés à moitié changés. *Corrigé :* les cinq.
- [x] **PHX-17 · CRITICAL · Exécuté (pannes au hasard) — Un verrou que plus personne n'avait n'était jamais rendu**, et des tâches n'étaient plus dans aucune file. *Corrigé :* qui attend un verrou vérifie que celui qui l'a le tient encore, et un cœur au repos cherche les tâches oubliées. Les verrous du pilote de disque sont maintenant ceux du noyau : le disque répond de nouveau après une faute.
- [x] **PHX-18 · CRITICAL · Exécuté (panne au hasard, puis test à chaque étape) — Une faute au milieu d'un `rename` rendait le dossier illisible pour toujours** (`EIO`), et donc souvent toute la machine. Le nom pouvait aussi n'être plus nulle part. *Corrigé :* ce qui va être écrasé est noté avant (`blob_cache/undo.rs`), et le prochain qui touche aux dossiers remet tout comme avant.
- [x] **PHX-19 · CRITICAL · Exécuté (panne au hasard) — Un `munmap` coupé puis refait pouvait laisser d'anciennes données dans une mémoire annoncée vide.** Seulement celles du même programme. *Corrigé :* si une faute tombe pendant que la mémoire d'un programme change, il est arrêté : il ne continue jamais avec une mémoire fausse.
- [x] **PHX-21 · MAJOR · Exécuté (pannes au hasard) — Le code qui sert le plus pouvait rester abîmé un tiers de seconde**, assez pour des milliers de mauvais résultats. *Corrigé :* l'entrée des appels, l'horloge, les fautes et les changements de tâche sont vérifiés toutes les quelques millisecondes. *Reste :* pendant ces quelques millisecondes, un programme peut encore recevoir une mauvaise réponse (2 essais sur 6, en visant l'instruction par où passent tous les appels).
- [x] **PHX-22 · CRITICAL · Exécuté (panne au hasard, puis `run_replace_check.py`) — Le remplacement du noyau pouvait lui-même éteindre la machine.** Un signal que rien ne retient (NMI), arrivé pendant qu'un autre était traité, tombait au milieu du changement, sans personne pour le recevoir. C'était le cas dès que deux cœurs étaient bloqués ensemble. *Corrigé :* les derniers pas savent le recevoir.
- [x] **PHX-23 · MAJOR · Exécuté (pannes au hasard) — Un seul bit abîmé dans ce qu'un cœur sait de lui-même perdait la machine :** la tâche en cours, ou le fait d'être dans le noyau. *Corrigé :* la tâche en cours est connue trois fois et la majorité l'emporte ; être dans le noyau est un nombre de 64 bits, qu'aucun bit isolé ne donne.
- [x] **PHX-24 · CRITICAL · Exécuté (`switch-deaf`) — Un cœur qui répondait trop tard à une bascule était perdu pour toujours.** Au bout de 0,1 s, il était réinitialisé, et personne ne lui disait quoi faire ensuite. Si c'était le premier cœur, toute la machine redémarrait. Les interruptions des cartes étaient aussi coupées sans jamais revenir. Un cœur sain peut répondre trop tard : il suffit que l'hôte de la machine virtuelle soit chargé. *Trouvé par* l'audit de sécurité, sur un ordinateur lent. *Corrigé :* un cœur qui n'entend pas reçoit un signal que rien ne retient (NMI), s'arrête où il est, puis continue. Celui qui n'entend même pas cela ne tourne pas : il est laissé en paix.
- [x] **PHX-25 · MAJOR · Exécuté — Sur un ordinateur lent, une bascule passait pour un blocage et était coupée au milieu.** Elle vérifie tout le code du noyau, interruptions coupées : plus d'une seconde ici. *Corrigé :* ce travail dit régulièrement qu'il avance. Une bascule qui échoue, ou qu'une faute coupe, rend toujours la main aux autres cœurs (`switch-cut`).
- [x] **PHX-26 · MINOR · Exécuté — Le noyau croyait avoir perdu des tâches qui attendaient seulement leur tour**, sur un hôte chargé. Il refaisait alors ses files pour rien. *Corrigé :* une tâche n'est perdue que si aucune file ne la contient.
- [x] **PHX-30 · MAJOR · Exécuté (`replace`, 7 attaques sur disque simulé) — Quand le noyau était remplacé, les fichiers écrits juste avant étaient perdus**, comme après une coupure de courant. *Corrigé :* l'ancien noyau laisse au nouveau une lettre qui dit quelles pages ne sont pas encore sur le disque, chacune avec un sceau. Le nouveau fait cette dernière sauvegarde avant que quiconque lise le disque. Un seul bit faux, et rien n'en est pris. Si l'ancien tombe encore en panne en l'écrivant, il cède sa place quand même.
- [x] **PHX-35 · MAJOR · Exécuté (GitHub, `phoenix-mirror`) — Un code noyau que rien ne pouvait réparer restait en service.** Le noyau trouvait lui-même le dégât, écrivait « irréparable » à chaque coup d'horloge, et continuait jusqu'à ce que quelqu'un exécute la partie abîmée. *Corrigé :* sa copie intacte prend sa place aussitôt.
- [x] **PHX-53 · MAJOR · Exécuté (panne au hasard) — Des octets passaient deux fois dans un tube.** La panne tombait entre l'arrivée des octets et le moment où l'appel le notait : refait, il les renvoyait, et le lecteur recevait une donnée fausse. *Corrigé :* les octets entrent et sortent par une seule écriture, et la reprise demande au tube lui-même où il en est.
- [x] **PHX-52 · MAJOR · Exécuté (pannes au hasard) — Un `exit` coupé par une panne rendait une erreur au programme**, qui continuait alors après sa propre fin. *Corrigé :* il est refait jusqu'au bout. Le retour d'un gestionnaire de signal aussi : ses registres changent en dernier.
- [x] **PHX-51 · MAJOR · Exécuté (pannes au hasard) — Ce que le noyau sait du disque pouvait être abîmé en mémoire**, et le fichier devenait illisible alors que le disque était bon. Un nombre faux pouvait aussi faire croire la mémoire pleine : la machine ne faisait plus que relire son disque. *Corrigé :* les tables sont vérifiées à chaque usage, le disque est relu avant de dire « erreur » (une fois par minute au plus), et un compte impossible est refait.
- [x] **PHX-50 · CRITICAL · Exécuté (3 pannes au hasard) — Une panne pouvait se répéter sans fin dans son propre traitement.** L'adresse où finit la liste des verrous d'un cœur était abîmée, et le traitement de la panne s'en servait. *Corrigé :* elle est vérifiée avant tout verrou.
- [x] **PHX-49 · CRITICAL · Exécuté (pannes au hasard) — Un bit changé dans la vitesse de l'horloge arrêtait le temps pour tout le monde.** *Corrigé :* cette vitesse, l'adresse des minuteries, la table des interruptions, les segments et le début des descriptions de pages sont gardés en trois copies et comparés sans arrêt. La liste vient d'une mesure : ce qui ne change jamais pendant que des programmes travaillent.
- [x] **PHX-48 · MAJOR · Exécuté (panne au hasard) — Un cœur pouvait attendre pour toujours un tour qui ne viendrait pas**, si un bit de son numéro changeait sur sa pile. *Corrigé :* le numéro existe en trois exemplaires, comparés à chaque regard.
- [x] **PHX-47 · CRITICAL · Exécuté (panne au hasard, puis 21 000 coupures en test) — Une panne au milieu d'une insertion laissait un index cassé pour toujours** : fichiers en mémoire, noms, droits, pages partagées, sockets. Plus rien ne marchait ensuite, et le noyau suivant ne pouvait rien garder. *Corrigé :* un index à nous (`memory/utils/map`), où chaque changement devient visible par une seule écriture. Coupé n'importe où, il est d'avant ou d'après, jamais entre les deux.
- [x] **PHX-46 · MAJOR · Exécuté (pannes au hasard) — Un seul lien abîmé dans le gestionnaire de mémoire faisait échouer toutes les demandes suivantes**, puis empêchait le noyau qui part de garder les fichiers et les programmes. *Corrigé :* un lien qui ne mène pas à une de ses pages n'est plus suivi ; quelques pages sont perdues, rien d'autre. Et un noyau qui part n'utilise plus que de la mémoire mise de côté pour lui.
- [x] **PHX-45 · MINOR · Exécuté (pannes au hasard) — Une demande au disque abîmée en route passait pour un refus du disque.** *Corrigé :* le lecteur est redémarré et la demande est refaite, une fois.
- [x] **PHX-44 · MAJOR · Exécuté (pannes au hasard) — Un programme était arrêté quand c'était le noyau qui était abîmé.** La même faute revenait à chaque appel, et au bout de quatre le programme était puni. *Corrigé :* le noyau est d'abord remplacé, et le programme continue. Une fois, puis plus avant cinq minutes : un programme qui provoque des fautes exprès ne peut pas arrêter sans cesse tous les autres.
- [x] **PHX-43 · MAJOR · Exécuté (pannes au hasard) — Une faute pendant que la mémoire d'un programme changeait lui en faisait perdre une partie**, ou l'empêchait d'être gardé par le noyau suivant. *Corrigé :* la liste de ses zones est refaite après une faute, et `munmap` et `mprotect` peuvent être coupés n'importe où. Remplace la réponse de `PHX-19`, qui arrêtait le programme.
- [x] **PHX-42 · MAJOR · Exécuté (pannes au hasard) — Un bit abîmé dans l'attente du noyau laissait entrer un cœur avant son tour**, ou lui faisait attendre un tour déjà passé. *Corrigé :* après l'attente, il vérifie lui-même son tour ; s'il est passé, il en reprend un.
- [x] **PHX-41 · MAJOR · Exécuté (pannes au hasard, puis chaque instruction en test) — Une faute dans les quelques instructions qui rangent ou rendent les registres perdait le programme.** *Corrigé :* chaque cœur note par quelle porte il passe, et les registres sont retrouvés sur la pile et dans le processeur (`exophoenix/doors.rs`). *Reste :* si l'instruction abîmée a pu changer un registre avant d'échouer, le programme est encore perdu.
- [x] **PHX-40 · CRITICAL · Exécuté (panne au hasard, rejouée) — Un bit abîmé dans le code de l'horloge perdait la machine.** L'instruction qui lit un réglage du processeur et celle qui l'écrit n'ont qu'un bit de différence : le cœur ne retrouvait plus rien. *Corrigé :* l'horloge ne lit plus ce réglage. Ce qui ne change plus après le démarrage est aussi gardé en trois copies, comme le code.
- [x] **PHX-39 · CRITICAL · Exécuté (pannes au hasard, rejouées) — Un bit abîmé dans une copie, ou dans le calcul de sa longueur, écrivait sur toute la mémoire.** *Corrigé :* le noyau a ses propres copies (`arch/x86_64/blocks.rs`). Une longueur qui n'est pas celle demandée, ou de plus de 4 Gio, arrête la copie avant son premier octet.
- [x] **PHX-38 · MAJOR · Exécuté (pannes au hasard) — Beaucoup d'appels coupés par une faute répondaient une erreur** (`EIO`) alors qu'ils pouvaient continuer. *Corrigé :* chaque appel note où il en est. Il est refait, terminé ou annulé (`exophoenix/calls.rs`), y compris la seconde moitié d'un lancement de programme. *Reste :* les appels qui rendent l'ancien réglage (`sigaltstack`…) répondent encore une erreur.
- [x] **PHX-37 · MAJOR · Exécuté (`run_replace_check.py`) — Quand le noyau était remplacé, tous les programmes étaient perdus.** *Corrigé :* ils passent d'un noyau à l'autre avec leur mémoire, leurs fichiers, leurs tubes, leurs enfants, leurs minuteries et leurs signaux, et reprennent où ils en étaient. *Reste :* ceux qui ont une connexion réseau, `epoll`, `eventfd`, `memfd` ou un fichier sur clé USB sont encore perdus, et cela est dit.
- [x] **PHX-36 · MINOR · Exécuté — La copie du noyau était écrite octet par octet**, ce qui allongeait la pause d'un remplacement. *Corrigé :* huit octets à la fois.
- [x] **PHX-34 · MAJOR · Exécuté (`phoenix-gi05` sur un ordinateur chargé) — Attendre la réponse d'un serveur passait pour un blocage.** Pendant un redémarrage des serveurs, le noyau attendait sans signe de vie. *Corrigé :* ces attentes, qui ont toutes une fin, donnent un signe. Un programme qui attend une place dans la boîte d'un serveur dort au lieu de tourner à vide.
- [x] **PHX-33 · CRITICAL · Exécuté (`storage-ide`) — Sur certaines cartes mères, tous les délais du détecteur de blocage étaient dix fois trop courts.** La minuterie de secours (HPET) n'y a qu'une ligne libre, que la vieille horloge du PC (PIT) utilise aussi. Le détecteur recevait donc 20 interruptions par seconde au lieu de 2, et les comptait comme autant de demi-secondes : un travail de 100 ms passait pour un blocage, et le noyau était remplacé après 1,5 s d'attente au lieu de 15. *Corrigé :* la vieille horloge est arrêtée, et le détecteur compte le temps qui passe, plus le nombre d'interruptions : celles des autres ne l'accélèrent plus.
- [x] **PHX-32 · MAJOR · Exécuté (`storage-ide` sur un ordinateur lent) — Lancer un programme pouvait passer pour un blocage.** Le noyau calculait l'empreinte de tout le fichier d'une traite, sans signe de vie. Jugé bloqué, il recommençait depuis le début, et finissait par être remplacé. *Corrigé :* l'empreinte se calcule par morceaux de 64 Kio, et les autres travaillent entre deux. Une copie inutile du programme en mémoire est supprimée. Attaque ajoutée à `VAR-55` (un programme de 15 Mio).
- [x] **PHX-31 · MAJOR · Exécuté (`storage-ide`) — Sur un ordinateur lent avec un vieux disque IDE, un long transfert passait pour un blocage** : la lecture échouait, et la machine pouvait s'arrêter. *Corrigé :* le pilote signale chaque secteur transmis. Un disque muet reste détecté.
- [x] **PHX-28 · CRITICAL · Exécuté (`replace`) — Sur une machine lente, le noyau de rechange se sabotait.** Le processeur qui demande le remplacement attendait le premier 200 ms, puis redémarrait toute la machine. Or le premier relit d'abord les 8 Mio de la copie : ralenti, il était coupé en plein travail, 4 fois sur 4. *Corrigé :* on attend d'abord qu'il arrive (1 s), puis qu'il finisse (10 s). Même ralenti : 24 remplacements sur 24.
- [x] **PHX-29 · MAJOR · Exécuté (`phoenix-lock`) — Une faute du noyau pendant le lancement d'un programme arrêtait ce programme** dès la fermeture des fichiers de l'ancien. *Corrigé :* le lancement est recommencé, sauf dans ses toutes dernières étapes. S'il ne peut plus réussir la seconde fois, l'ancien programme ne reprend pas à moitié : il est arrêté.
- [x] **PHX-27 · CRITICAL · Exécuté (`VAR-54`) — Un simple utilisateur pouvait faire remplacer le noyau, et perdre à tous leurs programmes.** Il lui suffisait d'ouvrir le même fichier des milliers de fois dans plusieurs programmes, puis de les finir : à chaque fermeture, le noyau recomptait tous ceux qui avaient ce fichier. Chaque fin de programme bloquait la machine plus d'une seconde, et cinq blocages en 20 s font remplacer le noyau. *Corrigé :* ces nombres sont tenus à jour, et un programme qui ferme beaucoup de fichiers laisse travailler les autres entre deux.
- [x] **PHX-16 · CRITICAL · Exécuté (`run_replace_check.py`) — Quand rien ne pouvait plus réparer le noyau, la machine s'arrêtait.** *Corrigé :* une copie intacte du noyau, prise avant sa première instruction, prend sa place (`exophoenix/spare.rs`). Ni le micrologiciel ni le chargeur ne sont redémarrés. Les fichiers sont ceux du dernier enregistrement et `init` relance les programmes. Ceux qui tournaient étaient perdus : voir `PHX-37`.
  Le remplacement vient aussi quand les fautes se suivent sans fin (60 en 2 s), quand des cœurs se bloquent sans cesse (5 fois en 20 s), ou quand personne ne sort du noyau pendant 15 s. La copie n'est modifiable par aucune adresse, et n'est utilisée que si son empreinte est bonne. Sinon, ou après cinq noyaux de suite qui n'ont pas tenu une minute, toute la machine redémarre.
  *Limite :* une faute qui empêche le processeur d'entrer dans le noyau (triple faute) redémarre la machine par le micrologiciel.
- [x] **FS-60 · CRITICAL · Exécuté (test) — Un enregistrement coupé par une faute du noyau perdait des droits de fichiers et des suppressions sans le dire** : ils étaient déjà retirés de la liste de ce qui reste à écrire. Le plan des blocs libres pouvait aussi rester à moitié changé, et tout enregistrement échouait ensuite. *Corrigé :* rien ne quitte ces listes avant que le disque ait tout. Ce que le noyau sait du disque est relu sur le disque, qui n'est jamais au milieu d'un changement, et l'appareil est remis à zéro si une demande était en route.
- [x] **FS-61 · CRITICAL · Exécuté (test) — N'importe quel programme pouvait rendre le disque inutilisable au démarrage suivant**, en écrivant un seul octet plus loin que la taille du disque dans un de ses fichiers (`lseek`, puis `write`). Le fichier était enregistré, puis refusé au démarrage, et tout le disque avec lui. La faille venait du nouveau format, jamais fusionné dans `main`. *Corrigé :* l'écriture est refusée (`ENOSPC`), et le stockage n'enregistre jamais ce qu'il ne saurait pas relire.
- [x] **FS-62 · CRITICAL · Exécuté (test) — Une partie perdue d'un très grand fichier se lisait comme des zéros, sans erreur.** Il faut plus de 250 Mio et les deux copies du même bloc abîmées. *Corrigé :* une partie manquante se voit, et donne une erreur de lecture.
- [x] **FS-63 · MAJOR · Exécuté (test) — Un bloc d'index abîmé dans un grand fichier bloquait les enregistrements de tous les fichiers** dès qu'on effaçait ou modifiait celui-là. *Corrigé :* seule la partie abîmée est perdue, et ses blocs sont retrouvés au démarrage suivant.
- [x] **SEC-91 · Exécuté (`VAR-58`) — Anciennes versions des fichiers, que personne ne peut effacer avant leur date** (`/.versions/<date>/…`). Le disque prend un point par heure s'il y a du nouveau, gardé 2 jours, et un par jour gardé 30 jours. Aucun appel ne les retire, ni pour l'administrateur ni pour un programme qui a tous les droits, et leur date ne dépend pas de l'heure que les programmes peuvent changer. On y lit les fichiers comme ailleurs, avec les droits d'alors **et** ceux de maintenant ; une copie suffit pour revenir en arrière.
- [x] **SEC-92 · MINOR · Exécuté (`kernel-place`) — Un programme voyait 4 pages de code du noyau, au lieu de 3 au plus.** Les 41 portes d'entrée contenaient chacune tout leur code, allongé par les dernières protections. *Corrigé :* l'entrée et la sortie n'existent qu'une fois, et le reste est caché : une seule page reste visible.
  *À savoir :* un fichier effacé garde sa place sur le disque jusqu'à la fin des points qui le voient, 30 jours au plus. Sous 10 % de place libre, le disque ne prend plus de nouveau point ; les anciens restent. *Limite :* qui a la machine en main peut toujours effacer le disque entier.

---

## 3. Preuves et chiffres publics

- [ ] **PRV-01 · MAJOR — Affirmation centrale à nuancer** dans l'introduction de `README.md`, `CLAIMS.md` et `docs-en/README.md` (la matrice de `CLAIMS.md` et `docs-en/security/exophoenix.md` sont à jour) : « Ring 0 fault survival » est vrai seulement dans les conditions du §1. Ajouter « dans un appel système, sans verrou noyau tenu, mesuré sous QEMU ».
- [ ] **PRV-02 · MAJOR — Les temps sont présentés trop favorablement** dans `CLAIMS.md`. `docs/EXOPHOENIX_BENCHMARK.md` donne maintenant min, médiane et p95.

  | Affiché | Ce que dit le rapport de mesure |
  |---|---|
  | Bascule 10–12 ms | Médianes ; p95 à **34,1 ms** (Strate 1) |
  | Résurrection 74–169 ms | **3 cycles** ; services tués par `SIGKILL`, pas une faute noyau |
  | Reconvergence TCP 354 ms | **1 mesure**, qui inclut le compositeur et Wayland |

  *Correction :* publier médiane, p95, nombre de cycles et échecs, comme l'exige le registre §3.1.
- [ ] **PRV-03 · MAJOR — Les mesures ne viennent pas de l'image livrée.** Build `compat` avec `phoenix-fault-injection` (`Makefile:564`), au commit `200f513f`. Le code a beaucoup changé depuis : à refaire.
- [ ] **PRV-04 · MAJOR — Le log brut n'est pas publié.** Le rapport cite `target/qemu/phoenix-kvm-vtd.log`, hors dépôt. `.gitignore:27` exclut tous les `*.log`.
  *Correction :* versionner les preuves en `.txt` ou ajouter une exception.
- [x] **PRV-05 · MINOR — Mauvaise commande de reproduction.** `CLAIMS.md:27` indique `make qemu` ; la mesure vient de `make qemu-phoenix-kvm`.
  *Corrigé :* PR 6.
- [ ] **PRV-06 · MAJOR — Les 565 M d'états TLA+ ne sont étayés par aucun log.** Le nombre n'apparaît que dans `docs/Exo-OS-TLA+/redme_final_test.md:83`. Le seul artefact de la composition, `ExoOS_Full_TTrace_1776453584.bin` (17 avril 2026), contient un **contre-exemple**. On ignore quelle propriété est violée et si le modèle a été corrigé depuis.
  De plus, `S_GLOBAL_4` (`ExoOS_Full.tla:76`) n'est vérifié par aucun des deux fichiers `.cfg`.
  *Correction :* relancer TLC, publier la sortie, et retirer « 0 violation » d'ici là.
- [ ] **PRV-07 · MAJOR — La « preuve » de mai 2026 est inexacte.** `docs/avancement/exophoenix_release_resurrection_2026-05-05/README.md:9` et `:13` disent que Kernel B a détecté l'arrêt et que Kernel A a redémarré. Le code déclenche une division par zéro, affiche le message, puis quitte QEMU. Les fichiers `.log` cités ne sont pas dans le dépôt.
- [ ] **PRV-08 · MINOR — Taille du noyau.** « 29,5 MiB » est une erreur d'unité : 29 539 176 octets = 28,2 Mio. Le binaire `pure` actuel fait 27 929 304 octets (26,6 Mio, non signé).
- [x] **PRV-09 · MINOR — Lignes de code.** `README.md:33` et `CLAIMS.md:14` : 177 000 lignes et 775 fichiers. Mesuré : environ 174 000 lignes et 764 fichiers, tests compris.
  *Corrigé :* PR 6.

---

## 4. CI

Le workflow `ExoOS Audit` n'avait aucun succès sur ses 87 premières exécutions. Il est **vert sur `main`** depuis la PR 6.

- [x] **CI-01 · MAJOR · Exécuté — `cargo-check` :** `--locked` échoue car `.gitignore:3` exclut `Cargo.lock`. Seul celui de la racine est suivi.
  *Correction :* versionner les 5 manquants : `exo-boot/`, `libs/`, `libs/wayland-rs/`, `tests/exo-compliance/`, `userspace/`. Avec eux, toutes les étapes du job passent en local.
  *Corrigé :* PR 6.
- [x] **CI-02 · MAJOR · Exécuté — `cargo-deny` :** `cargo-deny-action@v1` (`audit.yml:46`) est trop ancienne pour lire `unmaintained = "all"`.
  *Correction :* passer à `@v2`, sans toucher à `deny.toml`. Avec `cargo-deny` 0.22.3 : tout est vert.
  *Corrigé :* PR 6, avec `cargo-deny` 0.22.2 épinglé par SHA-256.
- [x] **CI-03 · MINOR — Workflows inutiles.** `ethicalcheck.yml` (scanner d'API web) échoue à chaque push observé et `neuralegion.yml` reste en file d'attente. À supprimer.
  *Corrigé :* PR 6.
- [x] **CI-04 · MINOR —** `CLAIMS.md:47` présente `cargo-deny` comme « non installé localement » alors que le job échoue.
  *Corrigé :* PR 6.
- [x] **CI-05 · MAJOR · Exécuté — L'audit de sécurité QEMU (`make qemu-security-audit`) ne dépassait pas son premier palier.** Déjà le cas sur `main` à `6b31d19`. `S1` provoque quatre refus d'exécution dans un seul processus ; au troisième, `exo_shield` le met en quarantaine, comme prévu, et il ne pouvait plus se terminer (SEC-14). L'audit complet a ensuite montré un autre échec : `VAR-06` se fait tuer par `exo_shield` avant de vérifier que celui-ci survit.
  *Corrigé :* ces essais tournent dans des processus séparés, avec les mêmes vérifications. 26 paliers sur 26, à 1 et 3 cœurs. Le résumé n'annonce plus `S0=PASS` quand S0 est sauté.

- [x] **CI-06 · MAJOR · Exécuté — La CI ne lançait aucun test.** Un commit pouvait tout casser et rester vert.
  *Corrigé :* job `tests` de `audit.yml` : `scripts/verify_base.py --only host`, 18 suites. Une suite qui ne lance aucun test est un échec.
- [x] **CI-07 · MAJOR · Exécuté — Le contrat des appels système ne vérifiait plus rien.** Les numéros avaient déménagé dans `libs/exo-abi` : un test échouait sans que personne ne le lance, l'autre comparait deux listes vides.
  *Corrigé :* les tests lisent la vraie liste, et vérifient aussi celle de musl.
- [x] **CI-10 · MAJOR · Exécuté — Les bancs QEMU et Bochs ne tournaient que sur une machine.** Les premiers essais chez GitHub ont montré tout ce que cette machine avait sans le dire : outils, dépendances, fichiers d'une construction précédente. Et un vrai défaut du noyau (SYS-11).
  *Corrigé :* `bench.yml` les lance à chaque proposition, à partir d'un clone neuf.
- [x] **CI-09 · MAJOR · Vu — Un clone neuf ne se construisait pas.** Les constructions sont hors ligne, et rien ne téléchargeait les dépendances avant. *Trouvé par* le premier passage des bancs sur GitHub.
  *Corrigé :* `make fetch`, essayé avec un cache vide.
- [x] **CI-08 · MINOR · Exécuté — 29 écarts entre la documentation et le code** après les fusions (118 routes IPC au lieu de 122, TLS dit absent, serveurs oubliés).
  *Corrigé :* contrôle automatique `tools/check_docs_facts.py`, dans la CI.
---

## 5. Registre : points périmés ou inexacts

- [ ] **REG-01 — §3.2, taille d'ExoFS.** Hors tests, lignes vides et commentaires : environ 110 000 → **60 000** lignes depuis `351d3f19` (noyau entier : 216 000 → 167 000).
- [x] **REG-02 — §3.2, élagage.** `numa/`, `relation/`, `observability/`, `audit/` et `export/` sont déjà supprimés, comme l'ancien pipeline de récupération. `io/` n'existe plus. Du `fsck`, il ne reste que des drapeaux et constantes. « Sortir `export/` et `fsck` » n'a donc plus d'objet.
  *Corrigé :* `docs/ARCHITECTURE.md` en tient compte (PR 6).
- [ ] **REG-03 — §3.2, « dépendance circulaire » : argument en partie faux.** L'image de Kernel A est embarquée dans le binaire et n'est jamais mise en cache (`forge.rs:113-122`) ; le rechargement des pilotes est inactif (PHX-08). La vraie dépendance : 7 binaires de services lus depuis ExoFS avant la première bascule (`golden_mirror.rs:154`). La décision peut rester, sa justification est à réécrire, y compris dans `docs/ARCHITECTURE.md:53`.
- [ ] **REG-04 — §3.2, fusion `exofs/crypto` :** déjà commencée. `xchacha20`, `entropy` et `key_derivation` délèguent à `security/crypto`. Candidats à la suppression, sans référence par nom de module hors de `crypto/` (à confirmer) : `crypto_audit`, `crypto_shredding`, `key_rotation`, `object_key`, soit environ 2 200 lignes.
- [x] **REG-05 — §4.2, VT-d.** La table DMAR est lue en entier : unités (DRHD) et mémoire réservée par le micrologiciel (RMRR), ouverte au seul appareil concerné. La sortie du passthrough est faite (HW-02).
- [ ] **REG-06 — §4.1 et §6, phase 2.** La reprise par mise à mort existe maintenant (§1), donc l'injection externe sur l'image `pure` est démontrable. Annoncer ses limites dans la démo.
- [x] **REG-07 — §2, hygiène.** `CLAIMS.md` et la version `0.2.0` sont faits. À noter comme acquis.
  *Corrigé :* acquis.

---

## 6. Bare-metal (F10) : pièges à ajouter

- [x] **HW-01 · MAJOR · Lu — VT-d ne couvrait que les bus PCI 0 à 3.** *Déjà corrigé dans le code :* les tables des autres bus sont créées à la demande (`VTD_DYNAMIC_CONTEXT_BUSES`).
- [x] **HW-02 · MAJOR · Exécuté — « Refus par défaut » très permissif.** Tout périphérique de classe stockage, réseau, affichage, audio, pont, entrée ou USB pouvait lire et écrire toute la mémoire.
  *Corrigé :* aucun appareil n'est plus laissé libre (`drivers/iommu/confine.rs`). Chacun n'atteint que les pages de son pilote, et rien tant qu'aucun pilote ne l'a pris. Avant de changer de mains, il est arrêté : le micrologiciel peut l'avoir laissé au travail. S'il sort de ses pages, il est coupé, son pilote est arrêté, et le journal le dit.
  *Preuve :* l'appareil hostile `edu` essaie le noyau, la mémoire d'ExoPhoenix et une page rendue (essai F7) ; NVMe, SATA, USB, son et réseau fonctionnent enfermés.
  *Limite :* Intel VT-d seulement. Il n'y a pas de pilote AMD-Vi : sur une machine AMD, les appareils ne sont pas enfermés. Un appareil VirtIO sans `iommu_platform` passe à côté de l'IOMMU.
- [x] **HW-03 · MAJOR · Exécuté — Sans passthrough matériel (`ECAP.PT`), la traduction n'était jamais activée.** Seul `tes=0` dans le log le signalait.
  *Corrigé :* la traduction est toujours activée, elle n'a plus besoin de cette fonction. Essayé avec `pt=off`.
- [x] **HW-23 · MINOR · Exécuté — Trois pilotes demandaient de la mémoire dans le mauvais sens.** USB, son et disques demandaient `0` en croyant dire « dans les deux sens » ; `0` veut dire « l'appareil ne fait que lire ». Sans effet tant que tout était permis ; une fois enfermé, le contrôleur USB était coupé à sa première écriture.
  *Corrigé :* les sens ont des noms dans l'ABI (`DMA_TO_DEVICE`, `DMA_FROM_DEVICE`, `DMA_BOTH_WAYS`), et les pilotes les utilisent.
- [x] **HW-04 · MAJOR · Exécuté — La SSR (`0x0100_0000`) n'était pas réservée auprès de l'UEFI.**
  *Corrigé :* `exo-boot` réserve toute la zone du noyau, SSR comprise (1 à 95 Mio), ou refuse de démarrer en nommant ce que le firmware y garde.
- [x] **HW-05 · MAJOR — La checklist demande l'impossible.** `BM-04` exige un FLR PCIe sur `e1000`, or le pilote ne reconnaît que `0x100E` (82540EM), une carte PCI classique sans FLR. Une carte « VirtIO » physique (`:14`) n'est pas non plus un choix réaliste.
  *Correction :* décider entre F10 sans réseau et une carte PCIe documentée (par exemple i210 ou 82574L, à valider).
  *Corrigé :* la nouvelle checklist (`docs/HARDWARE_COMPATIBILITY.md`, PR 6) vise le NVMe et une seule carte réseau documentée. Le choix de la carte reste ouvert (question 2).
- [x] **HW-06 · MAJOR · Exécuté — Le noyau ne démarrait pas si le firmware laissait le mode x2APIC actif.** Plus grave que prévu : `#GP` dès l'initialisation de l'APIC, avant même la question de l'horloge.
  *Corrigé :* tous les accès à l'APIC local passent par les MSR dans ce mode (`local_apic.rs`, `exonmi.rs`), et chaque cœur adopte le mode du premier. Vérifié sous QEMU 10.2.1 TCG, 4 cœurs, jusqu'au shell.
  *Limite :* les interruptions entre cœurs visent des identifiants sur 8 bits, donc 255 au plus.
- [x] **HW-07 · CRITICAL · Exécuté — Le noyau plantait au démarrage sur un processeur avec CET.** `#GP` à l'activation, dans Bochs 3.0 (modèle Tiger Lake) ; le même noyau démarre sur un modèle sans CET. La checklist F10 demandait justement un tel processeur.
  *Corrigé :* CET reste éteint (`KERNEL_CET_READY = false`, `exocage.rs`), le démarrage le signale et les documents publics ne le présentent plus comme actif.
- [ ] **HW-08 · MAJOR · Lu — CET n'est pas réellement pris en charge.** Il manque une pile fantôme valide avant l'activation, `SETSSBSY`/`CLRSSBSY` à l'entrée et à la sortie des appels système, le changement de pile fantôme entre tâches, la table des piles d'interruption, `ENDBR64` et `IA32_PL3_SSP` par thread. La reprise après blocage devra aussi corriger la pile fantôme.

- [x] **HW-09 · MAJOR · Exécuté — Le noyau ne trouvait sa racine que sur un disque VirtIO ou IDE.** Avec un disque NVMe ou SATA, les fichiers étaient perdus au redémarrage.
  *Corrigé :* accès NVMe et SATA dans `exofs_hal`, essayés avec coupures de courant, disque en panne, bascule ExoPhoenix et `exo-boot`. La signature de la racine reste à faire (SEC-05).
- [x] **MEM-02 · CRITICAL · Exécuté — Un programme pouvait arrêter la machine en créant des processus.** Trois tables de taille fixe, communes à tous : 128 minuteries, 512 tâches prêtes, 4 096 grosses allocations du noyau. Une fois pleines, les services tournaient dans le vide, une tâche était perdue, ou le noyau s'arrêtait.
  *Corrigé :* chaque file a la place de tous les fils possibles, et leur nombre est limité selon la mémoire (`max_threads`, `process/oom.rs`). Attaque VAR-25.
- [x] **MEM-03 · MAJOR · Exécuté — Quand la mémoire manquait, le premier venu mourait**, pas celui qui avait tout pris.
  *Corrigé :* le programme qui en tient le plus meurt, un service seulement s'il en tient huit fois plus. Le noyau garde 1/64 de la mémoire. Attaque VAR-23.
- [x] **MEM-04 · MAJOR · Exécuté — La mémoire d'un programme mort restait prise** jusqu'à ce que son parent demande son code de sortie.
  *Corrigé :* rendue dès la mort (`release_memory`). Attaque VAR-24.
- [x] **MEM-05 · CRITICAL · Exécuté — `init` pouvait boucler sans fin, interruptions coupées**, s'il recevait un signal pendant un `vfork`. ExoPhoenix arrêtait alors la machine.
  *Corrigé :* `wait_for_vfork_completion` attend vraiment.
- [x] **MEM-06 · MAJOR · Lu — Chaque libération de mémoire du noyau parcourait une table de 4 096 cases.** *Corrigé avec MEM-02 :* une marque dans le descripteur de la page.
- [x] **HW-13 · CRITICAL · Lu — ExoFS pouvait écrire sur le disque d'un autre système.** Un disque sans volume ExoFS était pris pour un disque neuf.
  *Corrigé :* seul un disque ExoFS est utilisé, ou un disque vide s'il n'y a rien d'autre (`exofs_hal/root_disk.rs`).
- [x] **HW-14 · MAJOR · Lu — Sur un disque IDE, `sync` ne vidait pas le cache et ne signalait pas les erreurs.** Sans aucun disque IDE, le démarrage pouvait attendre près d'une minute.
  *Corrigé :* `exofs_hal/ata_pio.rs`.
- [x] **HW-22 · MAJOR · Vu — Aucune clé USB n'était lue.**
  *Corrigé :* FAT12, FAT16, FAT32 et exFAT, en lecture et en écriture, dans `/mnt/usb`, `/mnt/usb2`… Le noyau ne lit jamais
  le contenu d'une clé : `usb_server` s'en charge, et le noyau lui passe des chemins et des octets. Rien ne s'exécute
  depuis une clé ; seul `root` y écrit. Jugé par `fsck` et `mtools` de Linux : clé arrachée en pleine copie, deux clés,
  mort du pilote, bascule ExoPhoenix, clé verrouillée, clé piégée (12 000 images abîmées). *Limites :* une clé arrachée
  dans la seconde qui suit une écriture perd ce fichier, pas les autres ; ni NTFS ni ext4 ; aucune vraie clé essayée.
- [x] **HW-15 · MAJOR · Vu — Sur un PC sans prise PS/2, aucune touche n'arrivait, et le processeur était pris à 100 %.**
  `usb_server` démarrait le contrôleur sans chercher d'appareil. Le pilote PS/2, lui, lisait sans fin un contrôleur
  absent (0xFF veut dire « une touche est là »).
  *Corrigé :* claviers, souris et concentrateurs xHCI ; le pilote PS/2 reconnaît l'absence. Vérifié sous QEMU (deux
  contrôleurs, 40 mauvais contacts, touche enfoncée au débranchement, mort du pilote, bascule) et sous Bochs, qui a montré
  deux erreurs que QEMU laisse passer : courant des ports non remis, bits réservés écrits. `scripts/qemu/run_usb_check.py`.
- [x] **HW-16 · MAJOR · Vu — Les interruptions des cartes réseau n'arrivaient à personne.** Le noyau les envoyait à un
  canal privé que le pilote n'écoute pas : le réseau ne marchait que parce que le pilote regarde toutes les 4 ms. Et un
  pilote redémarré ne pouvait plus acquitter : sa ligne restait masquée.
  *Corrigé :* `irq/routing.rs`, `IpcEndpoint::address`. Test `a_driver_started_again_gets_its_interrupts`.
- [x] **HW-17 · CRITICAL · Vu — `exo-boot` écrasait l'entrée de démarrage n° 1 de la machine**, quel que soit le système qu'elle lançait, par une entrée qui ne marchait pas. Au redémarrage suivant, le micrologiciel ne trouvait plus rien.
  *Corrigé :* `exo-boot` ne touche plus aux entrées de démarrage.
- [x] **MEM-07 · CRITICAL · Exécuté — Après un `fork`, le noyau effaçait des données.** Quand il écrivait dans une page encore partagée (`read`, `wait4`, signal), il la remplaçait par une page de zéros au lieu de la copier. Un serveur qui ne démarrait pas suffisait à tuer `init`.
  *Corrigé :* jamais de page neuve sur une page présente (`fault/handler.rs`). Attaque VAR-26, réussie sur l'ancien noyau.
- [x] **MEM-08 · MAJOR · Exécuté — Un signal écrasait jusqu'à 128 octets du programme interrompu**, la « zone rouge » que la norme réserve sous la pile.
  *Corrigé :* `signal/handler.rs`. Attaque VAR-27.
- [x] **SYS-01 · MAJOR · Vu — `/dev/null` n'existait pas**, ni `/dev/zero`, `/dev/full` ou `/dev/urandom`. `cat` du shell ne lisait qu'un fichier, `grep -q` était ignoré, `sleep 3` durait 3 millisecondes.
  *Corrigé :* `special/devices.rs`, et commandes comparées à celles de Linux (`coreutils/src/filters.rs`).
- [x] **SYS-02 · MAJOR · Lu — Après `ppoll` ou `epoll_pwait` avec un masque, le signal attendu n'était pas traité.** Le masque revenait avant le traitement.
  *Corrigé :* `process/signal/wait.rs`, avec `sigsuspend`, `sigtimedwait`, `timerfd`, `signalfd`, `pidfd`, `alarm`, `setitimer`, `timer_create` et `clock_settime`. Attaque VAR-29 : 64 minuteries d'une nanoseconde, numéro de processus réutilisé, mauvais pointeurs.
- [x] **HW-18 · MAJOR · Vu — `poweroff` et `reboot` ne marchaient pas** (« errno -1 ») : seul `init` peut arrêter la machine, et le shell le demandait lui-même. `kill 1` bloquait tout sans rien éteindre. Et les valeurs ACPI étaient écrites en dur pour QEMU : 0, là où beaucoup de PC attendent 7.
  *Corrigé :* un signal à `init`, qui arrête les serveurs puis demande au noyau de tout enregistrer. Les valeurs viennent des tables de la machine (`acpi/sleep.rs`). *Reste :* `_PTS` n'est pas appelé, et aucun PC réel n'a été essayé.
- [x] **LOG-01 · MAJOR · Lu — Rien ne restait d'une panne après le redémarrage.**
  *Corrigé :* `/var/log/system.log` (`kernel/src/journal.rs`) garde les messages du noyau et des serveurs, et dit au démarrage si la machine s'est mal arrêtée. Ce qui est tapé à la console n'y va jamais. Les deux dernières secondes avant une panne manquent.
- [x] **SEC-17 · CRITICAL · Vu — Un programme pouvait faire lire au noyau ses propres données à l'adresse de son choix.** Treize exceptions entraient dans le noyau sans couper les interruptions. Si l'horloge sonnait à cet instant précis, avant l'échange du registre GS, le noyau prenait la page du programme pour la sienne. Seul SMAP transformait cela en arrêt de la machine. Présent aussi avec un seul cœur, et depuis longtemps.
  *Corrigé :* toutes les exceptions coupent les interruptions (`idt.rs`). Attaque VAR-31 : elle arrête l'ancien noyau en quelques secondes, à un ou quatre cœurs.
- [x] **SEC-18 · MAJOR · Lu — Le même instant existait pour une NMI**, que rien ne coupe. Un programme ne peut pas en provoquer : ExoPhoenix n'en envoie qu'à un cœur bloqué depuis 10 s.
  *Corrigé :* l'entrée d'une NMI regarde elle-même les registres GS et CR3, et remet ce qu'elle a trouvé (`exceptions/stubs.rs`). L'instruction `wrgsbase`, qui permettrait à un programme de la tromper, est coupée sur chaque cœur.
- [x] **SEC-23 · CRITICAL · Exécuté — N'importe quel programme pouvait remplacer le noyau par sa propre mémoire.** Le noyau vivait aux adresses basses (1 à 95 Mio), dans la moitié réservée aux programmes. Un `mmap` à adresse imposée y posait les pages du programme : la machine se figeait à l'appel suivant, et un programme malveillant pouvait sans doute y faire exécuter son code par le noyau.
  *Corrigé :* le noyau est dans la moitié haute, et plus rien de lui n'est dans celle des programmes (`arch/x86_64/boot/high_half.rs`). Test : `VAR-36`, qui fige l'ancien noyau ; il prend toutes les anciennes places du noyau, puis essaie de lire, d'écrire et d'exécuter 31 endroits de la moitié haute.
- [x] **SEC-24 · MAJOR · Exécuté — La protection contre Meltdown (KPTI) ne cachait pas le noyau.** La table des programmes contenait tout le noyau, puisqu'il était dans leur moitié. Cela masquait trois erreurs : la table des segments, la fin de la pile et la pile des fils suivants n'y étaient pas.
  *Corrigé :* une zone d'entrée commune (code d'entrée, tables du processeur, dernière page des piles d'interruption), et pour chaque fil sa table avec la dernière page de sa pile, faite à sa création et rendue à sa fin (`kpti_split.rs`). Avant, chaque programme perdait une page de mémoire en se terminant, et un manque de mémoire en plein changement de tâche arrêtait la machine. Test : `run_kernel_place_check.py` lit les tables de l'extérieur, dans l'émulateur.
- [x] **SEC-25 · MAJOR · Lu — L'adresse aléatoire du noyau (KASLR) était annoncée, mais factice.** `kaslr.rs` tirait un nombre au sort et ne déplaçait rien ; `exo-boot` savait déplacer un noyau, mais pas celui-ci.
  *Corrigé :* le noyau se déplace lui-même au démarrage, avec GRUB comme avec `exo-boot` : 260 000 places possibles, tirées avec le générateur du processeur et celui du micrologiciel. Le code et les constantes ne peuvent plus être modifiés, le reste ne peut pas être exécuté, y compris pour les tâches du noyau. ExoPhoenix vérifie et répare le code à sa nouvelle place. Le code mort a été retiré.
  *Limite :* sans générateur de nombres (processeur d'avant 2012, démarrage par GRUB), la place ne dépend que de l'horloge depuis l'allumage.
- [x] **HW-25 · MAJOR · Vu — Aucune carte réseau de Realtek n'était reconnue**, alors que beaucoup de PC en ont une.
  *Corrigé :* pilote pour la RTL8139C+ et les cartes gigabit RTL8168, RTL8111 et RTL8169 (`drivers/network/realtek`), dans le même processus que les cartes Intel. Essais : `run_network_check.py` et `run_link_check.py` avec la carte de QEMU (TLS, politique, pilote tué, 8 Mio dans chaque sens), et 6 tests contre une fausse carte.
  *Limite :* QEMU n'a que la RTL8139C+. Le mécanisme des paquets est le même, mais ce qui est propre aux cartes gigabit (réveil du câble, version de la puce) n'a **jamais été essayé sur une vraie carte**. La RTL8125 (2,5 Gbit/s) n'est pas prise en charge.
- [x] **MEM-09 · CRITICAL · Exécuté — Un programme de plus de 256 Mio pouvait arrêter la machine avec un seul `fork`.** Les pages partagées étaient comptées dans une table de 65 536 cases. Une fois pleine, elle était relue en entier pour chaque page, interruptions coupées, jusqu'à ce qu'ExoPhoenix arrête la machine. Ses cases effacées ralentissaient aussi tout le système avec le temps.
  *Corrigé :* le compte est dans la fiche de chaque page (`cow/tracker.rs`) ; il y en a une par page, donc jamais de table pleine. Test : `VAR-37`, qui arrête l'ancien noyau.
- [x] **MEM-10 · MAJOR · Vu — La mémoire au-delà de 4 Gio n'était pas utilisée.** Un PC de 16 Gio n'en utilisait qu'environ 3.
  *Corrigé :* une seconde zone au-dessus de 4 Gio, et une fiche par page de mémoire réellement présente, sans plafond. Les programmes prennent d'abord la mémoire haute. Celle des pilotes vient toujours d'en dessous de 4 Gio, car plusieurs appareils n'écrivent pas plus haut. Banc : `run_memory_check.py` (512 Mio, 3 Gio, 6 Gio, 64 Gio).
- [x] **SEC-27 · CRITICAL · Exécuté — N'importe quel programme pouvait se glisser dans la conversation privée de deux autres.** Un socket local était un fichier du noyau, dont les 32 premiers octets disent qui est à l'autre bout. `pwrite`, `sendfile`, `copy_file_range`, `mmap` et `fallocate` ne vérifiaient pas qu'il s'agissait d'un fichier : un programme pouvait y écrire l'adresse d'un autre socket et parler à sa place. Présent dans `main`.
  *Corrigé :* un tube, un socket ou un `eventfd` n'est plus jamais lu ni écrit comme un fichier (`refuse_stream`), et ses octets ne sont plus dans les fichiers (IPC-02). Test : `VAR-39`, où l'attaque réussissait avant.
- [x] **IPC-01 · MAJOR · Mesuré — Chaque message entre deux cœurs attendait un battement d'horloge.** L'IPC réveillait un programme sans prévenir son cœur : endormi, il ne le voyait qu'au battement suivant. Une question à un serveur prenait 990 µs avec quatre cœurs, et 35 avec un seul. C'est aussi pourquoi l'envoi réseau plafonnait à un paquet par milliseconde (NET-18).
  *Corrigé :* un seul réveil pour tout le noyau, qui prévient toujours (`scheduler::timer::wake_thread`). Banc `ipc-speed`, dont l'horloge compte les instructions : même résultat sur tout ordinateur. L'ancien noyau y échoue.
- [x] **IPC-02 · MAJOR · Mesuré — Chaque octet dans un tube ou un socket local recopiait deux fois tout ce qui attendait**, dans le cache des fichiers, et réveillait tous les programmes en attente de quoi que ce soit.
  *Corrigé :* une file d'octets en mémoire (`special/byte_queue.rs`), et un réveil pour ceux que l'événement concerne. Avec MEM-15 : 152 → 17 µs pour un octet entre deux programmes, 171 → 5 µs dans un tube.
- [x] **IPC-03 · MAJOR · Exécuté — `splice` perdait des octets** quand la destination était presque pleine, et une ligne de moins de 4 Kio pouvait être coupée en deux dans un tube presque plein, puis mélangée à celle d'un autre programme.
  *Corrigé :* rien ne quitte la source avant d'avoir sa place, et une petite ligne passe entière ou attend. `fstat` dit aussi qu'un tube est un tube. Test : `VAR-39`.
- [x] **MEM-15 · MAJOR · Mesuré — Chaque libération de mémoire du noyau relisait tous les objets libres de sa page**, jusqu'à 500, pour voir si l'objet n'y était pas déjà. C'était la moitié du travail d'un échange entre deux programmes.
  *Corrigé :* un bit par objet, libre ou pris (`slub.rs`). Une double libération est toujours refusée. Tests : `every_object_has_one_owner_at_a_time`, `a_second_free_is_refused`.
- [x] **CPU-09 · MINOR · Mesuré — L'audit lisait 64 cases de règles à chaque appel système**, pour deux règles. *Corrigé :* il s'arrête à la dernière. Test contre la définition : `no_rule_is_forgotten`.
- [x] **NET-19 · MAJOR · Lu + mesuré — Le serveur réseau faisait tout son ménage avant de répondre**, et demandait l'heure pour chaque paquet. Son horloge avançait aussi à chaque message : sur une machine occupée, une connexion était abandonnée après 500 messages au lieu de 10 secondes.
  *Corrigé :* il répond d'abord, lit l'heure une fois par message, et compte en vraies millisecondes. Avec IPC-01 : 990 → 15 µs par question, et TCP dans la machine de 7 à 46 Mio/s.
- [x] **NET-20 · MAJOR · Mesuré — Rien ne prévenait un programme que ses données étaient arrivées.** Il redemandait au serveur réseau toutes les 2 ms, et à chaque événement de la machine : jusqu'à 2 ms de retard par réponse, et 500 questions par seconde pour ne rien faire. Il notait aussi l'état des événements après sa question : ce qui arrivait entre les deux était raté.
  *Corrigé :* le serveur retient les sockets que l'on attend (`watched.rs`) et prévient le noyau (`SYS_NET_READY`, réservé à ce serveur). Seuls les programmes concernés se réveillent, en 0,1 à 0,3 ms de travail. Sans nouvelle, ils regardent encore toutes les 100 ms. Banc `ipc-speed` : huit façons d'attendre (`accept`, `read`, `poll`, `epoll`, deux lecteurs, place pour écrire, fin, UDP). Attaque : `VAR-40`.
- [x] **NET-21 · MAJOR · Mesuré — Dans la machine, une petite écriture attendait 10 ms.** Une question envoyée en deux morceaux (l'en-tête, puis le reste) prenait 11,9 ms : le second attendait un accusé de réception que l'autre côté retardait exprès.
  *Corrigé :* à l'intérieur de la machine, l'accusé part tout de suite : 0,3 ms. Les paquets y font 16 Kio au lieu de 2, ne sont plus recopiés, et leur somme de contrôle TCP n'est plus calculée : ils ne passent sur aucun câble. TCP dans la machine : 46 → 170 Mio/s ; par morceaux de 1 Kio, 17 au lieu de 18.
- [x] **CPU-10 · MAJOR · Mesuré — Un programme pouvait perdre sa place deux fois, et attendre 1 à 2 ms pour rien.** Celui qui réveille un autre sur son propre cœur reçoit la marque « cède ta place ». S'il s'endormait avant de l'avoir lue, elle restait, et il cédait encore sa place dès son retour. De même, le signal envoyé à un autre cœur marquait le programme qui s'y trouvait à l'arrivée, même si ce n'était plus celui que l'on visait.
  *Corrigé :* la marque s'efface quand un programme quitte le cœur, et le signal ne fait que la relire. Trouvé en enregistrant chaque changement de programme pendant une question lente.
- [x] **IPC-04 · MINOR · Mesuré — Poser une question à un serveur réveillait toujours un autre cœur.** Le programme s'endort pourtant jusqu'à la réponse.
  *Corrigé :* si son cœur est libre, le serveur vient y répondre (`bring_here`), et un serveur finit son travail avant que le programme réveillé reprenne la main (`takes_over`). En temps réel dans l'émulateur, avec quatre cœurs : 450 → 290 µs. Attaques : `VAR-40` (huit programmes, trente tués en pleine question) et, dans `ipc-speed`, neuf programmes qui gardent les cœurs et questionnent le même serveur : 90 % des réponses sous 50 µs.
- [x] **CPU-11 · MINOR · Mesuré — Chaque fin de programme relisait plusieurs fois 32 768 places**, pour trouver un enfant parmi quelques dizaines de programmes : 0,4 ms.
  *Corrigé :* un bit par place (`core/registry.rs`). Test contre un ensemble : `the_map_says_which_slots_are_taken`.
- [x] **NET-22 · MAJOR · Mesuré — Chaque lecture, écriture ou `poll` d'une connexion TCP était un message au serveur réseau**, et chaque octet était copié huit fois d'un programme à l'autre.
  *Corrigé :* le noyau copie lui-même les octets dans la mémoire de la connexion, chez le serveur ; les deux n'échangent plus que des compteurs (`exo_wire::link`). TCP dans la machine : 173 → 358 Mio/s, par morceaux de 1 Kio : 17 → 70, question en deux morceaux : 313 → 87 µs (banc `ipc-speed`). Aucun programme ne voit cette mémoire, et le noyau ne croit aucun compteur. Essais : deux vrais fils l'un contre l'autre sur la file de la pile TCP (24 Mio dans chaque sens), et une place reprise 60 000 fois pendant qu'un lecteur ne s'arrête jamais ; abîmer le protocole exprès fait échouer ces essais. Attaques : `VAR-41`.
- [x] **SEC-28 · MAJOR · Exécuté — Un programme privé de réseau pouvait encore envoyer**, par une connexion héritée de son parent. Seuls les droits de celui qui avait ouvert la connexion étaient regardés. *Corrigé :* ceux de l'expéditeur aussi. Test : `VAR-41`, qui l'a trouvé.
- [x] **NET-23 · MINOR · Lu — Une écriture bloquante s'arrêtait avant la fin** quand la file était pleine, au lieu d'attendre comme ailleurs. *Corrigé.* Un délai (`SO_SNDTIMEO`) ou un signal l'arrête toujours. Test : `VAR-41`.
- [x] **CPU-12 · MAJOR · Lu — Un programme restait sur son cœur, même s'il y attendait et qu'un autre ne faisait rien.** `sched_setaffinity` répondait oui sans rien faire, ou non. *Corrigé :* un programme change de cœur en se réveillant, ou pendant qu'il attend, et un ordre est suivi (`smp/placement.rs`). L'ancien équilibreur, jamais appelé, est retiré. Attaques : `VAR-42` (deux programmes en plein calcul déplacés sans arrêt, deux autres pendant qu'ils s'attendent).
- [x] **CPU-14 · MINOR · Mesuré — Un programme qui se réveille pouvait attendre 1 à 2 ms derrière une boucle**, pour quelques microsecondes d'écart de tour. L'avance donnée à un dormeur dépendait aussi du nombre de ceux qui attendaient déjà : 3 ms pour le premier réveillé, 1,5 pour le deuxième.
  *Corrigé :* la même avance pour tous, et celui qui se réveille passe d'abord s'il n'a pas pris plus d'une milliseconde sur les autres. Personne n'y gagne de temps : `waking_all_the_time_gives_no_more_time`. Trouvé en enregistrant chaque changement de programme pendant une question lente.
- [x] **NET-24 · MAJOR · Mesuré — Chaque petite rafale de paquets coûtait cinq messages** entre le pilote de la carte et le serveur réseau, qui passait un tiers de son temps à les attendre et occupait à lui seul un cœur entier.
  *Corrigé :* un seul message porte les paquets et les tampons rendus, dans les deux sens (`PacketsMsg`), et le serveur vide sa boîte avant de travailler. Dans l'émulateur, contre Linux, carte virtuelle : 35 → 54 à 74 Mio/s reçus et 52 à 54 envoyés.
- [x] **NET-25 · MAJOR · Mesuré — Le pilote des cartes Intel attendait en tournant à vide la fin de chaque envoi**, puis envoyait un message par paquet. *Corrigé :* il confie à la carte tous les paquets d'un message, et reprend les tampons plus tard. Envoi : 10 → 55 Mio/s, réception : 29 → 66 à 71.
- [x] **NET-26 · MAJOR · Lu — Le pilote des cartes Realtek jetait les paquets** qui n'avaient pas de place dans son anneau de 64. *Corrigé :* ils attendent leur tour. Envoi : 11 → 22 à 40 Mio/s, réception : 9 → 13 à 29.
- [x] **NET-27 · MAJOR · Mesuré — De petits tampons plafonnaient tout ce qui vient de loin** : 12 Mio/s reçus et 6 envoyés à 20 ms, quatre fois moins à 80 ms.
  *Corrigé :* les huit premières connexions vers d'autres machines ont 4 Mio en réception et 2 en envoi, rendus à la machine à la fin (`places.rs`) ; les autres, 256 Kio dans chaque sens. À 20 ms : 9,5 → 24 à 33 reçus, 4,9 → 38 à 41 envoyés. À 80 ms : 2,8 → 13 à 18 et 1,4 → 13. Essai : douze connexions à la fois, comparées octet par octet, et la mémoire d'après (`run_link_check.py`).
- [x] **NET-28 · MAJOR · Mesuré — Quelques paquets perdus arrêtaient presque un envoi.** `smoltcp` réparait une perte par aller-retour, attendait une seconde, puis renvoyait tout, et ces doublons passaient pour d'autres pertes.
  *Corrigé :* la bibliothèque est dans le dépôt (`libs/vendors/smoltcp`, changements dans `EXO-OS.md`) et répare toutes les pertes à la fois, avec ce que l'autre côté dit avoir reçu (RFC 6675) ; CUBIC, comme Linux. À 20 ms, contre Linux, un paquet perdu sur mille : 1,6 → 11,3 Mio/s envoyés, et cinq sur mille : 0,3 → 1,3 (médianes de dix essais). Ses 673 essais passent sans changement. Épreuves : lien simulé avec pertes, désordre, doublons et routeur plein (`far_and_lossy.rs`), et une machine qui ment sur ce qu'elle a reçu, comme dans CVE-2019-11477 (`lying_peer.rs`).
- [x] **SEC-30 · MINOR · Lu — Le serveur réseau croyait n'importe quel service qui se disait pilote de la carte**, et reprenait n'importe quel tampon. *Corrigé :* seul le processus à qui il a donné les tampons est écouté, et seulement pour ceux qu'il a. Test : `a_driver_only_gives_back_what_it_has`.
- [x] **CPU-13 · MAJOR · Mesuré — Quatre cœurs ne faisaient pas plus d'appels système qu'un seul.** Tout se passait sous le verrou du noyau, dont le contrôle et le journal de chaque appel : 600 instructions sur 840 pour un petit appel.
  *Corrigé :* ce travail se fait hors du verrou, et l'horloge, `getcpu` et les identités n'en ont plus besoin. En temps réel dans l'émulateur, un petit appel passe de 28 à 16 µs, et trois programmes en font 2,1 fois plus qu'un seul, au lieu de 1,1. Mesure : `exo-compliance-runner --sec-helper scaling`. Attaques : `VAR-43` (adresses fausses, mémoire retirée ou copiée pendant l'appel, signaux, refus au milieu d'appels permis).
- [x] **CPU-15 · MAJOR · Mesuré — Les fautes de page, les fichiers et les messages passaient un cœur à la fois.** Trois programmes qui demandaient de la mémoire allaient parfois moins vite qu'un seul.
  *Corrigé :* le verrou du noyau peut être partagé (`kernel_lock::share`). Les opérations relues une à une y sont à plusieurs ; tout le reste y est seul, comme avant. Une opération qui doit attendre redevient seule avant de s'endormir (`be_alone`). Liste : `arch/x86_64/together.rs` et `syscall/together`. En temps réel dans l'émulateur, trois programmes font ensemble, comparés à un seul : × 2,2 pour des pages neuves (0,9 avant), × 2,1 pour lire un fichier (1,0), × 1,4 pour l'écrire (0,8), × 2,5 par un tube (1,5), × 2,2 par un socket local (1,5). Mesure : `exo-compliance-runner --sec-helper scaling`. Attaques : `VAR-44`.
  *Limite :* passer d'un programme à l'autre, créer ou finir un programme, ouvrir un fichier, lire ou écrire sur le disque se font encore un cœur à la fois. Une page qui vient d'un fichier aussi.
- [x] **FS-35 · MINOR · Lu — `write` laissait la date d'un fichier comme elle était** : seuls son ouverture et `pwrite` la changeaient. *Corrigé.* Test : `VAR-44`.
- [x] **MEM-16 · MINOR · Mesuré — Chaque page rendue était recollée à ses voisines, puis redécoupée pour la demande suivante**, sous un verrou commun à tous les cœurs. *Corrigé :* chaque cœur garde jusqu'à 128 pages libres (`frame/pool.rs`). Elles comptent comme libres, et sont rendues quand la mémoire manque. Une page rendue deux fois est toujours refusée.
- [x] **MEM-17 · MINOR · Mesuré — Chaque faute de page recopiait 256 entrées de table** pour KPTI. *Corrigé :* une seule, celle de la page.
- [x] **FS-43 · CRITICAL · Exécuté — Les droits d'un fichier n'étaient respectés que par `open`.** Un programme sans aucun droit pouvait couper un fichier de `/etc` (`truncate` ne vérifiait rien), effacer, déplacer ou remplacer le fichier privé d'un autre, créer des liens dans `/bin`, et tout lire ou écrire par les appels propres à ExoFS (500 à 520). Les droits des répertoires n'étaient jamais regardés. 21 portes ouvertes sur 24.
  *Corrigé :* une seule fonction décide (`fs_bridge/rights.rs`), et toutes les portes la demandent : entrer dans un répertoire, y changer un nom, changer un contenu. Dans un répertoire commun comme `/tmp`, chacun n'efface que ses fichiers. Attaque : `VAR-46`, qui vérifie aussi ce qui doit rester possible.
  *Portée :* aujourd'hui presque tout tourne en `uid 0`, qui a tous les droits. La faille touchait les programmes qui les ont abandonnés.
- [x] **FS-44 · MAJOR · Exécuté — Les fichiers hérités par un `fork`, ou en route dans un socket, étaient à tout le monde.** Avec leur numéro dans la table du noyau, un inconnu pouvait lire leur empreinte, les rendre immuables ou lister un répertoire. *Corrigé :* les appels ExoFS passent par la table du programme, comme les autres. Attaque : `VAR-46`.
- [x] **SEC-31 · MAJOR · Lu + test unitaire — Les clés d'un programme restaient à son numéro après sa mort.** Le suivant à le recevoir pouvait s'en servir pendant 5 minutes, et pour toujours avec la clé du serveur HTTPS. Des programmes morts pouvaient aussi garder toutes les places.
  *Corrigé :* `crypto_server` connaît ses clients par un nom qui ne ressert jamais (`owners.rs`), et détruit les clés des morts et de ceux qu'`exo_shield` met en quarantaine. Test : `a_new_process_does_not_inherit_keys`.
- [x] **SEC-32 · MAJOR · Lu — ExoShield, le serveur crypto et les fichiers ne se parlaient pas.** ExoShield savait juger des événements de fichiers, mais le noyau n'en envoyait aucun. Un refus sur un fichier du système n'était pas noté comme les autres : le programme suivant au même numéro pouvait être puni. Et 256 événements sans importance suffisaient à cacher les vrais.
  *Corrigé :* refus de fichiers, programmes non signés et usage de la clé d'un autre arrivent à ExoShield par le noyau ; un processus n'a droit qu'à une part de la file. Tests : `noise_hides_nothing`, `VAR-38`.
- [x] **SEC-33 · MAJOR · Exécuté — La protection des piles du noyau n'était branchée à rien.** Le code existait, mais le compilateur ne posait aucun témoin. Avec une copie trop longue ajoutée exprès, le noyau sautait à l'adresse écrite par le programme.
  *Corrigé :* 975 fonctions ont un témoin, tiré au sort avant toute autre chose. La même copie arrête la tâche, et le système continue. Le banc `kernel-place` vérifie qu'ils sont là et changent à chaque démarrage. Coût : 1 à 3 %, repris ailleurs (CPU-16).
- [x] **CPU-16 · MINOR · Mesuré — Chaque appel système construisait un contexte de sécurité complet**, même pour un programme sans aucune restriction, et une page neuve relisait deux fois la même entrée de table. *Corrigé*, avec les mêmes décisions (test : `syscall_restriction_is_enforced`). Page neuve : 1 494 → 1 437 instructions, protection des piles comprise.
- [x] **SEC-34 · MINOR · Lu — 32 programmes lancés effaçaient la trace d'une attaque** dans ExoLedger. *Corrigé :* les refus ont leurs places, et un processus ne chasse que ses propres traces. Test : `noise_does_not_erase_the_traces`.
- [x] **SEC-35 · MINOR · Lu — Un serveur sans réponse du noyau croyait son client libre de tout**, et le journal prenait l'utilisateur 65536 pour `root`. *Corrigé.*
- [x] **MEM-18 · MAJOR · Mesuré — `madvise` répondait oui et ne faisait rien.** Un programme qui rendait 64 Mio les gardait, et y relisait ses anciennes données au lieu de zéros. Des promesses de sécurité étaient acceptées sans être tenues, comme effacer des clés après un `fork`.
  *Corrigé :* `MADV_DONTNEED` rend les pages tout de suite (`mmap/forget.rs`). Elles reviennent vides, ou relues depuis le programme. Les simples conseils restent sans effet, comme Linux le permet. Le reste est refusé (`EINVAL`), et un trou dans la zone est signalé (`ENOMEM`). Rendre une page coûte 5 µs dans l'émulateur, en demander une neuve 16 µs. Attaque : `VAR-45` (deux fils qui écrivent pendant qu'un troisième rend, `fork` des deux côtés, fichiers, zones sans droits, mauvaises adresses). Cinq noyaux cassés exprès sont tous vus.
  *Limite :* `mmap` privé d'un fichier est une copie faite une fois. Tant qu'elle n'a pas pu être modifiée, elle reste en mémoire ; sinon, `MADV_DONTNEED` est refusé au lieu de rendre le contenu du fichier.
- [x] **MEM-19 · MINOR · Mesuré — Un programme qui retirait une partie de lui-même (`munmap` de son code ou de ses données) en perdait les pages** pour toute la machine. *Corrigé.* Test : `VAR-45`.
- [x] **MEM-20 · MINOR · Mesuré — Réserver beaucoup d'adresses puis les libérer arrêtait la machine** : 2 s pour 512 Gio jamais utilisés, le noyau regardant chaque page. *Corrigé :* il saute les tables qui n'existent pas, pour `munmap`, `mprotect` et `madvise`. Test : `VAR-45`, 12 ms.
- [x] **FS-34 · MINOR · Mesuré — Lire un fichier copiait deux fois ses octets**, et l'écrire bloquait tous les autres fichiers pendant la copie. *Corrigé :* une copie, et hors du verrou du cache. Tests : `a_write_changes_its_bytes_and_no_other`, `writers_together_lose_nothing`, `what_is_added_at_the_end_is_never_covered`.
- [x] **SEC-29 · MINOR · Lu — L'audit ignorait les appels 550 et 551** (résolution de noms, sonnette du réseau), ajoutés après sa limite écrite en dur. *Corrigé :* la limite est celle de la table.
- [x] **MEM-11 · CRITICAL · Lu + test unitaire — Quand toute la mémoire était prise, le noyau pouvait donner deux fois la même page.** L'allocateur répondait « pas encore prêt » au lieu de « plein », et le noyau reprenait alors des pages à l'allocateur du démarrage, déjà données. La réserve du noyau rendait ce cas rare.
  *Corrigé :* il répond « plein ». Test : `a_small_machine_that_is_full_says_so`.
- [x] **MEM-12 · MINOR · Lu — Les blocs de 2 Mio et plus n'étaient pas alignés sur leur taille**, ce qu'exigent les grandes pages : la zone basse commençait à 1 Mio. *Corrigé :* elle commence à zéro.
- [x] **SEC-26 · MAJOR · Exécuté — Un programme innocent pouvait être puni pour un autre.** Les numéros de processus resservent après 32 768 programmes, mais `exo_shield` gardait pour toujours ce que l'ancien avait fait : le nouveau partait avec ses fautes, sa quarantaine ou son blocage réseau. Les 512 places de quarantaine n'étaient jamais rendues non plus. Trouvé en remplissant une machine de 6 Gio de processus.
  *Corrigé :* le noyau annonce à `exo_shield` la fin des processus qu'il connaît, et seulement de ceux-là, pour qu'une rafale de programmes ne noie pas son journal (`shield_feed::forget`). Test : `VAR-38`, qui fait le tour des numéros.
- [x] **HW-28 · CRITICAL · Exécuté — `exo-boot` refusait de démarrer un PC de plus de 4 Gio**, donc presque tous. Le micrologiciel le charge en mémoire haute, et ses tables de pages s'arrêtaient à 4 Gio : il s'arrêtait en disant « exo-boot charge au-delà de 4 Gio ». Présent dans `main`. Mes bancs n'avaient que 2 Gio.
  *Corrigé :* ses tables couvrent toute la mémoire, jusqu'à 512 Gio. Bancs : `verified-boot` et `verified-boot-nvme`, avec 6 Gio pour la clé USB et le disque NVMe.
- [x] **HW-27 · MAJOR · Mesuré — Le démarrage perdait environ 15 s par processeur** dans l'émulateur, et sans doute sur les PC Intel d'avant 2015. Le noyau lisait la fréquence du processeur dans une fiche CPUID (0x15) sans vérifier qu'elle existe ; un processeur Intel répond alors avec une autre fiche. La fréquence tombait à zéro, et « attendre 10 ms » faisait 100 millions de tours. La surveillance `exonmi` lisait la même fiche sans vérifier.
  *Corrigé :* une seule lecture, celle qui vérifie (`cpuid_nominal.rs`). Quatre processeurs démarrent en 3,6 s au lieu de 45.
- [x] **MEM-14 · MAJOR · Exécuté — Le noyau ne rendait jamais la mémoire de ses petits objets.** Après un moment avec des milliers de programmes, il gardait leurs pages vides : 33 Mio avec 2 Gio de mémoire, 102 Mio avec 6 Gio, plus jamais disponibles pour les programmes. Vu quand `VAR-25` a dépassé sa limite de 32 Mio.
  *Corrigé :* chaque taille d'objet garde 16 pages vides et rend les autres (`slub.rs`). Une page rendue est effacée, et une libération tardive dans cette page est refusée. Trois tests unitaires, et `VAR-25` avec la même limite.
- [x] **MEM-13 · MAJOR · Mesuré — Chaque programme lancé faisait perdre environ 250 octets pour toujours**, soit 9 Mio pour 33 000 programmes. La pile du noyau de chaque fil recevait des adresses neuves, et leurs tables de pages restaient.
  *Corrigé :* ces adresses resservent, une fois oubliées par tous les cœurs (`stack_ranges.rs`). Test : `VAR-38` mesure la mémoire après 32 768 programmes.
- [x] **CPU-08 · MAJOR · Mesuré — Chaque appel système parcourait une table de 1 024 cases.** Le journal d'audit y notait les appels en cours, et cherchait d'abord partout si le fil y était déjà. Un fil tué pendant un appel y laissait sa case pour toujours ; au-delà de 1 024, les appels se mélangeaient.
  *Corrigé :* ces informations restent sur la pile de l'appel (`AuditedCall`), et la table a disparu. Réception réseau : de 3,0 à 4,9 Mo/s, mesuré en alternance. Le test de la table (FIX-09) est remplacé par un test plus large : 3 000 appels en cours à la fois, chacun finit sous son nom.
- [x] **NET-18 · MAJOR · Vu — Chaque paquet envoyé coûtait un aller-retour entre deux processus.** L'envoi plafonnait à un paquet par milliseconde, quelle que soit la distance. Vu parce qu'un banc de la CI est passé sous son seuil.
  *Corrigé :* les paquets partent vers le pilote par 20, comme ceux qui arrivent, et la carte n'est prévenue qu'une fois. De 1,6 à 4,8 Mo/s, mesuré en alternance avec le même noyau.
- [x] **HW-26 · MINOR · Lu — Un pilote pouvait voir les registres d'une autre carte**, quand le micrologiciel en range deux dans la même page.
  *Corrigé :* le noyau refuse de donner une telle fenêtre (`has_registers_of_another`).
- [x] **PHX-20 · MINOR · Exécuté — Un processeur déclaré muet pendant une bascule pouvait répondre trop tard et effacer cette marque.** Le rapport de la bascule perdait alors l'information.
  *Corrigé :* seule la première réponse compte.
- [x] **HW-24 · MINOR · Exécuté — Chaque contrôleur d'interruptions était enregistré deux fois**, à la seconde lecture de la table ACPI.
  *Corrigé :* un contrôleur déjà connu est gardé tel quel.
- [x] **SEC-19 · MAJOR · Vu — N'importe quel programme pouvait recevoir les interruptions d'un appareil et obtenir de la mémoire DMA.** Le noyau ne demandait pas s'il était pilote.
  *Corrigé :* seul le pilote qui possède une carte reçoit la ligne de cette carte et de la mémoire DMA (`device_claims.rs`). Attaque VAR-32 : elle réussissait sur l'ancien noyau.
- [x] **SEC-20 · MAJOR · Vu — Les réglages de `/etc` n'étaient pas signés.** Qui peut écrire sur le disque pouvait remettre une ancienne politique réseau, bien signée, ou donner plus de droits aux programmes.
  *Corrigé :* les réglages qui décident de ce que les programmes peuvent faire sont dans la liste signée (`/etc/exo`, `/etc/exo-tls`, `/etc/exonet`, `/etc/exoshield`). Un fichier modifié ou ajouté n'est pas lu, même par un lien, et le journal le dit. Les autres (adresse IP, bureau) restent libres : ce sont des préférences.
- [x] **SEC-21 · MAJOR · Vu — Avec l'ISO GRUB, rien n'était vérifié.**
  *Corrigé en partie :* le noyau connaît la clé publique de celui qui l'a construit et vérifie lui-même le disque. *Limite :* GRUB ne vérifie toujours pas le noyau ; pour toute la chaîne, il faut `make uefi-image`. Essai : `run_signed_iso_check.py`.
- [x] **HW-21 · MAJOR · Lu — Exo-OS ne pouvait pas démarrer d'une clé USB sur un PC UEFI.** Le noyau ne sait pas lire une clé, et `exo-boot` ne lui donnait pas la racine.
  *Corrigé :* `exo-boot` copie la racine en mémoire. Les fichiers créés sont perdus à l'arrêt. Essai `usb-stick` de `run_verified_boot.py`.
- [x] **HW-20 · MAJOR · Vu — Un disque NVMe ou SATA très lent pouvait rendre le contenu d'un autre bloc, sans erreur.** Après deux abandons, la commande suivante utilisait la même page que l'ancienne, encore en cours.
  *Corrigé :* le disque est remis à zéro avant qu'on touche à cette page. Test : `a_command_given_up_never_touches_the_next_one`.
- [x] **CPU-06 · MAJOR · Vu — Tous les fils d'un programme restaient sur un seul cœur.**
  *Corrigé :* chaque fil va sur le cœur le moins occupé. Quand un fil change la mémoire du programme, les autres cœurs l'oublient avant que le noyau réponde (`tlb.rs`, `shootdown_user`). Les serveurs restent sur le premier cœur. Attaque VAR-33 : page retirée ou fermée pendant qu'un autre fil l'utilise, copie après `fork`, programme tué ou remplacé pendant que ses fils calculent. Un noyau saboté exprès est vu par ces attaques.
- [x] **CPU-07 · MAJOR · Vu — Un programme pouvait attendre des dizaines de secondes son premier tour.** Chaque cœur compte le temps depuis son propre départ, mais un nouveau programme y arrivait avec le compteur de son parent. Lancé par un programme ancien sur un cœur occupé par des programmes jeunes, il attendait que tous aient l'âge du parent. À l'inverse, un nouveau venu pouvait garder le cœur contre un programme resté longtemps seul.
  *Corrigé :* un nouveau programme part de l'horloge du cœur où il va (`enqueue_new`), et cette horloge suit le programme en cours (`follow_running`). Mesuré avec cinq occupants par cœur : 23,8 s avant, 0,03 s après. Ajouté à VAR-30. *Trouvé par* un essai long qui semblait bloqué une fois sur dix.
- [x] **SYS-04 · MAJOR · Vu — Un fil qui commettait une faute pouvait la refaire sans fin.** Le signal partait au premier fil du programme, qui n'y pouvait rien. Même effet pour un programme qui se ferme sa mémoire avec les clés de protection.
  *Corrigé :* le signal va au fil fautif ; s'il est bloqué ou ignoré, le programme meurt, comme sous Linux (`force_signal`).
- [x] **SYS-05 · MAJOR · Vu — `exo_shield` tuait un programme qui traite lui-même ses accès interdits.** Les machines virtuelles (Java, Go) en vivent.
  *Corrigé :* une faute traitée par le programme n'est plus comptée comme une attaque.
- [x] **SYS-06 · MAJOR · Vu — Dans le shell, une boucle en arrière-plan s'arrêtait après sa première commande.** Même chose pour `for … | commande`. Mon premier essai long n'était donc pas vraiment chargé : refait.
  *Corrigé :* `servers/exosh/src/shell.rs`, avec `kill %1`. Comparé au vrai `sh`.
- [x] **CPU-05 · CRITICAL · Vu — La machine se figeait pendant une bascule ExoPhoenix sous forte charge**, à plusieurs cœurs. Même cause que SEC-17 : un cœur interrompu pendant qu'il attendait le noyau s'attendait lui-même.
  *Trouvé par* un essai long : trois programmes en boucle, des bascules et VAR-30 ensemble. Aucun des 69 contrôles ne le montrait.
- [x] **CPU-01 · MAJOR · Vu — Tout tournait sur le premier cœur.** Les autres dormaient.
  *Corrigé :* chaque programme va sur le cœur le moins occupé et y reste (`scheduler/smp/placement.rs`). Un seul cœur à la fois est dans le noyau (`arch/x86_64/smp/kernel_lock.rs`), car le noyau a été écrit pour un seul. Trois calculs lancés ensemble : 131 s avant, 55 s après ou moins. Attaque VAR-30 : deux programmes qui se répondent sans appel système, 200 processus tués en plein calcul, un chemin modifié pendant que le noyau le lit.
- [x] **CPU-02 · MAJOR · Vu — Les autres cœurs n'avaient pas les protections du premier** (SMEP, SMAP, clés de protection, types de mémoire). Sans effet tant qu'ils ne faisaient rien.
  *Corrigé :* chaque cœur les active, et un cœur qui diffère du premier n'exécute aucun programme (`smp/ready.rs`).
- [x] **CPU-03 · MAJOR · Lu — `munmap` ne disait aux autres cœurs d'oublier qu'une partie des pages**, et une demande d'oubli pouvait être confirmée avant d'avoir été lue.
  *Corrigé :* `munmap_shootdown.rs`, `tlb.rs`.
- [x] **CPU-04 · CRITICAL · Vu — Une instruction interdite dans un programme bloquait le noyau 10 s.** Le noyau relisait sans fin une page fermée par SMAP pour écrire son message. `fixup.rs`, qui devait l'éviter, ne pouvait pas marcher.
  *Corrigé :* lecture par le chemin habituel, `fixup.rs` supprimé, et une page interdite au noyau est maintenant une faute immédiate.
- [x] **SYS-03 · MAJOR · Vu — `wait4` était interrompu par la mort d'un autre enfant.** Un signal ignoré ne doit rien interrompre.
  *Corrigé :* `is_discarded` dans `process/signal/delivery.rs`.
- [x] **HW-19 · MAJOR · Vu — Le premier cœur était occupé à 100 % sans rien faire** dès qu'une carte réseau partageait sa ligne d'interruption avec un disque lu par le noyau.
  *Corrigé :* au démarrage, aucune carte PCI ne peut interrompre ; sa ligne s'ouvre quand son pilote le demande et se referme quand il meurt.
- [x] **SYS-07 · CRITICAL · Vu — Tuer un programme qui avait une connexion ouverte pouvait arrêter la machine.** Le noyau le déclarait mort, puis fermait ses connexions. Fermer une connexion attend le serveur réseau : le mort s'endormait, se réveillait vivant, et le cœur s'arrêtait pour toujours, interruptions coupées. N'importe quel programme pouvait le provoquer.
  *Corrigé :* tout est fermé avant que le dernier fil soit déclaré mort (`lifecycle/exit.rs`). Attaque VAR-34 : elle fige l'ancien noyau dès le premier essai. *Trouvé par* le banc réseau, quand l'autre côté coupe pendant un envoi.
- [x] **SYS-08 · MAJOR · Vu — Un serveur qui mourait en traitant une demande faisait attendre 300 s celui qui demandait.** Et plusieurs serveurs, en cas d'erreur interne, tournaient en rond sans rien dire : `init` les croyait vivants.
  *Corrigé :* la mort du serveur est vue en 20 ms (`ipc/rpc/raw.rs`). Un serveur qui échoue écrit où et pourquoi, puis redémarre (`exo-srv-rt`).
- [x] **SYS-09 · MAJOR · Vu — Un programme lancé partait toujours du dossier `/`, et avec les droits par défaut.** Après `cd /tmp`, `/bin/mkdir a` créait `/a`. Le dossier courant était dans une table à part, jamais transmise ni nettoyée : un numéro de processus réutilisé héritait du dossier d'un mort.
  *Corrigé :* le dossier courant et l'`umask` sont dans le processus, copiés par `fork` (`fs_bridge/cwd.rs`). *Trouvé par* le banc des clés USB.
- [x] **SYS-11 · CRITICAL · Vu — Un signal abîmait deux registres du programme interrompu.** Au retour du gestionnaire, `rcx` contenait une adresse et `r11` des drapeaux. Tout programme qui reçoit des signaux (minuterie, enfant terminé, machine virtuelle Java ou Go) pouvait calculer faux ou planter, selon le compilateur. Trouvé par la CI : la même source, compilée là-bas, utilisait `rcx` au mauvais endroit.
  *Corrigé :* ce retour rend tous les registres (`IRETQ` au lieu de `SYSRETQ`). Test : `VAR-35`, qui surveille les 15 registres pendant 300 signaux et échoue en 3 avec l'ancien noyau. Un programme qui faute en boucle ne remplit plus le journal.
- [x] **SYS-10 · MAJOR · Vu — Les commandes de fichiers se trompaient sans le dire.** Les programmes ne gardaient que 32 arguments : `cp *.jpg dossier` avec 40 photos écrasait la 32ᵉ, prise pour la destination. `mkdir -p a/b` créait un dossier nommé `-p`. `cp a a` vidait `a`. `rm '*'` effaçait tout. Aucune copie de dossier.
  *Corrigé :* une seule version de `cp`, `mv`, `mkdir`, `rm` et `rmdir` (`coreutils`, `cmds/files.rs`), avec dossiers, plusieurs sources et changement de disque ; une option inconnue est refusée. Celles du shell sont retirées.
- [x] **NET-11 · MAJOR — Pas d'IPv6.** `AF_INET6` était refusé : rien ne marchait sur un réseau qui n'a que lui.
  *Corrigé :* adresses et routeurs trouvés seuls, sans jamais montrer le numéro de la carte ; noms, TLS, politique signée, shell et bibliothèque standard Rust. Essayé contre un vrai noyau Linux, avec un voisin qui envoie tout ce qui est faux (`run_ipv6_check.py`). *Limites :* pas de fragments en IPv6, pas de DHCPv6.
- [x] **NET-12 · MAJOR · Lu — Une socket UDP connectée acceptait les paquets de n'importe qui.** Un inconnu pouvait répondre à la place du serveur choisi, à un programme qui se fiait à la connexion.
  *Corrigé :* elle n'entend que son correspondant. Test : `t5_inet6`.
- [x] **NET-13 · MAJOR · Lu — Le noyau écrivait une adresse de 16 octets sans regarder la place annoncée** par le programme (`recvfrom`, `accept`, `getsockname`) : ses variables voisines étaient écrasées.
  *Corrigé :* jamais plus que la place, et la vraie taille est rendue. Test : `t5_inet6`.
- [x] **NET-14 · MAJOR · Lu — `sendmsg` et `writev` coupaient un message UDP** en autant de paquets que de morceaux, et `recvmsg` en mélangeait plusieurs.
  *Corrigé :* un appel, un paquet. Test : `t5_inet6`.
- [x] **NET-16 · MAJOR · Vu — Un service UDP n'entendait qu'un côté :** les programmes de la machine ou le réseau, selon le dernier à qui il avait parlé.
  *Corrigé :* un message local est remis directement à la socket, qui reste aussi sur le réseau (`smoltcp_iface/local.rs`). Deux programmes peuvent avoir le même port, l'un en IPv4, l'autre en IPv6 seulement (`domains.rs`).
- [x] **NET-17 · MAJOR · Vu — Un message UDP plus grand que la place prévue était perdu en entier**, et le programme attendait sans fin.
  *Corrigé :* il est coupé, comme partout. Un programme ne peut plus non plus envoyer d'autres messages ICMP qu'un écho : les autres détournent les paquets des voisins.
- [x] **NET-15 · MAJOR · Lu — Un paquet venu du câble pouvait se dire envoyé par `127.0.0.1`,** l'adresse à qui les programmes locaux font confiance.
  *Corrigé :* `martian.rs` jette ces paquets, et leurs équivalents en IPv6.
- [x] **NET-06 · CRITICAL · Vu — N'importe quel serveur contacté pouvait éteindre le réseau.** Un octet envoyé après la fin de la fenêtre annoncée suffisait : la bibliothèque TCP l'acceptait, puis s'arrêtait sur une soustraction.
  *Corrigé :* `smoltcp` 0.14. `tests/tcp_window.rs` reproduit le cas exact et échoue avec l'ancienne version. Le banc `link` a maintenant un correspondant qui ne respecte aucune règle (`hostile_peer.py`).
- [x] **NET-07 · CRITICAL · Vu — La fin de ce qu'un programme envoyait était perdue** sur un lien lent, s'il fermait la connexion juste après. Il croyait avoir tout envoyé.
  *Corrigé :* une connexion fermée continue jusqu'à ce que l'autre côté ait tout reçu (`smoltcp_iface/lifetime.rs`), 60 s au plus sans progrès.
- [x] **NET-08 · MAJOR · Vu — Une connexion coupée par l'autre côté passait pour une fin normale**, et un nouvel envoi la rouvrait en cachette : la suite partait dans une autre connexion. Un fichier tronqué semblait complet.
  *Corrigé :* erreur `ECONNRESET` à la lecture, `EPIPE` à l'écriture. Après un redémarrage de `network_server`, les anciennes connexions répondent la même chose ; leur numéro pouvait désigner celle d'un autre.
- [x] **NET-09 · MAJOR · Vu — Quatre visiteurs qui repartaient aussitôt fermaient un service pour toujours.** Ils prenaient les places d'attente, jamais rendues. Même effet avec des demandes venues d'adresses fausses.
  *Corrigé :* les places se remettent à écouter ; une demande non confirmée tient 10 s.
- [x] **NET-10 · MAJOR · Lu — Le réseau s'usait :** chaque place de connexion était perdue à sa 4 096ᵉ utilisation, car son compteur dépassait les 12 bits prévus.
  *Corrigé :* `next_generation`. Test : 10 000 connexions à la même place.
- [x] **SEC-22 · MAJOR · Vu — Une mauvaise horloge rendait valables des certificats expirés.** Rien ne la réglait.
  *Corrigé :* `net_policy_server` demande l'heure à trois serveurs de la politique signée, avec des réponses authentifiées (NTS, RFC 8915). Plus de la moitié de **tous** les serveurs doivent être d'accord, muets compris. L'horloge de la carte mère suit, sauf si elle semble être à l'heure locale d'un autre système. Sans pile, la date part de celle de la construction. Essai contre trois vrais `chronyd`, dont un menteur, et un intermédiaire qui falsifie, répète et retient (`run_time_check.py`).
- [x] **NET-04 · CRITICAL · Vu — Ports et numéros de séquence TCP identiques à chaque démarrage.** La graine venait de l'adresse IP. Quelqu'un hors du réseau pouvait deviner une connexion, la couper ou y écrire.
  *Corrigé :* graine et ports tirés du générateur du noyau. `run_link_check.py` compare deux démarrages. *Limite :* qui voit plusieurs connexions de suite peut encore calculer la prochaine (générateur de `smoltcp`) ; TLS protège le contenu.
- [x] **NET-05 · MAJOR · Vu — Réseau lent, et grands paquets perdus.** Tampons TCP de 16 Kio, aucun contrôle de congestion, fragments IP ignorés.
  *Corrigé :* 256 Kio en réception, Reno, fragmentation. Essayé contre la pile TCP de Linux, à 20 ms et avec 1 % de pertes : de 0,7 à 8 Mo/s reçus.
- [x] **NET-03 · MAJOR · Lu — La politique réseau livrée notait les refus sans rien bloquer.**
  *Corrigé :* `config/exonet/pacts.conf` est en mode `enforce`.

---

### Sécurité en tout point (décembre 2026)

Tout le noyau, les serveurs, la crypto, ExoFS, l'espace des programmes et le démarrage ont été relus, l'attaque d'abord. Les attaques vivent dans `VAR-46`, `VAR-47`, `run_user_session_check.py` et `run_verified_boot.py`.

**Plus de compte tout-puissant**

- [x] **SEC-36 · CRITICAL · Exécuté — Tous les programmes tournaient avec l'utilisateur 0**, serveurs compris : un programme pouvait remplacer un serveur, l'arrêter, ou prendre son rôle.
  *Corrigé :* chaque serveur a son utilisateur, la console celui d'une personne, et l'utilisateur 0 n'a plus aucun pouvoir dans un noyau normal. Le rôle d'un serveur est annoncé par `init` avant son lancement (`SYS_EXO_SERVICE_BEGIN`), et ne passe jamais à un autre programme.
- [x] **SEC-37 · MAJOR · Exécuté — Changer le système demandait d'être `root`.**
  *Corrigé :* `admin` donne un jeton à une commande, pour un seul droit (réglages, programmes, disque ou lecture du journal) et 15 minutes au plus. Mot de passe : Argon2id, et une attente après trois erreurs. Un programme de l'utilisateur lancé avec le jeton ne l'a pas.
- [x] **SEC-38 · MAJOR · Exécuté — Bell-LaPadula et Biba étaient calculés sur des niveaux inventés.**
  *Corrigé :* le niveau est enregistré avec chaque fichier, et vérifié à chaque ouverture : on ne lit pas plus secret que soi, on n'écrit pas plus sûr que soi (`fs_bridge/rights.rs`).
- [x] **SEC-39 · MINOR · Exécuté — N'importe quel programme voyait la liste et le temps de travail de tous les autres.** *Corrigé :* un programme voit ceux de son utilisateur ; la console et le bureau montrent tout aux personnes.

- [x] **SEC-48 · MAJOR · Exécuté — Sans `root`, plus personne ne pouvait lire le journal du système ni demander une bascule d'ExoPhoenix.** Trouvé par la vérification complète : 13 bancs supposaient une console toute-puissante, et certains tuaient un serveur sans remarquer que l'ordre était refusé.
  *Corrigé :* `admin log` et `admin switch`. Les bancs demandent le mot de passe comme une personne, et exigent que le serveur redémarré ait un nouveau numéro.

**Noyau**

- [x] **CPU-17 · CRITICAL · Exécuté — Un programme pouvait faire revenir le noyau à une adresse impossible** (gestionnaire de signal, pile de `rt_sigreturn`), et l'arrêter. *Corrigé :* un seul point de retour, qui vérifie.
- [x] **MEM-21 · CRITICAL · Exécuté — `clone` avec la mémoire partagée laissait un programme utiliser une mémoire déjà rendue**, et la mémoire partagée anonyme n'était jamais rendue. *Corrigé :* la mémoire a un compteur de propriétaires.
- [x] **MEM-22 · MAJOR · Lu + test unitaire — Le code du noyau, protégé à son adresse, restait modifiable par la carte de toute la mémoire.** *Corrigé :* il est en lecture seule là aussi (`high_half.rs`, `memory_map.rs`).
- [x] **MEM-23 · MAJOR · Exécuté — Les programmes étaient toujours aux mêmes adresses**, sans témoin de pile ni tables figées. *Corrigé :* places tirées au sort pour tout (programme, pile, `mmap`, zone de fil), témoins dans chaque programme, tables en lecture seule après le lancement, page de garde sous chaque pile. Le prix, mesuré : aucun. Les commandes étaient compilées sans optimisation, et corriger leurs propres adresses au départ leur prenait 2,4 ms ; compilées comme les serveurs, avec les mêmes vérifications, elles partent plus vite qu'avant (100 lancements : 94 ms, puis 331, puis 63).
- [x] **SEC-40 · MAJOR · Exécuté — Un jeton retiré pouvait revenir à la vie, et en cacher d'autres**, dans la table des droits. *Corrigé :* une place rendue reste marquée. Test : `a_table_that_has_lost_tokens_still_finds_the_others`.
- [x] **SEC-41 · MAJOR · Exécuté — Les tables partagées (messages, sockets, verrous, `epoll`) pouvaient être remplies par un seul programme.** *Corrigé :* un quota par programme, et les dernières places gardées pour les services.
- [x] **SEC-42 · MAJOR · Lu — Sans générateur dans le processeur, les nombres « aléatoires » venaient de l'horloge seule.** *Corrigé :* un seul générateur, nourri aussi par `exo-boot` et par une graine gardée d'un démarrage à l'autre.
- [x] **SEC-47 · MINOR · Exécuté — Un fichier qui n'est pas un programme répondait `EINVAL`** au lieu de `ENOEXEC`, et le shell lançait des scripts depuis `/tmp`, où rien ne doit se lancer. *Corrigé.*

**Fichiers**

- [x] **FS-45 · CRITICAL · Exécuté — Un dossier pouvait être ouvert en écriture et réécrit**, un lien donnait accès à un fichier du système, et un message mal formé bloquait un socket. *Corrigé.* Attaques : `VAR-46`.
- [x] **FS-46 · MAJOR · Test unitaire — Les droits d'un objet ouvert par les appels d'ExoFS restaient après sa fermeture**, et l'ouvrir une seconde fois pour lire retirait à la première le droit d'écrire. *Corrigé :* les droits s'ajoutent tant que l'objet est ouvert, et partent avec le dernier fichier (`captable.rs`).
- [x] **FS-47 · MAJOR · Exécuté — Avec les deux copies du catalogue abîmées, un dossier pouvait perdre son nom** alors que l'autre copie le connaissait : ses fichiers partaient dans `/lost+found`. *Corrigé :* entre deux identifiants, le bon est celui qu'un dossier cite. Test : chaque identifiant abîmé tour à tour.
- [x] **FS-48 · MINOR · Lu — Les réglages signés n'étaient vérifiés qu'à l'ouverture POSIX.** *Corrigé :* les appels d'ExoFS les vérifient aussi.

**ExoShield**

- [x] **SEC-43 · MAJOR · Lu — La plus grande partie des 27 000 lignes d'ExoShield ne recevait aucune donnée** : l'antivirus avait zéro signature et personne ne lui donnait de fichier ; personne ne consultait son pare-feu, son filtre DNS ni son bac à sable. Seuls le suivi du comportement et le modèle appris entendaient les refus du noyau ; le modèle pouvait enfermer un programme sans que rien ne dise pourquoi. Les règles restantes punissaient aussi le shell pour les erreurs de ses enfants. *Corrigé :* environ 900 lignes, une règle par danger réel (`judge.rs`) : portes du réseau essayées une à une, plantages en série, shell branché sur le réseau, programme non signé. Les points s'oublient avec le temps, les serveurs ne sont jamais punis pour autrui, et `exo shield` montre pourquoi un programme est enfermé.
- [x] **SEC-49 · MINOR · Exécuté — Un programme enfermé qui insistait faisait compter des milliers d'événements « perdus »**, ce qui faisait croire à une attaque cachée. *Corrigé :* le noyau ne répète plus à ExoShield ce qu'il sait déjà ; un plantage ou un acte grave est toujours dit. Test : `a_confined_program_fills_nothing_but_hides_nothing_grave`.

**Serveur de chiffrement**

- [x] **SEC-50 · MAJOR · Exécuté — Les clés d'avant une bascule d'ExoPhoenix pouvaient rester valables après elle.** Le noyau attendait 500 ms la réponse du serveur, puis retirait le jeton de son ordre : un serveur lent, ou une boîte de messages remplie exprès, et l'ordre d'oublier les clés était refusé.
  *Corrigé :* l'ordre garde son jeton, et passe avant tout ce qui arrive après lui. Un serveur qui en laisse deux sans réponse, qui refuse, ou qu'on ne peut pas joindre est arrêté avec ses clés, et `init` en lance un autre (`renew_keys`, `handoff.rs`). Attaque : test F6 d'ExoPhoenix.

**Réseau et pilotes**

- [x] **SEC-44 · MAJOR · Test unitaire — Un programme entendait tous les inconnus du réseau** dès qu'il ouvrait un port UDP. *Corrigé :* il entend ceux à qui il a le droit d'écrire ; les autres seulement s'il a le droit d'écouter (`PolicyGate::may_hear`).
- [x] **SEC-45 · MINOR · Lu — Les pilotes des cartes réseau obéissaient à tout service.** *Corrigé :* au serveur réseau seulement (`OnlyFrom`).
- [x] **SEC-46 · MINOR · Lu — Le terminal du bureau affichait des adresses réseau inventées**, et un programme sans fin le bloquait. *Corrigé.*

**Ce que les programmes font avec leurs droits**

ExoShield n'entendait que les refus. Or un programme qui prend en otage les fichiers d'une personne utilise les droits de cette personne : rien ne lui est refusé. Banc : `scripts/qemu/run_ngav_check.py`, 27 attaques avec 60 fichiers chacune, dont quatre sur une clé USB.

- [x] **SEC-51 · CRITICAL · Exécuté — Un rançongiciel prenait tous les fichiers d'une personne, sans une alerte.** *Corrigé :* le noyau compte ce que chaque commande fait avec tout ce qu'elle lance, et regarde trois petits morceaux de chaque fichier avant et après, dont deux à des endroits secrets (`kernel/src/security/activity`). Après six fichiers perdus, l'appel suivant attend le regard d'ExoShield, qui arrête la commande sur place ; une personne décide. Chiffrement sur place, à côté, dans un autre dossier, par la mémoire, par les appels d'ExoFS, par des enfants, en partie, déguisé en image ou en texte, vidage : toutes sont vues, sur le disque comme sur une clé USB.
- [x] **SEC-52 · CRITICAL · Exécuté — Les fichiers perdus avant l'arrêt l'étaient pour toujours.** *Corrigé :* le noyau garde en mémoire ce que chaque fichier était, avec son propriétaire et ses niveaux (`activity/before.rs`). `exo shield end` arrête le programme et rend les fichiers.
- [x] **SEC-53 · MAJOR · Exécuté — Rien ne regardait le contenu des fichiers.** *Corrigé :* une base de règles signée avec le système (`config/exoshield/rules`). Un fichier dangereux est fermé à tout le monde, même après un redémarrage ; un programme étranger au système attend ce contrôle avant de démarrer.
- [x] **SEC-54 · MAJOR · Exécuté — Un programme pouvait lire tous les fichiers et les envoyer**, s'il avait le droit de sortir ou en passant par un autre programme de la machine. *Corrigé :* il est arrêté dès 64 Kio envoyés.
- [x] **SEC-57 · MAJOR · Exécuté — Une attaque qui connaît les règles restait sous chaque seuil** : un peu de chiffrement, un peu de vidage, un peu d'envoi. *Corrigé :* un petit modèle appris sur 2 494 commandes réellement lancées dans Exo-OS (`tools/ngav`). Sur des commandes jamais vues, il trouve 97 % des attaques quand les règles en trouvent 75 %, sans retenir aucune des 2 041 commandes honnêtes. Limite : ces commandes sont celles d'un banc d'essai.
- [x] **SEC-58 · MAJOR · Lu + exécuté — Un autre programme pouvait relancer celui qu'ExoShield retient**, avec `SIGCONT`. *Corrigé :* seule une personne le peut (`exo shield end`, ou `admin release` avec le mot de passe).
- [x] **SEC-59 · MAJOR · Lu — Le bureau montrait une sécurité qui n'existait pas** : une « élévation administrateur » accordée d'un clic sans mot de passe, un pare-feu par application qui n'agissait sur rien, une clé matérielle imaginaire, des badges écrits en dur. *Corrigé :* tout cela est retiré. Les réglages disent ce qu'ExoShield retient et a vu, et qui a le droit de sortir sur le réseau.
- [x] **SEC-60 · MAJOR · Lu — L'écran verrouillé s'ouvrait avec la touche Entrée.** *Corrigé :* il demande le mot de passe de l'administrateur, que `init` vérifie. Sans mot de passe choisi, il le dit.
- [x] **SEC-61 · MAJOR · Lu — Au bureau, un programme retenu par ExoShield semblait planté**, sans explication. *Corrigé :* une fenêtre dit lequel et pourquoi, avec un bouton qui le termine et rend les fichiers.
- [x] **SEC-55 · MAJOR · Exécuté — Sur un système signé, le mot de passe de l'administrateur était oublié aussitôt choisi** : `admin` ne servait à rien. *Corrigé :* il est gardé dans `/var/lib/exo`. Un fichier illisible n'est pas pris pour une absence de mot de passe.
- [x] **SEC-56 · MINOR · Lu — Un programme nommé avec des caractères de commande pouvait changer l'écran de `exo shield`** et le journal. *Corrigé.*
- [x] **MEM-24 · CRITICAL · Exécuté — Les pages des fichiers partagés par `mmap` n'étaient jamais rendues.** Un programme sans droit usait la mémoire de la machine, même après sa fin, et ralentissait le noyau à chaque page : l'attaque ne répondait plus en 90 s. *Corrigé :* elles reviennent dès que personne ne les montre, et une table triée les retrouve. Attaque : `VAR-48`, 23 s et toute la mémoire rendue.
- [x] **SYS-12 · MAJOR · Exécuté — `SIGSTOP` n'arrêtait qu'un fil, et le parent n'en savait rien** : le shell restait bloqué. *Corrigé :* tous les fils s'arrêtent, `wait` le dit (`WUNTRACED`, `WCONTINUED`). Attaque : `VAR-49`.
- [x] **SYS-13 · MINOR · Exécuté — `ls` d'un fichier répondait par une erreur.** *Corrigé.*

**Zero Trust par fichier, réponses gardées, copies sur disque (26 décembre 2026)**

- [x] **SEC-62 · CRITICAL · Exécuté — Un programme lancé par une personne avait tous ses fichiers.** *Corrigé :* il a ceux que la commande nomme et ceux qu'il fait. Pour un autre, il est arrêté et la personne répond : non, oui, le dossier, ou toujours. La liste est dans le noyau, fermée au démarrage du programme, et ne fait que rétrécir dans ce qu'il lance. Attaques : `VAR-50` pousse 45 portes, `run_given_files_check.py` a une personne qui répond. Voir [`docs-en/security/file-tokens.md`](../docs-en/security/file-tokens.md).
- [x] **SEC-63 · MAJOR · Exécuté — Un programme ajouté par l'administrateur passait pour un programme du système** : il gardait le jeton de l'administrateur, et `exo_shield` ne le lisait pas avant son démarrage. *Corrigé :* seuls ceux de l'image du système ont cette confiance.
- [x] **SEC-64 · MAJOR · Exécuté — Un travail honnête qui ressemble à une attaque était arrêté chaque fois.** *Corrigé :* `admin release N always`. La réponse vaut pour un contenu : l'empreinte du programme ou du script, et de ce qui l'a lancé. Un autre script du même nom est arrêté. `exo rights` les montre et les reprend.
- [x] **SEC-65 · CRITICAL · Exécuté — Une coupure de courant avant la réponse faisait perdre les fichiers.** *Corrigé :* les copies partent dans le même enregistrement que les dégâts. Attaque : une coupure à chaque bloc de chaque enregistrement, dans le désordre et au milieu d'un bloc (`test_held.rs`), puis trois fois sur la machine.
- [x] **SEC-66 · MAJOR · Exécuté — Ce qu'une personne avait réécrit après l'attaque était écrasé quand l'ancien fichier revenait.** *Corrigé :* l'ancien revient à côté, sous le nom `fichier.before`.
- [x] **SEC-67 · MAJOR · Lu — La dix-septième commande retenue faisait oublier la première**, avec les copies de ses fichiers. *Corrigé :* c'est la nouvelle qui se termine, et ses fichiers reviennent.
- [x] **SEC-68 · MINOR · Exécuté — Un numéro de processus qui ressert menait à l'ancienne commande** : la nouvelle n'était pas retenue. *Corrigé :* la dernière qui a ce numéro.
- [x] **SEC-69 · MINOR · Lu — `ls -l` et `stat` montraient des droits, des jetons et des signatures inventés** à partir du genre de fichier. *Corrigé :* les vrais droits et le vrai propriétaire.
- [x] **SYS-14 · MAJOR · Exécuté — `wait` d'un programme qui n'est pas l'enfant de celui qui attend ne répondait jamais.** *Corrigé :* `ECHILD`. Attaque : `VAR-49`.
- [x] **SYS-15 · MAJOR · Exécuté — `kill -9` reçu juste avant de s'endormir n'arrêtait le programme qu'à la fin de son sommeil.** Rare (une fois sur douze sous charge), trouvé par `VAR-49`. *Corrigé :* un signal arrivé avant compte comme un signal arrivé pendant, pour `nanosleep`, `clock_nanosleep`, `poll` et les attentes de fichiers.
- [x] **SEC-70 · MAJOR · Lu — Un fichier refait par une personne là où un programme avait fait le sien passait pour celui du programme** : même chemin, même numéro. *Corrigé :* quand un fichier disparaît, il n'est plus à personne. Attaque : `VAR-50`.
- [x] **SEC-71 · CRITICAL · Lu, puis exécuté — Un programme pouvait emboîter les listes de fichiers sans fin** (`exo_files`), user la mémoire du noyau et sa pile quand elles partaient toutes. *Corrigé :* 32 au plus ; au-delà, rien du tout. Attaque : `VAR-50` en demande 200 000.
- [x] **SEC-72 · MAJOR · Lu, puis exécuté — Une touche tapée avant la question y répondait.** Un script demandait un mot, puis ouvrait un fichier. *Corrigé :* une réponse ne compte qu'après 0,7 s sans aucune touche (un simple délai ne suffisait pas : sur une machine chargée, les touches arrivent en retard) ; de même pour un clic au bureau, qui montre maintenant le chemin entier.
- [x] **SEC-73 · MAJOR · Lu — Une réponse « toujours » coupait toute surveillance de la commande** : un programme accepté pour ses envois pouvait ensuite chiffrer des fichiers. *Corrigé :* une réponse vaut pour une raison, et les copies sont gardées.
- [x] **SEC-74 · MAJOR · Exécuté — Un enregistrement pendant la remise des fichiers oubliait les copies** ; une coupure à ce moment les perdait. *Corrigé :* chaque copie reste jusqu'au retour de son fichier.
- [x] **SEC-75 · MINOR · Exécuté — Un fichier qui ne pouvait pas revenir était oublié** (disque plein, dossier disparu). *Corrigé :* il revient à côté si c'est possible, sinon il attend que la personne fasse de la place et recommence.
- [x] **SEC-76 · MAJOR · Exécuté — Quand l'attaque avait effacé aussi les dossiers, les fichiers ne revenaient pas** : la remise cherchait un lien piégé sur un chemin qui n'existait plus. *Corrigé :* les dossiers sont refaits, réservés à leur propriétaire, et un lien mis à leur place est toujours refusé.

**Code retiré**

- [x] **Le noyau passe de 260 000 à 149 000 lignes.** Tout ce que rien n'appelait est parti, avec 13 bibliothèques externes ; le compilateur a fait la liste, et chaque test retiré a été rapproché de la fonction disparue qu'il testait. Sont partis aussi : les pilotes NVMe, SATA et VGA jamais lancés (le noyau a les siens), `fat_server`, `ext_server`, et 186 vieux scripts de débogage.

**Limites connues**

- Un programme qui peut lire un fichier et sortir sur le réseau peut l'envoyer : ExoShield le retient s'il en envoie beaucoup, pas pour un seul.
- Les copies s'arrêtent à 4 Mio par fichier, 1 Mio sur une clé USB. Celles d'une clé restent en mémoire.
- Les serveurs rangent encore des objets sous le numéro d'un processus. Il ne ressert qu'après 32 768 autres, et seuls les services peuvent leur écrire.
- Une promesse de `pledge` faite après l'ouverture d'un socket ne ferme pas ce socket.
- Un programme peut afficher une fausse question de mot de passe : rien ne la distingue de celle du shell.
- Les clés de protection (`exoveil.rs`) et les piles fantômes (`exocage.rs`) ne protègent encore aucune page.

### Ordonnanceur, processus, messages : tout ce qui est écrit sert-il ? (27 décembre 2026)

Chaque module a été relu avec une question : qui l'appelle, et que se passe-t-il si un programme s'en sert contre le système ? Les
attaques sont `VAR-51` (vies des programmes), `VAR-52` (mémoire), `VAR-53` (messages), `VAR-54` (fichiers) et `VAR-55` (appels qui durent).

**Ordonnanceur et processus**

- [x] **CPU-18 · CRITICAL · Exécuté — `SCHED_IDLE` faisait disparaître un programme pour toujours.** N'importe qui pouvait le demander pour un programme de la même personne, bureau compris ; `kill -9` n'y changeait rien. *Corrigé :* il passe en dernier, mais il passe. Attaque : `VAR-51 last`.
- [x] **CPU-19 · CRITICAL · Exécuté — 256 programmes qui attendent leurs enfants figeaient la machine.** Le 257ᵉ tournait sans fin avec le verrou du noyau. *Corrigé :* la place de celui qui attend est sur sa propre pile, il n'y a plus de table à remplir. Attaque : `VAR-51 line`, 300 programmes à la file.
- [x] **CPU-20 · CRITICAL · Lu — Un programme réveillé par un signal laissait sa place dans la file d'attente**, réutilisée après sa mort (écriture dans une mémoire rendue). *Corrigé :* chacun retire la sienne en partant.
- [x] **CPU-21 · MAJOR · Lu — Un programme ajouté pouvait ralentir tous les autres** (`setpriority`, `sched_setaffinity`…). *Corrigé :* même règle que `kill` : il n'agit que sur sa propre commande.
- [x] **CPU-22 · MINOR · Lu — `SCHED_DEADLINE` était accepté sans rien garantir.** *Corrigé :* refusé ; `scheduler_server` donne la plus haute priorité temps réel à la place.
- [x] **CPU-23 · MAJOR · Exécuté — Un programme payait le temps où toute la machine était arrêtée.** Après un gel de 2 s de l'ordinateur hôte, celui qui avait le cœur attendait 2 s pour chacun des autres : 7,5 s mesurées avec cinq programmes par cœur. Un ordinateur portable mis en veille avec sa machine virtuelle aurait bloqué un programme par cœur pendant des heures. *Corrigé :* un relevé du temps coûte au plus 50 ms (`scheduler/core/switch/current.rs`), et une horloge qui recule ne coûte rien. *Trouvé par* VAR-30, qui a échoué une fois : 10,2 s d'attente.
- [x] **CPU-24 · MINOR · Exécuté — Un programme pouvait rester sur un cœur qu'il venait de quitter** (`sched_setaffinity`). Il change de cœur en dormant 0,1 ms ; sur un ordinateur très chargé, ce sommeil était fini avant d'avoir commencé. *Corrigé :* il recommence, plus longtemps à chaque fois. *Trouvé par* VAR-42, une fois sur un audit.
- [x] **SYS-16 · MAJOR · Exécuté — `SIG_DFL` voulait dire « meurs » pour tous les signaux** : après `signal(SIGCHLD, SIG_DFL)`, la fin d'un enfant tuait le parent. *Corrigé :* c'est l'action normale de chaque signal. Attaque : `VAR-51 default`.
- [x] **SYS-17 · MAJOR · Exécuté — Un `execve` depuis un programme à plusieurs fils le marquait comme tué**, et un `kill -9` arrivé à ce moment était perdu. *Corrigé.* Attaque : `VAR-51 exec`.
- [x] **SYS-18 · MAJOR · Lu — Chaque fil refusé coûtait 2,7 Kio au noyau, sans limite.** *Corrigé :* tout est rendu, et une personne qui a beaucoup de fils laisse de la place aux autres.
- [x] **SYS-19 · MAJOR · Exécuté — Les signaux perdaient leur expéditeur, leur ordre et parfois leur destinataire** (envoyés à un fil qui les bloque). *Corrigé :* une file par fil, 4 Kio au lieu de 57 ; l'ordre de finir passe avant tout. Attaque : `VAR-51 stop order`.
- [x] **SYS-20 · MINOR · Exécuté — `waitid`, `SA_RESTART`, `PR_SET_PDEATHSIG`, `SA_NOCLDWAIT`, `times` et les horloges de temps processeur répondaient au hasard ou rien.** *Corrigé.* Attaque : `VAR-51 look bury master limits time traps`.

**Messages entre programmes**

- [x] **IPC-05 · CRITICAL · Exécuté (test unitaire) — Un programme pouvait prendre les 128 boîtes aux lettres de la machine en attendant sur des numéros au hasard.** Plus aucun appel au réseau ou à la crypto n'avait de réponse. *Corrigé :* attendre n'ouvre plus rien, 16 boîtes au plus par serveur.
- [x] **IPC-06 · MAJOR · Exécuté (test unitaire) — Les paquets envoyés à un socket local fermé restaient en mémoire pour toujours.** *Corrigé :* ils partent avec lui.
- [x] **IPC-07 · MAJOR · Exécuté (test unitaire) — Rien ne limitait ce qui attend dans le noyau** : 153 Mo avec un seul programme. *Corrigé :* 64 Mio par utilisateur ; chaque serveur a le sien.
- [x] **IPC-08 · MAJOR · Lu — Seize demandes de noms de sites bloquaient tous les appels aux serveurs pendant 15 s.** *Corrigé :* 4 par programme, 16 en tout.
- [x] **IPC-09 · MAJOR · Exécuté (test unitaire) — `sendmsg` et `recvmsg` perdaient les paquets et les descripteurs** sur les sockets à paquets. *Corrigé.*
- [x] **IPC-10 · MINOR · Exécuté (test unitaire) — `SO_RCVTIMEO`, `SO_SNDBUF`, un `eventfd` bloquant et les compteurs de `exo top` ne faisaient rien.** *Corrigé* ; `SO_PASSCRED`, qui n'existe pas, est refusé.
- [x] **IPC-11 · MINOR — Des anneaux et une réserve de mémoire partagée que personne n'utilisait prenaient 22 Mio.** *Retirés.*

**Mémoire**

- [x] **MEM-25 · CRITICAL · Exécuté (test unitaire) — Un pilote pouvait donner à sa carte n'importe quelle adresse du noyau** (`dma_map`) : la carte lisait et écrivait alors le noyau. *Corrigé :* seulement la mémoire de son propre programme, 64 Mio au plus.
- [x] **MEM-26 · CRITICAL · Exécuté (test unitaire) — La mémoire qu'une carte utilise encore pouvait être rendue, copiée par `fork` ou déplacée par `mremap`**, puis servir à un autre programme. *Corrigé :* elle attend que la carte ait fini.
- [x] **MEM-27 · CRITICAL · Lu — Un seul `mmap` partagé d'un fichier d'un octet pouvait prendre toute la mémoire**, réserve du noyau comprise. *Corrigé :* les pages viennent quand on les touche, et la réserve est respectée.
- [x] **MEM-28 · MAJOR · Exécuté (test unitaire) — Le serveur d'affichage et celui de mémoire pouvaient lire et modifier tous les programmes, `init` compris.** *Corrigé :* chacun ne touche que ce qu'il a lui-même donné, jamais `init` ni les serveurs de sécurité.
- [x] **MEM-29 · MAJOR · Exécuté — `setrlimit` répondait oui et ne faisait rien.** *Corrigé :* fichiers ouverts, programmes, mémoire et tas sont tenus ; le reste est refusé. Attaque : `VAR-51 limits`.
- [x] **MEM-30 · MAJOR · Lu — `mremap` perdait le contenu des pages fermées, et `brk` ne rendait rien.** *Corrigé.*
- [x] **MEM-31 · MAJOR · Lu — Après un `fork`, un verrou en mémoire privée ne réveillait plus celui qui l'attendait.** *Corrigé.* Attaque : `VAR-52 word`.
- [x] **MEM-32 · MINOR · Lu — `mprotect` sur les registres d'une carte les rendait ordinaires**, donc mis en cache. *Corrigé :* ils restent hors du cache, quels que soient les droits.
- [x] **MEM-33 · MINOR — Mémoire d'échange, NUMA, AMD-Vi, clés de protection : 2 000 lignes qui ne tournaient jamais.** *Retirées.* Les documents disent qu'une machine AMD n'enferme pas ses cartes.

**Fichiers**

- [x] **FS-49 · CRITICAL · Exécuté (test unitaire) — Un fichier dont le contenu ressemble à une liste de noms passait pour un dossier** : un programme pouvait ainsi donner un nom à n'importe quel fichier et l'effacer. *Corrigé :* seule l'entrée du dossier parent dit ce qu'est un nom, même après une réparation du disque. Attaque : `VAR-54 folder`.
- [x] **FS-50 · CRITICAL · Lu — Une seconde porte menait aux fichiers** (17 appels natifs, 501 à 520) : l'un arrêtait toutes les sauvegardes suivantes, un autre réécrivait un fichier sans qu'ExoShield le voie. *Corrigé :* il n'y a plus qu'une porte ; ce qui reste (500, 506, 519) passe par elle.
- [x] **FS-51 · MAJOR · Exécuté (test unitaire) — `O_CREAT|O_EXCL` suivait un lien piégé.** *Corrigé.* Attaque : `VAR-54 link`.
- [x] **FS-52 · MAJOR · Exécuté (test unitaire) — Les verrous de fichiers restaient après la mort du programme, et en libérer une partie les libérait tous.** *Corrigé :* `flock` et `fcntl` suivent POSIX. Attaque : `VAR-54 locks`.
- [x] **FS-53 · MAJOR · Exécuté (test unitaire) — Quatre programmes qui ajoutent à un même fichier perdaient un cinquième des lignes.** *Corrigé :* chaque ajout se fait en un seul geste. Attaque : `VAR-54 lines`.
- [x] **FS-54 · MAJOR · Exécuté (test unitaire) — Un seul `writev` pouvait prendre 1 Gio au noyau.** *Corrigé :* même limite que `write`.
- [x] **FS-55 · MINOR — 9 000 lignes d'ExoFS que rien n'atteignait** (instantanés, relations, ramasse-miettes qui ne ramassait rien). *Retirées,* avec les tests qui ne testaient qu'elles. `inotify`, qui n'annonçait jamais rien, répond qu'il n'existe pas.

**Sécurité : ce qui était écrit et n'existait pas**

- [x] **SEC-77 · MAJOR · Lu — `access_control` était vide, alors que la documentation disait que tout accès passait par lui.** Le moteur Zero Trust ne jugeait qu'une sorte de ressource sur neuf, et ExoKairos annonçait des budgets et une signature absents. *Corrigé :* le code qui décide est gardé, le reste est retiré, et les documents disent où chaque chose est vraiment jugée.
- [x] **SEC-78 · MAJOR · Lu — Le noyau notait chaque appel système deux fois dans un journal de 2,6 Mio que personne ne lisait**, sous un verrou commun à tous les processeurs. *Corrigé :* retiré. Les refus vont à ExoShield, les moments graves au registre chaîné (`exoledger.rs`), qui sont lus. `ptrace` reste refusé à tous. Avec lui partent 44 compteurs que rien ne lisait, dont sept sur le chemin de chaque appel.
- [x] **SEC-79 · MINOR · Exécuté — Un fichier mis en quarantaine à tort ne pouvait qu'être effacé.** *Corrigé :* `admin release CHEMIN`, avec le mot de passe. L'accord vaut pour le contenu exact : une lettre de plus, et le fichier est refermé.
- [x] **SEC-80 · MAJOR · Lu + attaque — Un programme faisait vérifier un contenu propre, puis écrivait l'attaque**, par une seconde ouverture du même fichier ou par sa mémoire (`mmap`). Le fichier passait pour sûr et pouvait démarrer. *Corrigé :* un fichier n'est connu que quand plus personne ne peut y écrire, et ce qui démarre est ce qui a été lu.
- [x] **SEC-81 · CRITICAL · Exécuté — Un seul utilisateur pouvait empêcher tous les autres d'ouvrir un fichier ou de lancer un programme** : 4 096 fichiers ouverts pour toute la machine, et les 7/8 pour le premier venu. Même défaut pour les mémoires partagées (`memfd`), les surveillances `epoll`, les verrous et les fichiers sans nom. *Corrigé :* `security/shares.rs`, une seule règle : un utilisateur a au plus la moitié d'une table, et les programmes laissent le dernier huitième aux serveurs. Les fichiers ouverts passent à 65 536, dans une table qui grandit et que rien ne parcourt en entier. Attaque : VAR-54 `places`.
- [x] **SEC-82 · MAJOR · Exécuté — ExoShield retenait un programme honnête qui reste ouvert longtemps** : 25 « longues journées » sur 65, dont l'audit de sécurité. *Corrigé :* 1 074 nouvelles traces réelles, modèle réentraîné : 0 commande honnête retenue sur 5 370, 99 % des attaques trouvées. Les règles en retiennent encore 15, qui ont vraiment lu des fichiers puis envoyé autant de données.
- [x] **SEC-83 · MAJOR · Lu — Chaque octet écrit dans un tube ou un socket parcourait une liste commune**, sous un verrou commun : un utilisateur pouvait la remplir (16 384 lignes) et ralentir tout le monde. *Corrigé :* `fs_bridge/events.rs`, des compteurs que rien ne remplit et des listes d'attente séparées. Les sockets locaux se trouvent directement, et chaque utilisateur en a au plus 4 096.
- [x] **SEC-84 · MAJOR · Lu — Un serveur que personne n'utilisait avait le droit d'écrire à tous les autres**, au nom de n'importe qui : `ipc_router`. Aucun programme ne s'y inscrivait, et il répétait les règles que le noyau applique déjà. *Corrigé :* retiré, avec sa copie des règles et l'outil qui comparait les deux. Le noyau écrit lui-même le vrai expéditeur de chaque message entre serveurs. Le numéro 2, qu'il occupait, n'est plus protégé d'office : un programme qui le recevrait un jour ne pouvait pas être confiné par ExoShield. Les serveurs de mémoire, de fichiers et de clés sont protégés par leur identité.
- [x] **SEC-85 · CRITICAL · Exécuté — Un programme ordinaire figeait toute la machine avec un seul appel**, et pouvait recommencer sans fin. Un appel système tourne interruptions coupées et, le plus souvent, seul dans le noyau : pendant qu'il lisait 256 Mio de `/dev/zero`, les quatre cœurs s'arrêtaient 1,8 s. Au-delà de 10 s, ExoPhoenix le prenait pour un blocage. *Corrigé :* les appels qui peuvent durer s'arrêtent toutes les 2 ms entre deux morceaux (`make_room`, `scheduler/core/switch/room.rs`) et laissent entrer les interruptions, les autres cœurs et le programme dont c'est le tour. Attente des autres, avant et après : `/dev/zero` 1 832 et 18 ms ; `/dev/urandom` 1 493 et 25 ms ; `fsync` de 12 Mio 983 et 57 ms ; mémoire rendue, fin d'un programme ou `exec` avec 256 Mio, 175 à 348 et 17 ms ; ouverture d'un fichier de 48 Mio 1 681 et 23 ms. Un programme arrêté au milieu d'une telle lecture finit tout de suite. *Exprès en un seul morceau :* la copie d'un fichier par `mmap`, car le code vérifié doit être celui qui est copié. Attaque : VAR-55.
- [x] **SEC-86 · MAJOR · Exécuté — Un script qui abîme des fichiers n'attendait pas ExoShield.** Le noyau voit la perte d'un fichier quand il est fermé. Avec `head > fichier`, c'est la fin de `head` qui le ferme : c'est un programme mourant qui devait attendre, et le script passait au fichier suivant. ExoShield le retenait à son tour suivant, parfois après la fin. *Corrigé :* tous les programmes de la même commande attendent. *Trouvé par* `given-for-ever`, qui échouait deux fois sur cinq.
- [x] **SEC-87 · MINOR · Exécuté — Exo-OS demandait la permission pour rien** : pour un fichier d'une clé USB pourtant nommé dans la commande (`cat /mnt/usb/a.txt`), et pour un script qui crée un dossier dans un dossier qu'il vient de créer. On finit par répondre oui sans lire. *Corrigé :* les noms sont cherchés aussi sur les clés, et `mkdir` a ce que son script peut faire. Un fichier de la clé qui n'est pas nommé se demande toujours : essai ajouté à `usb-sticks`.

### Vitesse, plusieurs cœurs, et un nouveau rangement du disque (28 décembre 2026)

Le même programme tourne sur Exo-OS et sur Linux 6.8, dans le même émulateur (`scripts/qemu/compare_with_linux.py`). Chaque lenteur a été cherchée
dans le compte exact des instructions, fonction par fonction. Plusieurs étaient des défauts.

**Fichiers et disque**

- [x] **FS-56 · MAJOR · Exécuté — Un disque ne pouvait contenir que 8 190 fichiers et dossiers**, quelle que soit sa taille ; un fichier ne pouvait pas dépasser la mémoire réservée aux fichiers ; changer un octet réécrivait tout le fichier, et la liste de tous les autres. *Corrigé :* nouveau rangement (`fs/exofs/store/`), par blocs de 4 Kio qui ont chacun leur somme de contrôle. Une sauvegarde n'écrit que ce qui a changé, et existe en entier ou pas du tout. **Le format du disque change :** un ancien disque est converti à son premier démarrage, et un noyau plus ancien le refuse ensuite.
- [x] **FS-57 · MAJOR · Exécuté — `rm -r` oubliait des fichiers d'un grand dossier** (186 sur 400), et un nom pouvait être donné deux fois : la liste changeait d'ordre pendant qu'on la lisait. *Corrigé :* l'ordre ne dépend plus des autres noms.
- [x] **FS-58 · MAJOR · Exécuté (test unitaire) — Déplacer un fichier d'un dossier à un autre se faisait en deux temps** : une coupure de courant entre les deux pouvait laisser deux noms, ou aucun. *Corrigé :* un seul temps. Le nombre de noms d'un fichier (`st_nlink`) est gardé avec lui, et il est juste.
- [x] **FS-59 · MAJOR · Exécuté — Lire un fichier échouait (« plus de place ») quand la mémoire des fichiers était pleine de choses pas encore écrites.** *Corrigé :* celui qui écrit attend le disque dès la moitié ; celui qui lit attend aussi, au lieu d'échouer. *Trouvé par* le banc « un fichier plus grand que la mémoire ».
- [x] **HW-29 · CRITICAL · Lu — Sans mémoire libre, le pilote VirtIO donnait l'adresse 0 au disque**, qui y lisait ou y écrivait sans que rien ne le dise. *Corrigé :* sa mémoire est réservée au démarrage.
- [x] **HW-30 · MAJOR · Lu — Le numéro de secteur était coupé à 28 ou 32 bits par le pilote IDE** : au-delà de 128 Gio, il aurait écrit ailleurs. *Corrigé :* la demande est refusée.

**Plusieurs cœurs**

- [x] **CPU-25 · MAJOR · Mesuré — L'horloge de chaque cœur prenait le noyau pour elle seule, mille fois par seconde.** *Corrigé :* elle ne le prend que s'il y a quelque chose à y faire. Un cœur sans travail non plus.
- [x] **CPU-26 · MAJOR · Mesuré — `open`, `stat`, `close`, `fork`, la fin d'un programme et `pwrite` n'avançaient qu'un cœur à la fois.** *Corrigé :* ils partagent le noyau (`syscall/together/`), avec les mêmes contrôles ; s'il faut lire le disque ou poser une question, l'appel recommence seul, sans avoir rien changé. Pendant qu'un cœur attend le disque, les autres travaillent.
- [x] **CPU-27 · MINOR · Mesuré — Un `fork` parcourait des tables presque vides entrée par entrée**, et préparait 128 Kio de pile page par page. *Corrigé :* huit entrées à la fois, et 16 piles gardées prêtes (remises à zéro avant de servir).
- [x] **CPU-28 · MAJOR · Exécuté (`VAR-30`, `VAR-51`) — Un nouveau programme pouvait attendre plus de 10 s son premier tour.** Avant ce tour, sa fiche disait « cœur 0 » même s'il attendait ailleurs. Déplacé vers un autre cœur, son rang était compté avec la mauvaise horloge ; sa priorité, ses cœurs permis et la réparation après une faute regardaient aussi dans la mauvaise file. *Corrigé :* la file écrit elle-même son numéro dans la fiche.

**ExoShield et réseau**

- [x] **SEC-88 · MAJOR · Exécuté — ExoShield analysait le même fichier à chaque fin d'un programme fils** qui l'avait ouvert, même si rien n'y avait été écrit : plus de 60 % du processeur pendant une boucle de `fork`. *Corrigé :* un contenu déjà lu n'est relu que s'il a changé, ou quand le dernier qui pouvait y écrire s'en va.
- [x] **NET-29 · MINOR · Mesuré — `network_server` regardait toutes ses places à chaque paquet, même vides, et envoyait deux fois de suite pour rien.** *Corrigé,* et les paquets internes passent de 16 à 64 Kio.

**Encore ouvert :** un flux TCP
dans la machine est deux fois plus lent que sous Linux. Les vitesses d'un vrai disque ne sont pas mesurées.

---

## 7. Documentation

- [x] **DOC-01 · MAJOR —** `docs/PITCH_ONE_PAGER.md:3` annonce encore « A formally verified, capability-based microkernel ».
  *Corrigé :* PR 6 : le document est archivé (`docs/archive/`), donc hors vitrine.
- [x] **DOC-02 · MINOR —** `docs-en/architecture/repository-layout.md:17` dit encore « hybrid microkernel ».
  *Corrigé :* PR 6.
- [ ] **DOC-03 · MINOR —** « Ring 1 » ne subsiste plus que sur 4 lignes de `README.md` et `docs-en/` (57 avant la PR 6), alors que le terme retenu est « Strate 1 ».
- [x] **DOC-04 · MINOR —** `docs/` contient encore 617 fichiers suivis, sans `docs/archive/`.
  *Corrigé :* PR 6.
- [x] **DOC-05 · MINOR —** Manquent : `SECURITY.md`, SBOM, README d'une page (287 lignes aujourd'hui) et les 4 documents vitrine.
  *Corrigé :* PR 6.
- [ ] **DOC-06 · MINOR —** `CLAIMS.md` cite le tag `v0.2-std-green`, absent de GitHub.

---

## 8. Questions à trancher

1. **Que doit faire ExoPhoenix après une vraie faute ?** Tranché le 22 décembre 2026 : **tuer la tâche fautive et continuer**. Fait. Le 28 décembre 2026 : le travail est abandonné et la tâche continue (PHX-11) ; en dernier recours, une copie intacte du noyau prend sa place (PHX-16).
2. **F10 :** sans réseau d'abord, ou avec une carte PCIe précise ?
3. **Faut-il ordonnancer les tâches sur les autres cœurs ?** Tranché le 24 décembre 2026 : **oui** (CPU-01).

---

## 9. Vérifié et exact dans le registre

- SSR de 64 Kio, `TcpStateStore` de 386 Kio (64 × 6 176 octets), état TCP vidé avant la bascule (`transient_drain.rs:64`).
- Aucun fichier Coq dans le dépôt.
- `e1000` limité à `0x100E`.
- Aucun hook d'injection dans l'image `pure`.
- Pas encore de démo réseau externe (`make demo-phoenix-net` n'existe pas).

---

## 10. Ordre proposé

1. **PRV-06** : relancer TLC et publier la sortie.
2. **PRV-01 à PRV-04** : nuancer l'introduction, refaire les mesures sur le code actuel.
3. PHX-08, garder les programmes quand le noyau est remplacé, puis démo réseau externe et F10.
