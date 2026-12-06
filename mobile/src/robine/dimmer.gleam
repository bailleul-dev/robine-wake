//// The Matter dimmer that takes the LED strip's place as the light of the
//// room, once paired with the clock.

import gleam/dynamic/decode.{type Decoder}
import gleam/int
import gleam/list
import gleam/option.{type Option}
import robine/decoding.{defaulted, optional}

pub type Dimmer {
  Dimmer(
    /// Whether this clock can drive a dimmer at all.
    supported: Bool,
    link: Link,
    pairing: Pairing,
    ceilings: Ceilings,
    /// How bright the lamp is, in percent of what the dimmer can do: the
    /// level set by hand, else the last one the dimmer acknowledged.
    percent: Option(Int),
    /// What the lamp turns on at from its own switch: the reading light in
    /// the evening, everything in the day.
    switch: Switch,
    /// The brightest level the dimmer goes to.
    top: Int,
    /// Whether the lamp was calibrated.
    calibrated: Bool,
  )
}

pub type Switch {
  Switch(evening_start: String, evening_end: String, now_percent: Int)
}

pub type Link {
  Unpaired
  /// Paired, not reached yet since the clock started.
  Connecting
  Reachable
  Unreachable
}

pub type Pairing {
  /// No pairing was tried since the clock started.
  NoPairing
  InProgress(stage: String)
  Succeeded
  Failed(code: String)
}

/// How bright each light program may get, in percent of what the dimmer can
/// do: the lamp behind it is a powerful one.
pub type Ceilings {
  Ceilings(sunset: Int, breathing: Int, dawn: Int)
}

pub const absent =
  Dimmer(
    supported: False,
    link: Unpaired,
    pairing: NoPairing,
    ceilings: Ceilings(sunset: 30, breathing: 10, dawn: 100),
    percent: option.None,
    switch: Switch(
      evening_start: "19:00",
      evening_end: "07:00",
      now_percent: 100,
    ),
    top: 254,
    calibrated: False,
  )

pub fn paired(dimmer: Dimmer) -> Bool {
  dimmer.link != Unpaired
}

pub fn decoder() -> Decoder(Dimmer) {
  use link <- defaulted("link", "unpaired", decode.string)
  use transports <- defaulted("transports", [], decode.list(decode.string))
  use pairing <- defaulted("pairing", NoPairing, pairing_decoder())
  use manual <- optional("manual_percent", decode.int)
  use level <- optional("level", decode.int)
  use shown <- optional("percent", decode.int)
  use top <- defaulted("device", 254, {
    use top <- defaulted("max_level", 254, decode.int)
    decode.success(top)
  })
  use calibrated <- defaulted("settings", False, {
    use start <- optional("start_level", decode.int)
    use curve <- optional("curve", decode.list(decode.int))
    decode.success(option.is_some(start) || option.is_some(curve))
  })
  use now_percent <- defaulted("switch_percent", 100, decode.int)
  use #(evening_start, evening_end) <- defaulted(
    "settings",
    #("19:00", "07:00"),
    {
      use start <- defaulted("evening_start", "19:00", decode.string)
      use end <- defaulted("evening_end", "07:00", decode.string)
      decode.success(#(start, end))
    },
  )
  use ceilings <- defaulted("settings", absent.ceilings, {
    use sunset <- defaulted("sunset_percent", 30, decode.int)
    use breathing <- defaulted("breathing_percent", 10, decode.int)
    use dawn <- defaulted("dawn_percent", 100, decode.int)
    decode.success(Ceilings(sunset:, breathing:, dawn:))
  })
  let link = case link {
    "connecting" -> Connecting
    "up" -> Reachable
    "down" -> Unreachable
    _ -> Unpaired
  }
  decode.success(Dimmer(
    supported: !list.is_empty(transports) || link != Unpaired,
    link:,
    pairing:,
    ceilings:,
    // The clock tells it on the lamp's own curve; an older one does not.
    percent: shown
      |> option.or(manual)
      |> option.or(option.map(level, level_percent)),
    switch: Switch(evening_start:, evening_end:, now_percent:),
    top: int.clamp(top, 10, 254),
    calibrated:,
  ))
}

/// A Level Control level (0 off, 1 to 254) as a share of what the dimmer
/// can do.
pub fn level_percent(level: Int) -> Int {
  case level {
    level if level <= 0 -> 0
    level if level >= 254 -> 100
    level -> int.max(1, { level * 100 + 127 } / 254)
  }
}

/// The next share by hand: 1 % at a time near the bottom, where a powerful
/// lamp changes most, then 10 % at a time; 0 is off.
pub fn manual_step(percent: Int, up: Bool) -> Int {
  let next = case up, percent {
    True, percent if percent < 5 -> percent + 1
    True, percent if percent < 10 -> 10
    True, percent -> percent - percent % 10 + 10
    False, percent if percent <= 5 -> percent - 1
    False, percent if percent <= 10 -> 5
    False, percent if percent % 10 == 0 -> percent - 10
    False, percent -> percent - percent % 10
  }
  int.clamp(next, 0, 100)
}

/// `null` while no pairing was tried.
fn pairing_decoder() -> Decoder(Pairing) {
  decode.one_of(
    {
      use stage <- decode.field("stage", decode.string)
      use error <- optional("error", decode.string)
      decode.success(case stage, error {
        "done", _ -> Succeeded
        "failed", option.Some(code) -> Failed(code)
        "failed", option.None -> Failed("dimmer_pairing_failed")
        stage, _ -> InProgress(stage)
      })
    },
    [decode.success(NoPairing)],
  )
}

/// The next ceiling down or up: by ones at the very bottom, where a strong
/// lamp is still bright, then by fives.
pub fn step(percent: Int, up: Bool) -> Int {
  let next = case up, percent {
    True, percent if percent < 5 -> percent + 1
    True, percent -> percent - percent % 5 + 5
    False, percent if percent <= 5 -> percent - 1
    False, percent if percent % 5 == 0 -> percent - 5
    False, percent -> percent - percent % 5
  }
  case next {
    next if next < 1 -> 1
    next if next > 100 -> 100
    next -> next
  }
}

pub fn describe_stage(stage: String) -> String {
  case stage {
    "preparing" -> "Préparation…"
    "scanning" -> "Recherche du variateur…"
    "pase" -> "Variateur trouvé, vérification du code…"
    "commissioning" -> "Association en cours…"
    "wifi_sending" -> "Envoi du Wi-Fi au variateur…"
    "wifi_joining" -> "Le variateur rejoint le Wi-Fi…"
    "case" -> "Dernière vérification sur le réseau…"
    _ -> "Association en cours…"
  }
}

/// What to tell of a refusal or of a failed pairing, when it is one of the
/// dimmer's.
pub fn describe_error(code: String) -> Option(String) {
  case code {
    "invalid_setup_code" ->
      option.Some("Ce code n’est pas un code Matter. Vérifiez l’étiquette.")
    "dimmer_not_found" ->
      option.Some(
        "Variateur introuvable. Mettez-le en mode association, près du réveil.",
      )
    "dimmer_ambiguous" ->
      option.Some(
        "Plusieurs appareils répondent à ce code. Utilisez le code du QR.",
      )
    "pase_failed" ->
      option.Some("Le variateur a refusé ce code. Vérifiez l’étiquette.")
    "ble_unavailable" ->
      option.Some("Le Bluetooth du réveil n’est pas disponible.")
    "wifi_credentials_unavailable" ->
      option.Some("Le réveil ne connaît pas de Wi-Fi à donner au variateur.")
    "wifi_network_not_visible" ->
      option.Some(
        "Le variateur ne voit pas le Wi-Fi du réveil. Il lui faut du 2,4 GHz.",
      )
    "wifi_auth_failed" ->
      option.Some("Le variateur n’a pas pu se connecter au Wi-Fi.")
    "wifi_join_failed" -> option.Some("Le variateur n’a pas rejoint le Wi-Fi.")
    "dimmer_pairing_timeout" ->
      option.Some("Le variateur n’a pas répondu à temps.")
    "dimmer_pairing_cancelled" -> option.Some("Association annulée.")
    "dimmer_pairing_failed" -> option.Some("L’association a échoué.")
    "dimmer_pairing_in_progress" ->
      option.Some("Une association est déjà en cours.")
    "dimmer_already_paired" ->
      option.Some("Un variateur est déjà associé au réveil.")
    "dimmer_not_paired" -> option.Some("Aucun variateur n’est associé.")
    _ -> option.None
  }
}
