# Experimental

> **Rien dans ce dossier ne fait partie du produit.**
>
> Ce sont des prototypes jetables. Ils ne sont pas compilés par la CI,
> pas inclus dans le firmware, pas déployés dans la démo, pas couverts
> par la traçabilité des exigences. Ils peuvent être supprimés sans préavis.

| Dossier | Objet | Statut |
|---|---|---|
| [`esp8266-hello/`](esp8266-hello/README.md) | Premier firmware Rust sans OS sur NodeMCU ESP8266 (LED + série) | essai de chaîne d'outils avant l'ESP32-S3 |
| [`matter-spike/`](matter-spike/README.md) | Contrôleur Matter minimal : appairage (IP ou BLE) et Level Control d'un variateur | essai go/no-go de [ACC-005](../docs/specs/v2/accessories/ACC-005-variateur-matter.md) |

Le produit est le firmware Rust à la racine du dépôt ; la v1 Elixir/Nerves est
dans `legacy/elixir/`.
