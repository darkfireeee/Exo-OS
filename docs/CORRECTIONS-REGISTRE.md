# Corrections à apporter — registre de consensus et code

- **Source analysée :** « Registre Consolidé des Décisions — Consensus Multi-IA (Exo-OS) » (audit de `351d3f19`).
- **Code de référence :** `main` à `d2e3a5a` (22 décembre 2026).
- **Usage :** cocher une ligne quand elle est corrigée, avec le commit en face.

**Niveau de preuve :** `Exécuté` = observé dans QEMU ou en lançant la commande. `Lu` = lu dans le code, non exécuté.
**Gravité :** celle d'`AGENTS.md` §5 (CRITICAL, MAJOR, MINOR).

---

## 1. Résultat principal : l'image `pure` ne survit pas à une vraie faute Ring 0

Test du 22 décembre 2026 : la faute est injectée **depuis l'hôte** par le stub GDB de QEMU, dans une image `make iso-release` par défaut (`EXO_PROFILE=pure`), sans aucun hook d'injection (`S0 PASS`).

| Cas | Ce qui est injecté | Shell après | Verdict |
|---|---|---|---|
| `control` | Rien | Répond | Le banc fonctionne |
| `switch` | Rien ; `exo phoenix switch` | Répond | **La bascule volontaire marche** |
| `heal` | Bascule, puis corruption de `.text`, puis bascule | Répond, `.text` réparé | **La réparation marche** |
| `heal-cold` | Corruption de `.text` **avant** la 1re bascule | Répond, `.text` **toujours corrompu** | **Échec silencieux** (`RESULT=PASS`) |
| `ud2` | Exception `#UD` dans un appel système | Mort | **Échec** |
| `pf` | Défaut de page dans un appel système | Mort | **Échec** |
| `text` | Fonction noyau corrompue, puis exécutée | Mort, `.text` toujours corrompu | **Échec** |
| `deadlock` | Boucle infinie, interruptions coupées | Mort après 60 s | **Échec**, aucune détection |

Pour `ud2`, `pf` et `text`, le noyau affiche ceci, puis le vCPU 0 reste dans `halt_cpu` avec les interruptions coupées :

```text
[ExoPhoenix] Kernel A effondré: Invalid Opcode kernel
[ExoPhoenix] ExoFS propre vérifié, image Kernel A rechargée
[ExoPhoenix] Kernel A relancé depuis image saine
[ExoPhoenix] RESURRECTION_OK
```

**Ce qui est défendable aujourd'hui :** bascule commandée, redémarrage borné des services et réparation de `.text` pendant une bascule commandée.
**Ce qui ne l'est pas :** « survie à une faute Ring 0 ».

Rejouer un cas :

```bash
make iso-release
```

```bash
python3 scripts/qemu/run_phoenix_pure_injection.py --case ud2 --smp 4 --out target/qemu/injection
```

Rapports et sorties brutes : [`docs/avancement/phoenix_pure_injection_2026-12-22/`](avancement/phoenix_pure_injection_2026-12-22/).

**Limites du test :** QEMU en émulation (TCG), pas de KVM ni de matériel réel. Noyau non signé, faute de clé dans l'environnement de test. Les durées en TCG ne sont pas comparables aux mesures KVM.

---

## 2. ExoPhoenix (code)

- [ ] **PHX-01 · CRITICAL · Exécuté — Une vraie exception Ring 0 arrête le cœur en annonçant un succès.**
  `resurrection.rs:88` renvoie vers `exophoenix_resurrection_landing_pad` (`:273`), qui affiche `RESURRECTION_OK` puis appelle `halt_cpu()` (`arch/x86_64/mod.rs:85`).
  *Correction :* tout de suite, ne plus afficher de succès sur ce chemin. Ensuite, implémenter une vraie reprise (voir question 1, §8).
- [ ] **PHX-02 · CRITICAL · Exécuté — La vérification ne regarde pas le code qui tourne.**
  `verify_seeded_kernel_a_image()` (`forge.rs:371`) contrôle l'image embarquée, jamais le `.text` en mémoire. Le message « image Kernel A rechargée » (`resurrection.rs:85`) est faux : rien n'est rechargé.
  *Correction :* appeler la vérification et la réparation du miroir sur ce chemin, ou corriger le message.
- [ ] **PHX-03 · CRITICAL · Exécuté — Une corruption antérieure à la première bascule devient la référence.**
  Le miroir est scellé à la première bascule (`handoff.rs:922`) en copiant le `.text` vivant (`golden_mirror.rs:249`). Un code déjà corrompu est donc scellé comme sain.
  *Correction :* sceller au démarrage, avant le premier processus utilisateur, et ajouter `heal-cold` comme test de non-régression.
- [ ] **PHX-04 · MAJOR · Exécuté — Un blocage avec interruptions coupées n'est jamais détecté.**
  Le chien de garde dépend de l'interruption timer, masquable (`irq.rs:65`). À expiration, il écrit seulement `HANDOFF_FREEZE_REQ` (`exonmi.rs:470`) et boucle ; aucun composant actif ne prend le relais (PHX-05).
  *Correction :* source NMI indépendante (compteur PMU en NMI, ou IPI NMI envoyée par un autre cœur).
- [ ] **PHX-05 · MAJOR · Lu + binaire — Kernel B ne tourne pas.**
  `stage0_init()` (`stage0/mod.rs:193`), seul point d'entrée de la boucle `sentinel::run_forever()`, n'a aucun appelant. Aucun symbole `sentinel::` ne figure dans le binaire `pure`, ce qui est cohérent avec du code éliminé à l'édition de liens. Le démarrage n'appelle que `stage0_init_all_steps(true)` (`boot_seq.rs:132`).
  *Correction :* démarrer réellement Kernel B sur un cœur réservé, ou retirer « dual-kernel » des affirmations.
- [ ] **PHX-06 · MAJOR · Lu — Un `panic!` Rust arrête directement la machine** (`boot_seq.rs:220` à `:240`), sans passer par ExoPhoenix.
- [ ] **PHX-07 · MAJOR · Lu — Le test F1 ne prouve pas la survie.**
  `#UD` : la reprise est armée juste avant la faute (`fault_inject.rs:186`) et le gestionnaire saute l'instruction (`resurrection.rs:168`). Blocage : la boucle injectée attend un drapeau que le gestionnaire NMI positionne (`fault_inject.rs:260`), et la NMI est envoyée par le test lui-même.
  *Correction :* remplacer F1 par les cas `ud2`, `pf`, `text` et `deadlock` du nouveau banc.
- [ ] **PHX-08 · MAJOR · Lu — Le chemin « reconstruction par la forge » ne peut pas réussir.**
  `register_ring1_driver_reload_hook` (`forge.rs:45`) n'est jamais appelé et la table des pilotes ne contient que `BlobId::ZERO` (`hardware_scan.rs:194`). `reconstruct_kernel_a()` échoue donc dès qu'un périphérique PCI existe.
  *Correction :* supprimer ce code ou le terminer.

---

## 3. Preuves et chiffres publics

- [ ] **PRV-01 · MAJOR — Affirmation centrale à corriger** dans `README.md:31`, `CLAIMS.md:5` et `docs-en/security/exophoenix.md:137` : « Ring 0 fault survival » (voir §1).
- [ ] **PRV-02 · MAJOR — Les temps sont présentés trop favorablement** (`README.md:39`, `CLAIMS.md:27-29`, `docs-en/security/exophoenix.md:165`).

  | Affiché | Ce que dit le rapport de mesure |
  |---|---|
  | Bascule 10–12 ms | Médianes ; p95 à **34,1 ms** (Strate 1) |
  | Résurrection 74–169 ms | **3 cycles** ; services tués par `SIGKILL`, pas une faute noyau |
  | Reconvergence TCP 354 ms | **1 mesure**, qui inclut le compositeur et Wayland |

  *Correction :* publier médiane, p95, nombre de cycles et échecs, comme l'exige le registre §3.1.
- [ ] **PRV-03 · MAJOR — Les mesures ne viennent pas de l'image livrée.** Build `compat` avec `phoenix-fault-injection` (`Makefile:564`), au commit `200f513f`. Le code a beaucoup changé depuis : à refaire.
- [ ] **PRV-04 · MAJOR — Le log brut n'est pas publié.** Le rapport cite `target/qemu/phoenix-kvm-vtd.log`, hors dépôt. `.gitignore:27` exclut tous les `*.log`.
  *Correction :* versionner les preuves en `.txt` ou ajouter une exception.
- [ ] **PRV-05 · MINOR — Mauvaise commande de reproduction.** `CLAIMS.md:27` indique `make qemu` ; la mesure vient de `make qemu-phoenix-kvm`.
- [ ] **PRV-06 · MAJOR — Les 565 M d'états TLA+ ne sont étayés par aucun log.** Le nombre n'apparaît que dans `docs/Exo-OS-TLA+/redme_final_test.md:83`. Le seul artefact de la composition, `ExoOS_Full_TTrace_1776453584.bin` (17 avril 2026), contient un **contre-exemple**. On ignore quelle propriété est violée et si le modèle a été corrigé depuis.
  De plus, `S_GLOBAL_4` (`ExoOS_Full.tla:76`) n'est vérifié par aucun des deux fichiers `.cfg`.
  *Correction :* relancer TLC, publier la sortie, et retirer « 0 violation » d'ici là.
- [ ] **PRV-07 · MAJOR — La « preuve » de mai 2026 est inexacte.** `docs/avancement/exophoenix_release_resurrection_2026-05-05/README.md:9` et `:13` disent que Kernel B a détecté l'arrêt et que Kernel A a redémarré. Le code déclenche une division par zéro, affiche le message, puis quitte QEMU. Les fichiers `.log` cités ne sont pas dans le dépôt.
- [ ] **PRV-08 · MINOR — Taille du noyau.** « 29,5 MiB » est une erreur d'unité : 29 539 176 octets = 28,2 Mio. Le binaire `pure` actuel fait 27 929 304 octets (26,6 Mio, non signé).
- [ ] **PRV-09 · MINOR — Lignes de code.** `README.md:33` et `CLAIMS.md:14` : 177 000 lignes et 775 fichiers. Mesuré : environ 174 000 lignes et 764 fichiers, tests compris.

---

## 4. CI

Le workflow `ExoOS Audit` n'a **aucun succès** sur ses 87 exécutions enregistrées.

- [ ] **CI-01 · MAJOR · Exécuté — `cargo-check` :** `--locked` échoue car `.gitignore:3` exclut `Cargo.lock`. Seul celui de la racine est suivi.
  *Correction :* versionner les 5 manquants : `exo-boot/`, `libs/`, `libs/wayland-rs/`, `tests/exo-compliance/`, `userspace/`. Avec eux, toutes les étapes du job passent en local.
- [ ] **CI-02 · MAJOR · Exécuté — `cargo-deny` :** `cargo-deny-action@v1` (`audit.yml:46`) est trop ancienne pour lire `unmaintained = "all"`.
  *Correction :* passer à `@v2`, sans toucher à `deny.toml`. Avec `cargo-deny` 0.22.3 : tout est vert.
- [ ] **CI-03 · MINOR — Workflows inutiles.** `ethicalcheck.yml` (scanner d'API web) échoue à chaque push observé et `neuralegion.yml` reste en file d'attente. À supprimer.
- [ ] **CI-04 · MINOR —** `CLAIMS.md:47` présente `cargo-deny` comme « non installé localement » alors que le job échoue.

---

## 5. Registre : points périmés ou inexacts

- [ ] **REG-01 — §3.2, taille d'ExoFS.** Hors tests, lignes vides et commentaires : environ 110 000 → **60 000** lignes depuis `351d3f19` (noyau entier : 216 000 → 167 000).
- [ ] **REG-02 — §3.2, élagage.** `numa/`, `relation/`, `observability/`, `audit/` et `export/` sont déjà supprimés, comme l'ancien pipeline de récupération. `io/` n'existe plus. Du `fsck`, il ne reste que des drapeaux et constantes. « Sortir `export/` et `fsck` » n'a donc plus d'objet.
- [ ] **REG-03 — §3.2, « dépendance circulaire » : argument en partie faux.** L'image de Kernel A est embarquée dans le binaire et n'est jamais mise en cache (`forge.rs:113-122`) ; le rechargement des pilotes est inactif (PHX-08). La vraie dépendance : 7 binaires de services lus depuis ExoFS avant la première bascule (`golden_mirror.rs:154`). La décision peut rester, sa justification est à réécrire.
- [ ] **REG-04 — §3.2, fusion `exofs/crypto` :** déjà commencée. `xchacha20`, `entropy` et `key_derivation` délèguent à `security/crypto`. Candidats à la suppression, sans référence par nom de module hors de `crypto/` (à confirmer) : `crypto_audit`, `crypto_shredding`, `key_rotation`, `object_key`, soit environ 2 200 lignes.
- [ ] **REG-05 — §4.2, VT-d.** La lecture de la table DMAR (unités DRHD) existe déjà (`intel_vtd.rs:753`). Il manque **RMRR** (seul le type 0 est lu, `:805`) et la sortie du passthrough.
- [ ] **REG-06 — §4.1 et §6, phase 2.** Injecter une faute dans l'image `pure` ferait échouer la démo (§1). La phase doit commencer par **implémenter la reprise**, puis la démontrer. Le délai J16–J40 est à revoir.
- [ ] **REG-07 — §2, hygiène.** `CLAIMS.md` et la version `0.2.0` sont faits. À noter comme acquis.

---

## 6. Bare-metal (F10) : pièges à ajouter

- [ ] **HW-01 · MAJOR · Lu — VT-d ne couvre que les bus PCI 0 à 3** (`STATIC_CONTEXT_BUSES = 4`, `intel_vtd.rs:195`). Sur une vraie machine, un NVMe ou une carte réseau sur un bus supérieur verrait ses DMA bloqués.
- [ ] **HW-02 · MAJOR · Lu — « Refus par défaut » très permissif.** Tout périphérique de classe stockage, réseau, affichage, audio, pont, entrée ou USB passe en passthrough (`intel_vtd.rs:740` et `:884`).
- [ ] **HW-03 · MAJOR · Lu — Sans passthrough matériel (`ECAP.PT`), la traduction n'est jamais activée** (`intel_vtd.rs:859`). Seul `tes=0` dans le log le signale.
- [ ] **HW-04 · MAJOR · Lu — La SSR (`0x0100_0000`) n'est pas réservée auprès de l'UEFI.** `exo-boot` n'alloue à adresse fixe que pour KASLR (`exo-boot/src/main.rs:141`).
- [ ] **HW-05 · MAJOR — La checklist demande l'impossible.** `BM-04` exige un FLR PCIe sur `e1000`, or le pilote ne reconnaît que `0x100E` (82540EM), une carte PCI classique sans FLR. Une carte « VirtIO » physique (`:14`) n'est pas non plus un choix réaliste.
  *Correction :* décider entre F10 sans réseau et une carte PCIe documentée (par exemple i210 ou 82574L, à valider).

---

## 7. Documentation

- [ ] **DOC-01 · MAJOR —** `docs/PITCH_ONE_PAGER.md:3` annonce encore « A formally verified, capability-based microkernel ».
- [ ] **DOC-02 · MINOR —** `docs-en/architecture/repository-layout.md:17` dit encore « hybrid microkernel ».
- [ ] **DOC-03 · MINOR —** « Ring 1 » subsiste sur 57 lignes de `README.md` et `docs-en/`, alors que le terme retenu est « Strate 1 ».
- [ ] **DOC-04 · MINOR —** `docs/` contient encore 617 fichiers suivis, sans `docs/archive/`.
- [ ] **DOC-05 · MINOR —** Manquent : `SECURITY.md`, SBOM, README d'une page (287 lignes aujourd'hui) et les 4 documents vitrine.
- [ ] **DOC-06 · MINOR —** `CLAIMS.md:60` cite le tag `v0.2-std-green`, absent de GitHub.

---

## 8. Questions à trancher

1. **Que doit faire ExoPhoenix après une vraie faute ?**
   - **A. Tuer la tâche fautive et continuer.** Le plus court. Couvre `ud2` et `pf` dans un appel système, si aucun verrou noyau n'est tenu.
   - **B. Démarrer réellement Kernel B sur un cœur réservé.** Correspond à la promesse du projet, mais c'est un vrai chantier.
   - *Recommandation :* A d'abord, avec réparation du miroir et arrêt franc si un verrou est tenu. B ensuite.
2. **F10 :** sans réseau d'abord, ou avec une carte PCIe précise ?
3. **Les autres cœurs travaillent-ils ?** Dans tous les échantillons, les vCPU 1 à 3 étaient au repos dans la boucle finale de `ap_entry`. À vérifier : si seul le cœur 0 exécute les tâches, son arrêt fige tout le système.

---

## 9. Vérifié et exact dans le registre

- SSR de 64 Kio, `TcpStateStore` de 386 Kio (64 × 6 176 octets), état TCP vidé avant la bascule (`transient_drain.rs:64`).
- Aucun fichier Coq dans le dépôt.
- `e1000` limité à `0x100E`.
- Aucun hook d'injection dans l'image `pure`.
- Pas encore de démo réseau externe (`make demo-phoenix-net` n'existe pas).

---

## 10. Ordre proposé

1. **CI-01, CI-02** : CI verte.
2. **PRV-01, PRV-02, PRV-06, DOC-01** : aligner le discours public.
3. **PHX-01 à PHX-03** : ne plus annoncer de faux succès, sceller le miroir au démarrage.
4. **Question 1**, puis PHX-04 à PHX-08.
5. Démo réseau externe, puis VT-d et F10.
