# Robine Wake

Réveil connecté respectueux de la vie privée, pour Raspberry Pi 3 et HiFiBerry
DAC+, avec un variateur Matter pour la lumière de la chambre, AirPlay 2, un
récepteur Bluetooth et un bouton déporté LoRa.

Le firmware est écrit en Rust sur un système Buildroot minimal. Il reprend 1:1
le comportement du firmware v1 Elixir/Nerves, sauf là où la v1 avait des bugs
([parité](docs/PARITY_V1.md)). La v1 est conservée dans
[`legacy/elixir/`](legacy/elixir/README.md), uniquement pour revenir en arrière
si besoin ; elle n'est plus maintenue ni testée en CI.

Cibles Buildroot : QEMU (`qemu`), Raspberry Pi 3 (`rpi3`) et Raspberry Pi Zero / Zero 2W (`rpi0`).

Les spécifications sont dans [`docs/specs`](docs/specs/) : celles de la v1
(numérotées, elles font foi pour le comportement) et celles du firmware Rust
dans [`docs/specs/v2`](docs/specs/v2/README.md).

## Prérequis

- Les dépendances hôtes de Buildroot (`gcc`, `g++`, `make`, `patch`, `perl`,
  `python3`, `rsync`, `bc`, `cpio`, `unzip`, `file`, `wget`).
- `rustup` : la toolchain Rust est figée par `rust-toolchain.toml` et
  s'installe seule au premier `cargo`.
- QEMU n'est pas requis : Buildroot construit le sien (`output/<carte>/host`).

## Construire et lancer

```sh
make image                 # image QEMU virt (BOARD=qemu par défaut)
make qemu                  # démarre ; Ctrl-A X pour quitter

make image BOARD=rpi3      # image carte SD Raspberry Pi 3
make qemu BOARD=rpi3       # la même image dans QEMU raspi3b
```

Le premier build télécharge Buildroot 2026.02.3 (vérifié par SHA-256) dans
`.cache/`, la toolchain Bootlin et le noyau.

Sous QEMU, le réveil est joignable sur l'hôte :

- interface web : <http://localhost:4000>
- SSH : `ssh -p 2222 root@localhost` (clés `~/.ssh/id_*.pub` copiées au build)

## Développer le démon

```sh
make test                                   # tests du workspace sur l'hôte
cargo run -p robine-daemon                  # lance le démon sur l'hôte (:4000)
make deploy HOST=localhost SSH_PORT=2222    # remplace le démon sans reconstruire l'image
```

`make deploy` ne fonctionne qu'avec une image en mode développement
(`BR2_PACKAGE_ROBINE_WAKE_DEV_MODE`). C'est le cas par défaut pour QEMU et
rpi0. Pour rpi3, il faut construire avec `DEV=1`.

## Déployer sur le Pi 3

L'image rpi3 est une image de release : sans mode développement, et signée
avec la clé de release de la v1 pour que le Pi fasse confiance à une seule clé.
Elle fait sonner le haut-parleur du HAT (HiFiBerry DAC+, `mpg123` / `aplay`,
volume par `amixer` comme la v1). La lumière guide (ruban WS2812B piloté par
un ESP32 sur la mini UART) est désactivée : pour la rebrancher, décommenter
`ROBINE_GUIDE_LIGHT_DEVICE` dans
`br-external/board/rpi3/rootfs_overlay/etc/robine-wake/env.board`.
Le démon supervise les deux récepteurs musicaux de la v1 :
AirPlay 2 (`robine-airplayd`, `air_play.rs`) et le récepteur A2DP Bluetooth
(D-Bus, BlueZ, BlueALSA et un agent d'appairage qui accepte tout,
`bluetooth_audio.rs`). Le réveil leur prend toujours le haut-parleur : un
récepteur qui ne libère pas ALSA en 1 s est tué.

Variables lues dans le `.env` à la racine du dépôt, comme pour la v1 :

| Variable | Rôle |
|---|---|
| `ROBINE_FWUP_PRIVATE_KEY` | chemin de la clé privée fwup de la v1. Sa clé publique est `br-external/board/rpi3/fwup-release-key.pub`. Elle est obligatoire sans `DEV=1`. |
| `ROBINE_WIFI_SSID`, `ROBINE_WIFI_PASSPHRASE` | Wi-Fi intégré à l'image. Sans elles, la connexion passe par Ethernet uniquement. `/data/network/wpa_supplicant.conf` est prioritaire s'il existe. |

### Passer de la v1 (Nerves) au Rust

Les partitions diffèrent, donc `make update` ne peut pas faire ce passage :
on réécrit la carte entière, `/data` compris.

```sh
make image BOARD=rpi3                      # output/rpi3/images/robine-wake.fw
make backup-v1 HOST=robine-wake.local      # alarmes, réglages, sons → output/backup-v1/<date>
# éteindre le Pi, mettre la carte SD dans le lecteur
make burn BOARD=rpi3 DEVICE=/dev/sdX       # demande confirmation
# remettre la carte, démarrer : le slot est validé après /health (fw-validate)
make restore-v1 HOST=robine-wake.local     # dernière sauvegarde, ou BACKUP=output/backup-v1/<date>
```

`restore-v1` installe `robine_wake.json` dans `/data/robine-wake/`, que le
démon Rust lit tel quel (`schema_version: 1`), et copie les sons importés dans
`/data/sounds`. Les autres fichiers de la v1 sont gardés dans
`/data/robine-wake/v1`.

Vérifier ensuite :
- `ssh root@robine-wake.local` ;
- `curl http://robine-wake.local:4000/health`, qui doit montrer `audio.state` à
  `available` ;
- une alarme réglée 2 minutes plus tard : elle sonne, la lampe fait l'aube
  (variateur appairé), et le dismiss arrête les deux.

### Mises à jour suivantes

```sh
make image BOARD=rpi3
make update BOARD=rpi3 HOST=robine-wake.local   # A/B signé, refusé pendant un réveil
```

Le nouveau slot démarre une fois en `tryboot`. Sans `/health` dans les
120 s, le Pi revient de lui-même au slot précédent.

### Revenir à la v1

Flasher le firmware Nerves signé (`make firmware` puis `make burn-sd` dans
`legacy/elixir/`). Puis remettre la sauvegarde v1 dans `/data` par `sftp`.

### Console et dépannage

La console du noyau est sur l'HDMI (`tty1`), sans login. Pour un login sur la console :
`touch /data/console` par SSH, puis redémarrer.

- **LED PWR et ACT** : allumées pendant le démarrage, puis éteintes par
  `fw-validate` dès que `/health` répond. Si elles restent allumées, le Pi
  tourne mais le démon ne répond pas.
- **Réseau** : l'Ethernet et le Wi-Fi démarrent en parallèle (services
  `network` et `wifi`, logs dans `/run/log/`). Un câble suffit donc pour
  retrouver le Pi.
- **`/data/log/boot.0.txt`** : à 30 s, 3 min et 10 min de chaque démarrage, un
  relevé (cmdline, slots, adresses, logs des services, dmesg), avec les cinq
  derniers démarrages. Il se lit par SSH, ou sur un PC en montant la partition
  ext4 `robine-data` de la carte.

## Organisation

```text
crates/robine-core/     domaine pur sans I/O (`no_std + alloc`, `std` par défaut)
crates/robine-ports/    traits d'interface matérielle / système
crates/robine-daemon/   démon Rust complet (HTTP, SSE, MCP, mDNS, audio ALSA, lumière guide, LoRa, CLI)
crates/robine-api/      protocole de commandes v1 de l'app (no_std), partagé par les firmwares
crates/robine-airplay/  récepteur AirPlay 2 audio (no_std, sans E/S)
crates/robine-airplay-bench/  banc d'essai AirPlay sur PC (développement)
crates/robine-airplayd/ récepteur AirPlay 2 du Pi, supervisé par le démon (paquet Buildroot robine-airplayd)
firmware/esp32/         firmware ESP32 sans OS (hors workspace, chaîne Xtensa)
br-external/            arbre BR2_EXTERNAL : defconfigs, cartes, paquets
assets/web/             bundle web de l'app (make expo-web), servi par le démon
assets/sounds/          sons intégrés et leur manifeste
docs/                   spécifications v1 et v2, parité, connaissances matériel
mobile/                 app iOS / Android (Expo, Gleam)
website/                site et documentation (Astro / Starlight)
hardware/               cartes, boîtier, firmware du bouton déporté
legacy/elixir/          firmware v1 Elixir/Nerves (lecture seule)
experimental/           prototypes jetables
Makefile, apps.mk       point d'entrée unique (Buildroot, QEMU, tests, déploiement, apps)
```

## App mobile, site et bouton

- **App mobile** ([`mobile/`](mobile/README.md), Expo / React Native en
  Gleam) : `make expo-web` produit le bundle web dans `assets/web`,
  `make expo-iphone` l'installe sur un iPhone, `make ios-beta` l'envoie sur
  TestFlight et `make play-store` sur Google Play.
- **Site et documentation** ([`website/`](website/README.md)) :
  `make site-dev`, `make site-build`, `make site-deploy`.
- **Bouton déporté** ([`hardware/remote_button/`](hardware/remote_button)) :
  `make button-build`, `make button-upload PORT=…`.
