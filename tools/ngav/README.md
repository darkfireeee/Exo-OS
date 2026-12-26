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

Résultat du 26 décembre 2026, sur 5 744 commandes dont 1 195 attaques : 31 genres d'attaques et 32 genres de travail honnête, plus
ce qu'on tape d'ordinaire. Chaque commande est jugée par un modèle qui ne l'a pas vue.

| | Attaques trouvées | Commandes honnêtes retenues à tort |
|---|---|---|
| Règles seules (les 2 494 premières commandes, avant qu'un modèle existe) | 75 % | 0 sur 2 041 |
| Modèle | 99 % | 0 sur 4 549 |
| Règles et modèle, pour un genre d'attaque **jamais** vu | 76 % | — |
| Modèle, pour un genre de travail honnête **jamais** vu | — | 3 sur 1 181 |

Les trois erreurs sont des conversions d'images : un genre que le modèle doit avoir vu. Les treize autres nouveaux genres (compiler,
faire un album, tenir une base de données, mettre à jour, tourner les journaux, naviguer, fusionner des dossiers…) passent sans que
le modèle les connaisse.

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
