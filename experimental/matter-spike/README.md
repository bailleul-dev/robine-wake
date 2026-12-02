# matter-spike

Contrôleur Matter jetable : il appaire un variateur et pilote son cluster Level
Control. Il répond à une seule question avant tout changement dans le
firmware : le Pi peut-il être le seul contrôleur Matter de la chambre, en Rust
pur ? Le protocole d'essai et les résultats sont dans
[ACC-005](../../docs/specs/v2/accessories/ACC-005-variateur-matter.md).

Le crate a sa propre table `[workspace]` : le `Cargo.lock` de la racine n'est
pas touché et rien d'ici n'entre dans l'image.

## Appareil déjà sur le réseau

```sh
cargo run -- ip [CODE_PIN] [ADRESSE] [ENDPOINT]
```

Sans argument, la commande vise l'appareil de test de rs-matter sur la même
machine (code `20202021`, `[::1]:5540`, endpoint 1). Pour le lancer, depuis un
clone de <https://github.com/project-chip/rs-matter> :

```sh
cargo run --manifest-path examples/Cargo.toml --bin dimmable_light
```

L'appareil garde son appairage dans `$TMPDIR/rs-matter` : supprimer ce dossier
pour le remettre en état d'usine.

## Variateur sorti d'usine, en Bluetooth

```sh
cargo run -- ble CODE SSID MOT_DE_PASSE [ENDPOINT]
```

`CODE` est le contenu du QR code (`MT:...`) ou le code à 11 ou 21 chiffres de
l'étiquette. La commande cherche le variateur en BLE, lui transmet le réseau
Wi-Fi, puis le retrouve par mDNS. Elle demande BlueZ avec le BLE actif et
l'accès au D-Bus système ; elle allume l'adaptateur Bluetooth s'il est éteint.

Le mot de passe Wi-Fi passe en argument : il reste dans l'historique du shell.

## Cibles du Pi

```sh
cargo build --release --target aarch64-unknown-linux-musl
cargo build --release --target arm-unknown-linux-musleabihf
```

L'éditeur de liens est celui de la racine du dépôt (`rust-lld`, sans
compilateur C).
