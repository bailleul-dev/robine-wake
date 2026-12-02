//// The Matter dimmer that takes the LED strip's place as the light of the
//// room, once paired with the clock.

import gleam/dynamic/decode.{type Decoder}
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
  )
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
  )

pub fn paired(dimmer: Dimmer) -> Bool {
  dimmer.link != Unpaired
}

pub fn decoder() -> Decoder(Dimmer) {
  use link <- defaulted("link", "unpaired", decode.string)
  use transports <- defaulted("transports", [], decode.list(decode.string))
  use pairing <- defaulted("pairing", NoPairing, pairing_decoder())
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
  ))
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
