# ACC-005 — Variateur Matter

## Statut

Implémenté, non validé sur matériel — 2026-12-02. Le firmware contient le
contrôleur, les programmes, l'appairage par le réseau et par Bluetooth LE. Les
jalons sans matériel sont passés ; ceux qui demandent le variateur (G2a à G6)
restent à passer, et l'appairage BLE n'a tourné contre aucun appareil.
L'application mobile a sa carte « Variateur Matter » (saisie du code, étapes
de l'appairage, plafonds, retrait) dans l'onglet du réveil ; elle compile et
ses tests passent, mais n'a pas été regardée sur un téléphone. L'appairage se
fait aussi par l'API (voir « Essai sur le variateur »).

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
- Daemon : `dimmer_program.rs` (courbes vers commandes), `dimmer_light.rs`
  (lumière de la pièce, opérations), `matter_driver.rs` et
  `wifi_credentials.rs`. Features Cargo `matter` et `matter-ble` (par défaut) ;
  le Pi Zero, sans Bluetooth, se compile avec `matter` seul.
- Appairage persistant : `/data/robine-wake/robine_wake_matter.json` (0600),
  la fabric du contrôleur et le variateur. Jamais exporté.
- Bluetooth : pendant un appairage BLE seulement, `bluetoothd` est relancé
  avec `/etc/bluetooth/main-matter.conf` (`ControllerMode = dual`, sans agent,
  ni découvrable ni appairable), puis rendu au récepteur A2DP. La musique
  Bluetooth est coupée pendant cette fenêtre. Le mode `le` strict a été écarté
  avant essai : il impose de couper puis de rallumer le BR/EDR de la puce
  combinée, pour un gain nul puisque aucun agent ne tourne.
- IPv6 : `CONFIG_IPV6=y` dans le noyau (Matter passe par le lien local).
- Radio nocturne : les radios restent allumées pendant un appairage, tant
  qu'un programme joue sur le variateur, et dans les trois minutes qui
  précèdent une alarme (raisons `dimmer_pairing`, `light_program`,
  `alarm_soon`).

## API

Opérations du protocole de commandes (API-002), offertes par un firmware
compilé avec `matter` :

| Opération | Corps | Effet |
|---|---|---|
| `light.dimmer.pair` | `code` (QR `MT:…` ou code à 11/21 chiffres), `transport` (`auto`, `ble`, `ip`), `wifi` (`ssid`, `passphrase`), `address`, `endpoint` | Répond tout de suite ; l'avancement est dans l'état |
| `light.dimmer.pairing.cancel` | — | Abandonne l'appairage en cours |
| `light.dimmer.remove` | — | Oublie le variateur ; le ruban reprend la main |
| `light.dimmer.test` | `percent` (1 à 100) ; ou, pour l'étalonnage, `level` (1 à 254, niveau brut) avec `from_off` (éteindre d'abord) ou `kick` (niveau d'allumage si la lampe est noire) | Tient le pourcentage 10 s, hors plafonds ; le niveau brut 2 min |
| `light.dimmer.set` | `percent` (0 à 100, 0 éteint), ou `on: true` (allume au niveau de l'heure, comme l'interrupteur) | Règle la lampe à la main, hors plafonds ; arrête le programme en cours et tient ce niveau jusqu'au suivant (`manual_percent` dans l'état) |
| `light.dimmer.status` | — | L'état `light_dimmer` |
| `settings.light_dimmer.set` | `sunset_percent`, `breathing_percent`, `dawn_percent`, `min_level`, `start_level`, `curve` (trois niveaux croissants), `breathing_style`, `evening_start`, `evening_end` (HH:MM), `timezone` | Plafonds par programme, et soirée de l'interrupteur |

Seul `code` est requis pour appairer. Avec `auto`, le variateur est cherché
6 s sur le réseau, puis en Bluetooth LE. Sans champ `wifi`, il reçoit le réseau
du Pi, lu dans `/data/network/wpa_supplicant.conf` puis
`/etc/wpa_supplicant.conf`.

État `light_dimmer` : `paired`, `link` (`unpaired`, `connecting`, `up`,
`down`), `transports`, `pairing` (`stage`, `error`, `detail`), `device`,
`level`, `percent` (la luminosité sur la courbe de la lampe), `settings`. Étapes : `preparing`, `scanning`, `pase`,
`commissioning`, `wifi_sending`, `wifi_joining`, `case`, `done`, `failed`.

Erreurs : `invalid_setup_code`, `dimmer_not_found`, `dimmer_ambiguous`,
`pase_failed`, `ble_unavailable`, `wifi_credentials_unavailable`,
`wifi_network_not_visible`, `wifi_auth_failed`, `wifi_join_failed`,
`dimmer_pairing_timeout`, `dimmer_pairing_cancelled`, `dimmer_pairing_failed`,
`dimmer_pairing_in_progress`, `dimmer_already_paired`, `dimmer_not_paired`,
`wake_session_active`, `light_unavailable`.

Santé : clé `matter_light`. Journal : `matter_light_paired`,
`matter_light_removed`, `matter_light_failed`.

Écarts avec le plan initial : pas de `ScanNetworks` avant l'envoi du Wi-Fi (le
variateur répond `NetworkNotFound` à `ConnectNetwork`, rendu en
`wifi_network_not_visible`) ; pas de refus `bluetooth_audio_streaming` (le
daemon ne sait pas si un flux joue, la fenêtre BLE coupe la musique) ; pas de
réglage `switch_on_percent`.

## Étalonnage de la lampe

Une lampe à LED derrière un variateur secteur reste souvent noire dans le bas
de la plage, s'allume plus haut qu'elle ne tient, et ne suit pas le niveau en
proportion. Trois réglages la décrivent :

- `min_level` : dernier niveau noir ; la lumière la plus faible est juste
  au-dessus.
- `start_level` : niveau nécessaire pour s'allumer depuis le noir. Une
  commande plus faible vers une lampe noire passe d'abord par lui pendant
  0,8 s ; l'`OnLevel` de l'interrupteur ne descend jamais sous lui. C'est la
  seule exception à `ACC-005.2`.
- `curve` : niveaux qui paraissent à 25, 50 et 75 % entre la plus faible et la
  plus forte lumière. Les pourcentages (plafonds, programmes, réglage à la
  main) suivent des segments droits entre ces points ; sans courbe, le niveau
  est proportionnel, comme avant.

La carte « Variateur Matter » les mesure à l'œil, sans instrument : allumage
depuis le noir, minimum stable, puis trois comparaisons « à mi-chemin ».

Non vérifié sur la lampe réelle : la durée de 0,8 s suffit-elle à l'amorcer ?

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
- **Daemon** (mesuré après implémentation) : 4,10 Mo → 5,87 Mo pour le Pi 3
  avec `matter` et `matter-ble` (+1,77 Mo, sous le budget de 2,5 Mo) ; 4,56 Mo
  pour le Pi Zero avec `matter` seul.
- **Bout en bout sur la machine de développement** : le daemon appaire
  l'exemple `dimmable_light` par `light.dimmer.pair`, joue un coucher de soleil
  et une respiration sous leurs plafonds, retrouve l'appareil après un
  redémarrage, puis le retire. Test `crates/robine-matter/tests/loopback.rs`.
- **Non vérifié** : le chemin BLE compile et se lie mais n'a tourné contre
  aucun appareil. La fenêtre BLE n'a tourné que contre un faux BlueZ. Le
  contrôleur et l'appareil de G1 sont tous deux `rs-matter` :
  l'interopérabilité avec un appareil commercial reste à prouver (G2a).

### Essai sur le variateur

Il faut une image complète (`make image BOARD=rpi3` puis `make update`) :
`make deploy` ne remplace que le daemon, sans l'IPv6 du noyau ni
`main-matter.conf`.

```sh
# Appairer depuis l'état d'usine (BLE, Wi-Fi du Pi)
curl -X POST http://robine-wake.local:4000/api/v1/command -H 'content-type: application/json' \
  -d '{"v":1,"op":"light.dimmer.pair","body":{"code":"CODE-DE-L-ETIQUETTE"}}'
# Suivre l'appairage
curl -X POST http://robine-wake.local:4000/api/v1/command -H 'content-type: application/json' \
  -d '{"v":1,"op":"light.dimmer.status","body":{}}'
# Essayer un niveau, puis un programme
curl -X POST http://robine-wake.local:4000/api/v1/command -H 'content-type: application/json' \
  -d '{"v":1,"op":"light.dimmer.test","body":{"percent":20}}'
curl -X POST http://robine-wake.local:4000/api/v1/command -H 'content-type: application/json' \
  -d '{"v":1,"op":"light.program","body":{"program":"sunset","duration_ms":600000}}'
```

En cas d'échec, `pairing.error` et `pairing.detail` de l'état disent où.

`scripts/dimmer-trial` enchaîne ces appels (`HOST` et `PORT` désignent le
réveil) :

```sh
scripts/dimmer-trial pair CODE-DE-L-ETIQUETTE   # suit les étapes jusqu'à done ou failed
scripts/dimmer-trial test 20                    # G4 : un niveau tenu 10 s
scripts/dimmer-trial ceilings 30 10 100         # plafonds coucher, respiration, aube
scripts/dimmer-trial sunset 2                   # niveau commandé toutes les 5 s
scripts/dimmer-trial dawn 20                    # G5
scripts/dimmer-trial breathing 10               # G6
scripts/dimmer-trial restart                    # G3 : délai du lien après redémarrage
scripts/dimmer-trial logs                       # journal du daemon, par ssh
```

### Essai du contrôleur seul (G2a, depuis un PC)

L'exemple `dimmer` de `robine-matter` est le contrôleur sans le daemon. Il
sert à séparer une panne de la pile Matter d'une panne de la fenêtre BLE du
Pi. BlueZ doit tourner sur le PC (`systemctl start bluetooth`) ; le Wi-Fi
transmis est celui du `.env`.

```sh
cargo build -p robine-matter --features ble --example dimmer
scripts/with-env target/debug/examples/dimmer pair CODE-DE-L-ETIQUETTE ble
target/debug/examples/dimmer sweep            # G4 : 1, 2, 3, 5 ... 254, 3 s chacun
target/debug/examples/dimmer ramp 1 254 1200  # G5 : une seule transition de 20 min
target/debug/examples/dimmer breathe 25 600   # G6 : commandes non acquittées comptées
target/debug/examples/dimmer unpair           # avant d'appairer depuis le Pi
```

`ROBINE_MATTER_LOG=debug` affiche les journaux de `rs-matter`. L'appairage
est gardé dans `./robine_matter_trial.json` (`ROBINE_MATTER_STATE`). Un
variateur appairé ainsi doit être retiré (`unpair`) ou réinitialisé avant de
l'appairer depuis le réveil.

### Replis

- G2a échoue dans le client GATT de `rs-matter` : écrire la colle GATT sur
  `zbus`.
- `rs-matter` échoue contre le variateur : corriger, ou essayer sa branche
  `main`. Il n'existe pas d'autre contrôleur en Rust pur (`matter-controller`
  dépend de `ring`, `btleplug` de libdbus).
- La fenêtre BLE ne rend pas proprement la main au récepteur A2DP : `dual`
  permanent dans `main.conf`, avec scan limité à l'appairage.
- G6 échoue seul : respiration en mode fixe (fondu, palier, fondu).

## Application mobile

`mobile/src/robine/dimmer.gleam` décode `light_dimmer` et porte les messages
des refus ; la carte n'apparaît que si le réveil annonce au moins un transport
d'appairage. Le code de l'étiquette se saisit à la main (pas de scan du QR).
Les plafonds se règlent par pas de 1 % sous 5 %, de 5 % au-dessus.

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
- Le redémarrage de `bluetoothd` pour la fenêtre BLE, puis le retour au
  récepteur A2DP, sont-ils propres sur la puce combinée du Pi ?
- Le variateur rouvre-t-il son appairage après `light.dimmer.remove`, ou
  faut-il le réinitialiser à la main ?

## Interrupteur mural

Le variateur garde lui-même le niveau auquel il s'allume (`OnLevel` de Level
Control) : son interrupteur ne dépend pas du réveil. Le réveil y écrit le
plafond `sunset_percent` (coucher de soleil, lecture) pendant la soirée
(`evening_start` à `evening_end`, 19:00 à 07:00 par défaut, fuseau
`timezone`), 100 % le reste du temps. Il recalcule ce niveau au moins chaque
minute et ne l'écrit que s'il change, puis à chaque redémarrage du daemon.
`switch_percent` dans l'état donne le niveau de l'heure.

La vérification périodique lit `OnOff` et `CurrentLevel` : un allumage ou une
extinction à l'interrupteur apparaît dans `level` en moins d'une minute.
Vérifié en boucle locale contre `dimmable_light` (`tests/loopback.rs`).

Un appui long sur l'interrupteur descend jusqu'au minimum du variateur, plus
bas que `min_level` : la lampe est noire et le variateur se dit allumé (vu le
2026-12-08). Quand la vérification la trouve ainsi, sans programme ni essai de
niveau en cours, le réveil la remonte au niveau d'allumage de l'heure
(`switch_percent`), en moins d'une minute : sa plus faible lumière ne se voit
pas en plein jour (vu le 2026-12-10). Sans `min_level`, rien n'est touché.

## Partage avec un second contrôleur

`light.dimmer.share` (corps vide) ouvre le variateur appairé à un second
contrôleur pendant 10 minutes (`OpenCommissioningWindow`), par exemple le
prototype ESP32-S3. L'état porte alors `share` :

```json
{"code":"1234-567-8901","stage":"open","detail":null,"expires_in_s":597}
```

`stage` vaut `opening`, `open` ou `failed` ; le code ne marche qu'une fois
`open`. Le second contrôleur l'appaire par le réseau, et les deux pilotent
ensuite le variateur. Une nouvelle demande remplace la précédente. Refusé
avec `dimmer_not_paired` ou `light_unavailable`. `share` redevient `null` au
bout des 10 minutes. `scripts/dimmer-trial share` affiche le code.

Vérifié en boucle locale contre `dimmable_light` (`tests/loopback.rs`), pas
encore sur le variateur réel.

