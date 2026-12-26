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

Deux mesures comptent : les attaques trouvées dans une famille que le modèle n'a **jamais** vue, et les commandes honnêtes
retenues par erreur. Le seuil est placé au-dessus du plus mauvais résultat d'une commande honnête.

Limite : les commandes relevées sont celles du banc d'essai (`tests/exo-compliance/src/ngav.rs`), pas des années d'usage. Quand un
programme honnête est retenu à tort, `exo shield activity` donne ses comptes : ils s'ajoutent à `traces.csv` avec `good`.
