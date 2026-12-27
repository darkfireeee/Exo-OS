# Le modèle d'ExoShield

ExoShield arrête d'abord ce que ses règles reconnaissent (`servers/exo_shield/src/conduct.rs`). Le modèle appris complète ces
règles pour les mélanges qu'elles ne voient pas. Il est petit exprès : 40 arbres de trois questions sur ce que le noyau a compté,
avec des nombres entiers. Le serveur sait dire quel compte a pesé le plus.

| Fichier | Rôle |
|---|---|
| `collect.py` | Démarre des machines Exo-OS, y lance des commandes honnêtes et des attaques, et note ce que le noyau a compté |
| `traces.csv` | Ce qui a été relevé : une ligne par commande, rien n'est inventé |
| `train.py` | Entraîne, mesure sur ce que le modèle n'a jamais vu, et écrit `servers/exo_shield/src/learned.rs` |

```bash
python3 tools/ngav/collect.py --iso target/verify/compat.iso --disk target/verify/compat-disk.img >> tools/ngav/traces.csv
```

```bash
python3 tools/ngav/train.py tools/ngav/traces.csv servers/exo_shield/src/learned.rs
```

Résultat du 27 décembre 2026, sur 6 818 commandes dont 1 448 attaques : 32 genres d'attaques et 34 genres de travail honnête, plus
ce qu'on tape d'ordinaire. Chaque commande est jugée par un modèle qui ne l'a pas vue.

| | Attaques trouvées | Commandes honnêtes retenues à tort |
|---|---|---|
| Règles seules (les 2 494 premières commandes, avant qu'un modèle existe) | 75 % | 0 sur 2 041 |
| Règles seules, sur toutes les commandes | 61 % | 15 sur 5 370 |
| Modèle | 99 % | 0 sur 5 370 |
| Règles et modèle, pour un genre d'attaque **jamais** vu | 75 % | — |
| Modèle, pour un genre de travail honnête **jamais** vu | — | 26 sur 1 433 |

Les 26 erreurs sont six conversions d'images et vingt « longues journées » : un programme qui reste ouvert et fait dix travaux à la
suite. Ce sont deux genres que le modèle doit avoir vus. Le modèle d'avant, qui n'avait vu aucune longue journée, en retenait
25 sur 65, dont l'audit de sécurité lui-même. Les autres genres (compiler, faire un album, tenir une base de données, mettre à jour,
tourner les journaux, naviguer, fusionner des dossiers…) passent sans que le modèle les connaisse.

Les 15 erreurs des règles sont aussi de longues journées : le programme a lu plus de douze fichiers d'une personne, puis envoyé
autant d'octets, qui venaient d'ailleurs. De l'extérieur, rien ne distingue cela d'un vol. Le programme n'est pas tué : il attend, et
la personne répond une fois pour toutes (`admin release NUMÉRO always`).

Le chiffre des attaques jamais vues était de 89 % sur les premières traces. Il a baissé parce que les nouvelles viennent d'un système
où un modèle travaillait déjà : il arrêtait l'attaque tôt, et la ligne ne montre que ce début. Un modèle qui ne connaît pas ce genre
juge donc sur moins, alors qu'en vrai il regarderait encore après.

Le gain vient surtout de l'attaque `cautious`, qui connaît les règles et fait un peu de tout en restant sous chaque seuil. Le seuil
est placé au-dessus du plus mauvais résultat d'une commande honnête, et personne n'est retenu pour moins de six fichiers abîmés ou
32 Kio envoyés.

Limites : les commandes honnêtes viennent du même banc d'essai que les attaques (`tests/exo-compliance/src/ngav.rs`), pas des années
d'usage. Une attaque répartie sur plusieurs commandes, que la personne lance une à une, n'est pas vue comme une seule. Deux lignes
ont été retirées : une conversion d'images dite honnête, qui écrivait en fait des images illisibles.

Quand un programme honnête est retenu à tort, `exo shield activity` donne ses comptes : ils s'ajoutent à `traces.csv` avec `good`.
