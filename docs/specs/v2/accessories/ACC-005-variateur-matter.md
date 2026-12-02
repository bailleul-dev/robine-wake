# ACC-005 — Variateur Matter

## Statut

Brouillon — 2026-12-02. Étape 0 (essai go/no-go) en cours : les jalons sans
matériel sont passés, ceux qui demandent le variateur attendent sa livraison.
Rien n'est implémenté dans le firmware.

## Décision

Le retrait des accessoires lumineux du périmètre v2 (ACC-001, 2026-10-17) est
levé pour Matter uniquement. Philips Hue reste retiré.

La raison du retrait était de garder le réveil autonome et hors ligne. Elle
tient toujours : le variateur est piloté en local, sans cloud ni autre
contrôleur, et sa panne ne touche jamais le réveil sonore (`ACC-005.1`).

## Objectif

Piloter un variateur secteur Matter sur Wi-Fi (SONOFF MINI-DIM, luminosité
seule) comme lumière de la chambre. Le Pi est le seul contrôleur Matter : il
appaire le variateur lui-même et lui envoie les commandes de niveau.

- **Programmes** : coucher de soleil, respiration et aube en monochrome, plus
  l'extinction. La lecture suit son enveloppe de luminosité.
- **Plafonds** : un pourcentage maximum par programme, appliqué par le Pi. La
  lampe est puissante ; le soir elle ne dépasse jamais son plafond.
- **Rôle** : une fois appairé, le variateur remplace le ruban LED, qui n'est
  plus piloté. Sans variateur appairé, rien ne change.

## Appairage

- **Bluetooth (chemin principal)** : le Pi trouve le variateur sorti d'usine en
  BLE avec le code de son étiquette, ouvre la session PASE, lui transmet le
  réseau Wi-Fi du Pi, puis le retrouve par mDNS pour la session CASE.
- **IP (second chemin)** : si le variateur est déjà sur le Wi-Fi et annonce
  `_matterc._udp`, le Pi l'appaire sans Bluetooth.
- **Fenêtre BLE** : BlueZ reste en `ControllerMode = bredr` en fonctionnement
  normal. Le BLE n'est actif que pendant l'appairage (180 s au plus), sans
  appairage ni découverte entrants, puis la configuration audio est rétablie.
- **Refus** : pas d'appairage pendant une session de réveil ni pendant un flux
  audio Bluetooth.
- **Cibles** : l'image `rpi0` n'a pas de Bluetooth ; elle ne propose que le
  chemin IP.

## Implémentation

- Contrôleur : `rs-matter` (Apache-2.0), crypto RustCrypto, client GATT sur
  `zbus`. Aucune dépendance C, conformément à PRD-002.
- Un crate `robine-matter` est le seul à nommer les types de `rs-matter`, dont
  l'API n'est pas stable.
- mDNS : le répondeur de `rs-matter` n'est pas lancé. Le daemon résout
  `_matter._tcp` avec `mdns-sd`, qu'il utilise déjà (PLT-003).
- Commandes : uniquement `MoveToLevelWithOnOff`, avec des cibles absolues
  calculées depuis l'horloge monotone. Une commande perdue est rattrapée par la
  suivante.
- Attestation de l'appareil : acceptée sans vérification, `rs-matter` ne
  sachant pas encore la valider. Le code d'appairage reste la preuve de
  possession.

## Exigences

- `ACC-005.1` — Une panne, une lenteur ou l'absence du variateur ne retarde ni
  l'audio ni les échéances de la session de réveil.
- `ACC-005.2` — Aucune commande envoyée au variateur ne dépasse le plafond du
  programme en cours.
- `ACC-005.3` — Le code d'appairage, le mot de passe Wi-Fi et les clés de la
  fabric ne sont jamais journalisés, exportés ni renvoyés par l'API (DAT-002).
- `ACC-005.4` — Hors de la fenêtre d'appairage, la configuration Bluetooth est
  identique à celle d'AUD-003.
- `ACC-005.5` — Sans variateur appairé, les trames envoyées au ruban LED sont
  identiques à celles d'avant cette fonction.
- `ACC-005.6` — Le mot de passe Wi-Fi n'est envoyé au variateur que si celui-ci
  voit le réseau.

## Étape 0 : essai go/no-go

L'essai est dans `experimental/matter-spike/`. Aucun code du firmware n'est
écrit tant que les jalons G2a à G6 ne sont pas consignés ici.

| Jalon | Essai | Critère | Résultat |
|---|---|---|---|
| G0 | Lier le contrôleur (IP et BLE) pour `aarch64-unknown-linux-musl` et `arm-unknown-linux-musleabihf` avec `rust-lld` | Aucun compilateur C | **Passé** — 2026-12-02 |
| G1 | Appairer et piloter l'exemple `dimmable_light` de rs-matter sur la même machine | `MoveToLevelWithOnOff` puis lecture de `CurrentLevel` | **Passé** — 2026-12-02 |
| G2a | PC avec BlueZ : variateur sorti d'usine, BLE, envoi du Wi-Fi, CASE | 3 réussites sur 3 | En attente du variateur |
| G2b | Même essai sur le Pi 3 avec l'image réelle et la fenêtre BLE | 3 sur 3 ; A2DP inchangé ensuite | En attente |
| G2c | Appairage par IP après « Enable Pairing Mode » dans eWeLink | Informatif | En attente |
| G3 | Redémarrer le contrôleur, couper puis remettre le variateur | CASE rétabli en moins de 15 s | En attente |
| G4 | Lire `MinLevel` et `MaxLevel`, essayer les niveaux 1 à 254 avec la lampe | Niveau minimum stable noté | En attente |
| G5 | Aube de 20 min par segments, puis en une seule transition | Pas de saut visible | En attente |
| G6 | Respiration `0-4-0-6` pendant 10 min sous 10 % | Moins de 2 % de commandes perdues, sans scintillement | En attente |

### Résultats du 2026-12-02

- **G0** : `rs-matter` 0.5.1 (features `os`, `rustcrypto`, `log`, `zbus`) et
  `mdns-sd` 0.21 se lient en statique musl sans compilateur C. Binaire d'essai
  complet : 3,25 Mo en aarch64, 3,29 Mo en ARMv6 ; 1,6 Mo avec le chemin IP
  seul. Le surcoût dans le daemon reste à mesurer : il partage déjà `mdns-sd`,
  mais pas la crypto de `rs-matter` (versions majeures différentes de `sha2`
  et `hmac`).
- **G1** : PASE, émission des certificats, CASE et `CommissioningComplete` en
  moins d'une seconde sur la boucle locale. Trois cibles (64, 200, 2) relues à
  l'identique après leur transition.
- **Points d'API vérifiés** : la session PASE reste ouverte entre les deux
  phases (`CommissionResult::pase_session_id`), ce qui permet les appels
  `NetworkCommissioning` ; `rs-matter` accepte les adresses résolues par un
  autre mDNS (`try_deposit_mdns_resolve`).
- **Non vérifié** : le chemin BLE compile et se lie mais n'a tourné contre
  aucun appareil. Le contrôleur et l'appareil de G1 sont tous deux `rs-matter` :
  l'interopérabilité avec un appareil commercial reste à prouver (G2a).

### Replis

- G2a échoue dans le client GATT de `rs-matter` : écrire la colle GATT sur
  `zbus`.
- `rs-matter` échoue contre le variateur : corriger, ou essayer sa branche
  `main`. Il n'existe pas d'autre contrôleur en Rust pur (`matter-controller`
  dépend de `ring`, `btleplug` de libdbus).
- La bascule de BlueZ en mode `le` échoue sur le Pi : `dual` permanent, avec
  appairage BLE fermé et scan limité à la fenêtre.
- G6 échoue seul : respiration en mode fixe (fondu, palier, fondu).

## Critères d'acceptation

- Variateur débranché pendant un réveil : l'alarme sonne à l'heure, un seul
  événement `matter_light_failed`.
- Coucher de soleil avec un plafond de 30 % : le niveau lu ne dépasse jamais
  30 % de la plage du variateur.
- Appairage BLE depuis l'état d'usine, puis lecture audio Bluetooth : le
  téléphone se reconnecte comme avant.
- Réinitialisation d'usine du réveil : le variateur est désappairé et le ruban
  reprend la main.

## Questions ouvertes

- Le MINI-DIM s'annonce-t-il en BLE depuis l'état d'usine avec le code de son
  étiquette, et combien de temps ?
- Quel est son niveau minimum stable avec la lampe réelle ?
- La bascule de `bluetoothd` en mode `le` puis le retour sont-ils propres sur la
  puce combinée du Pi ?
