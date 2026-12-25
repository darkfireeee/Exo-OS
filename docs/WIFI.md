# Wi-Fi : où on en est

*Écrit le 24 décembre 2026.*

**Exo-OS ne se connecte à aucun Wi-Fi aujourd'hui.** Il lui manque un pilote de carte. La moitié logicielle est faite, et vérifiée contre le vrai programme des bornes (`hostapd`).

## Ce qui est fait : `libs/exo-wifi`

- Trouver les réseaux autour et choisir le plus fort.
- S'y associer avec un mot de passe WPA2, et reconnaître un mauvais mot de passe.
- Chiffrer et déchiffrer chaque trame (AES).
- Suivre les changements de clés de la borne.
- Remarquer que la borne ne répond plus.

Un pilote n'aura qu'à envoyer et recevoir des trames, choisir le canal et donner l'heure.

## Comment c'est vérifié

`scripts/wifi/run_wifi_check.py` compile `hostapd` et le fait parler à notre code. Les trames passent par le réseau local de la machine au lieu des ondes, et le banc joue l'attaquant au milieu. 19 points passent, dont :

- la dernière réponse perdue (attaque KRACK) ;
- les trames répétées, modifiées bit par bit, découpées, ou envoyées en clair ;
- la clé des autres stations utilisée contre la nôtre ;
- des annonces de réseau truquées.

Le banc a été vérifié lui aussi : cinq défauts mis exprès dans le code sont tous vus.

Ce banc ne prouve **rien** sur une carte, une antenne ou une portée : ni QEMU ni Bochs n'ont de carte Wi-Fi.

## Ce qui manque

| Élément | Détail |
|---|---|
| **Pilote d'une carte** | Il faut une vraie carte pour l'écrire et l'essayer |
| Brancher `exo-wifi` au serveur réseau | Après le pilote : `network_server` parle déjà à des cartes Ethernet, la station lui en donnera une |
| Choisir un réseau et taper son mot de passe | Commande du shell, puis écran du bureau |
| WPA3 | Les réseaux « WPA2/WPA3 » marchent ; les réseaux WPA3 seuls sont refusés |
| Trames de gestion protégées | Sans elles, n'importe qui à proximité peut couper la connexion |
| Débit | 54 Mbit/s au plus : les modes plus rapides (Wi-Fi 4 et suivants) ne sont pas demandés |

## Quelle carte acheter

Une carte PCIe **Atheros de la famille `ath9k`** (AR9280, AR9380 ou AR9462). Je ne l'ai pas essayée, mais :

- elle n'a **pas besoin d'un micrologiciel** du fabricant, contrairement aux cartes Intel et Realtek récentes ;
- son pilote Linux est publié sous une licence libre permissive (ISC) et peut servir de documentation ;
- elle se prête à QEMU : la vraie carte peut être confiée à la machine virtuelle (VFIO), ce qui permet d'écrire le pilote sans redémarrer un PC à chaque essai.
