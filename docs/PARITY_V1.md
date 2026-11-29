# Parité 1:1 avec le firmware v1 (Elixir/Nerves)

La v1 (`lib/robine_wake/*`, `lib/robine_wake_web/router.ex`, `config/*.exs`) est
la référence : le firmware Rust du Pi 3 doit se comporter pareil, vu de l'app,
du réseau et du matériel. Ce tableau suit chaque module de la v1.

Légende : ✅ conforme · 🟡 partiel (voir note) · ⏳ en cours · ❌ absent · — sans objet

## Domaine (crate `robine-api` / `robine-core`, partagé avec l'ESP32)

| Module v1 | Rust | État | Notes |
|---|---|---|---|
| `alarm.ex` | `robine-core/src/alarm.rs` | ✅ | `camera_enabled: false` : `dismiss_policy` forcé à `manual` |
| `wake_session.ex` | `robine-core/src/session.rs` | ✅ | 90 min audibles, failed_safe, phase forte, test_mode, effets lumière |
| `nap.ex` | `robine-core/src/nap.rs` | ✅ | |
| `settings.ex` | `robine-api/src/device.rs` | ✅ | 500 sessions, purge à 30 jours, tri, réglage smartphone |
| `scheduler.ex` | `robine-api/src/device.rs` | ✅ | rattrapage, sessions `missed`, `scheduler_status` |
| `session_recovery.ex` | `robine-api/src/device.rs` | ✅ | reprise de `audible_ms` et du snooze au boot, quelle que soit l'horloge |
| `remote_button.ex` | `robine-api/src/device.rs` | ✅ | `transport: lora` sur le Pi |
| `command_cache.ex` | `robine-api/src/command.rs` | ✅ | 256 entrées, toutes les réponses gardées (l'ESP32 ne garde pas les lectures, `Limits::cache_reads`) |
| `bluetooth/command.ex` (opérations) | `robine-api/src/command.rs` + `robine-daemon/src/pi.rs` | ✅ | même enveloppe, mêmes opérations dans le même ordre |

## Pi (crate `robine-daemon`)

| Module v1 | Rust | État | Notes |
|---|---|---|---|
| `router.ex` | `http.rs` | ✅ | routes, enveloppes `{data}`, statuts, CSRF, 404 JSON, `/legacy` |
| `csrf.ex` | `http.rs` (`protect_csrf`) | ✅ | jeton par démarrage |
| `mcp.ex`, `mcp/rate_limiter.ex` | `mcp.rs` | ✅ | 10 outils, validation des arguments, origine, 120 req/min |
| `event_stream.ex` | `events.rs` + `http.rs` | ✅ | `ready`, rejeu de 64, keep-alive 15 s |
| `event_log.ex` | `event_log.rs` | ✅ | |
| `diagnostics.ex` | `http.rs` (`diagnostics`) | ✅ | |
| `health.ex` | `health.rs` | ✅ | |
| `update_policy.ex` | `health.rs` + `cli.rs can-update` | ✅ | |
| `clock_quality.ex`, `clock.ex` | `clock.rs` | ✅ | non fiable au boot, NTP ou confirmation, collant |
| `auth.ex` | `auth.rs` | ✅ | statut et effacement (aucune route ne vérifie de mot de passe en v1) |
| `persistence.ex` | `v1file.rs` | ✅ | même fichier `robine_wake.json` (schéma 1), écriture atomique 0600 |
| `night_radio.ex` + rfkill | `night_radio.rs` | ✅ | |
| `guide_light.ex` + UART | `guide_light.rs` | ✅ | `light_off`/`start_dawn` pilotés par les effets de session |
| `sound_library.ex` | `sounds.rs` | ✅ | mêmes codes d'erreur d'import |
| `audio.ex`, `audio/driver/alsa.ex` | `audio.rs` + `host.rs` | ✅ | arbitrage AirPlay/BT, retries `[0, 250, 1000, 3000]` ms |
| `breathing.ex`, `audio/meditation_dsp.ex` | `breathing.rs`, `meditation_dsp.rs` | ✅ | DSP identique au bit près (empreintes de la v1) ; une interruption par le réveil coupe le son sans fondu |
| `light_ambience.ex`, `audio/rain_dsp.ex` | `ambience.rs`, `rain_dsp.rs` | ✅ | un programme sans `duration_ms` ne joue pas d'ambiance (la v1 plante) |
| `air_play.ex` (`robine-airplayd`) | `air_play.rs` + paquet `robine-airplayd` | ✅ | suspension 1 s puis kill -9, session gardée |
| `bluetooth_audio.ex` (BlueZ, BlueALSA) | `bluetooth_audio.rs` + bluez-alsa5 | ✅ | BT sur la PL011 (`krnbt=on`), lumière guide sur `ttyS0`, `core_freq=250` comme la v1 |
| `lora/*` (SX1276) | `lora.rs`, `sx1276.rs` | ✅ | enveloppe v1, cache 5 min / 32, mêmes registres ; JSON illisible → `invalid_lora_request` (la v1 plante) ; pas encore essayé sur la radio |
| `firmware.ex` | `health.rs` (`firmware`) + `robine-fw` | ✅ | A/B fwup, tryboot, validation |
| `network.ex` | `health.rs` (`network`) + services runit | ✅ | |
| `camera*`, `bed_detector.ex` | — | — | `camera_enabled: false` en production v1 |
| `bluetooth/server.ex`, BlueHeron (BLE GATT) | — | — | `bluetooth_enabled: false` sur la cible v1 |

## Écarts assumés

- **Réveil sans caméra.** Comme la v1 en production, la caméra est désactivée.
  `/api/simulation/observation` et `/api/camera/calibrate` répondent donc 404.
- **Pas de contrôle BLE.** C'est déjà le cas sur la cible v1 : le contrôleur
  Bluetooth sert au récepteur audio.
- **Corrected v1 bugs (decision of 2026-11-29).** Where v1 crashes or races,
  Rust keeps the corrected behaviour:
  - **Alarm during breathing:** the alarm cuts the breathing sound at once.
    v1's background fade can get the alarm sound refused (`stale_session`).
  - **Light program without `duration_ms`:** it plays no ambience. In v1 the
    ambience server crashes and the request gets no JSON reply.
  - **Unreadable LoRa JSON:** it is answered with `invalid_lora_request`. In
    v1 the LoRa server crashes and the packet gets no reply.
  - **Linux SPI/IO errors:** their text is the system's, not Elixir's `inspect`.

## Remains to be validated on the Pi

The HiFiBerry speaker, the ESP32 guide light on `ttyS0`, the SX1276 radio and
Bluetooth A2DP: tested only with simulators and in QEMU (no sound card, no
peripherals there).
