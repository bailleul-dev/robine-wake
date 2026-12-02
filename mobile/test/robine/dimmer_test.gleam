import gleam/dynamic/decode
import gleam/json
import gleam/option.{None, Some}
import robine/command
import robine/dimmer
import robine/snapshot

/// Firmware without a Matter controller: no dimmer to show.
pub fn dimmer_is_absent_from_an_older_clock_test() {
  let decoder = decode.at(["body"], snapshot.decoder())
  let assert Ok(clock) = json.parse(read_fixture("state_fixture.json"), decoder)
  assert clock.dimmer == dimmer.absent
  assert !clock.dimmer.supported

  // Built without the controller: the ceilings are there, nothing to pair.
  let text =
    "{\"light_dimmer\":{\"paired\":false,\"link\":\"unpaired\",\"transports\":[],\"pairing\":null,\"settings\":{\"sunset_percent\":20}}}"
  let assert Ok(clock) = json.parse(text, snapshot.decoder())
  assert !clock.dimmer.supported
  assert clock.dimmer.ceilings
    == dimmer.Ceilings(sunset: 20, breathing: 10, dawn: 100)
}

pub fn decodes_a_dimmer_through_its_pairing_test() {
  let read = fn(dimmer_json) {
    let assert Ok(clock) =
      json.parse("{\"light_dimmer\":" <> dimmer_json <> "}", snapshot.decoder())
    clock.dimmer
  }
  let waiting =
    read(
      "{\"paired\":false,\"link\":\"unpaired\",\"transports\":[\"ip\",\"ble\"],\"pairing\":null}",
    )
  assert waiting.supported
  assert !dimmer.paired(waiting)
  assert waiting.pairing == dimmer.NoPairing

  let joining =
    read(
      "{\"link\":\"unpaired\",\"transports\":[\"ip\",\"ble\"],\"pairing\":{\"stage\":\"wifi_joining\",\"error\":null,\"detail\":null}}",
    )
  assert joining.pairing == dimmer.InProgress("wifi_joining")

  let failed =
    read(
      "{\"link\":\"unpaired\",\"transports\":[\"ip\"],\"pairing\":{\"stage\":\"failed\",\"error\":\"pase_failed\",\"detail\":\"Error::Invalid\"}}",
    )
  assert failed.pairing == dimmer.Failed("pase_failed")

  let paired =
    read(
      "{\"paired\":true,\"link\":\"down\",\"transports\":[\"ip\"],\"pairing\":{\"stage\":\"done\",\"error\":null},\"level\":12,\"settings\":{\"sunset_percent\":15,\"breathing_percent\":4,\"dawn_percent\":80,\"min_level\":null,\"breathing_style\":\"pulse\"}}",
    )
  assert dimmer.paired(paired)
  assert paired.link == dimmer.Unreachable
  assert paired.pairing == dimmer.Succeeded
  assert paired.ceilings == dimmer.Ceilings(sunset: 15, breathing: 4, dawn: 80)
}

pub fn a_ceiling_moves_by_ones_at_the_bottom_then_by_fives_test() {
  assert dimmer.step(1, False) == 1
  assert dimmer.step(1, True) == 2
  assert dimmer.step(4, True) == 5
  assert dimmer.step(5, True) == 10
  assert dimmer.step(5, False) == 4
  assert dimmer.step(10, False) == 5
  assert dimmer.step(12, True) == 15
  assert dimmer.step(12, False) == 10
  assert dimmer.step(100, True) == 100
  assert dimmer.step(100, False) == 95
}

pub fn encodes_the_dimmer_commands_test() {
  assert command.encode(command.PairDimmer("3497-011-2332"), "id-1")
    == "{\"v\":1,\"id\":\"id-1\",\"op\":\"light.dimmer.pair\",\"body\":{\"code\":\"3497-011-2332\"}}"
  assert command.encode(command.TestDimmer(30), "id-2")
    == "{\"v\":1,\"id\":\"id-2\",\"op\":\"light.dimmer.test\",\"body\":{\"percent\":30}}"
  assert command.encode(command.RemoveDimmer, "id-3")
    == "{\"v\":1,\"id\":\"id-3\",\"op\":\"light.dimmer.remove\",\"body\":{}}"
  assert command.encode(command.CancelDimmerPairing, "id-4")
    == "{\"v\":1,\"id\":\"id-4\",\"op\":\"light.dimmer.pairing.cancel\",\"body\":{}}"
  let ceilings = dimmer.Ceilings(sunset: 15, breathing: 5, dawn: 100)
  assert command.encode(command.SetDimmerCeilings(ceilings), "id-5")
    == "{\"v\":1,\"id\":\"id-5\",\"op\":\"settings.light_dimmer.set\",\"body\":{\"sunset_percent\":15,\"breathing_percent\":5,\"dawn_percent\":100}}"
}

pub fn a_dimmer_refusal_is_told_in_words_test() {
  assert dimmer.describe_error("pase_failed")
    == Some("Le variateur a refusé ce code. Vérifiez l’étiquette.")
  assert dimmer.describe_error("stale_revision") == None
  assert command.describe(command.Refused(command.refusal("dimmer_not_found")))
    == "Variateur introuvable. Mettez-le en mode association, près du réveil."
  assert command.describe(command.Refused(command.refusal("mystery")))
    == "Le réveil a refusé la commande (mystery)"
}

@external(javascript, "../test_ffi.mjs", "read_fixture")
fn read_fixture(name: String) -> String

pub fn the_lamp_shows_the_level_set_by_hand_else_the_acknowledged_one_test() {
  let read = fn(dimmer_json) {
    let assert Ok(clock) =
      json.parse("{\"light_dimmer\":" <> dimmer_json <> "}", snapshot.decoder())
    clock.dimmer.percent
  }
  assert read("{\"link\":\"up\",\"level\":52}") == Some(20)
  assert read("{\"link\":\"up\",\"level\":52,\"manual_percent\":25}")
    == Some(25)
  assert read("{\"link\":\"up\",\"level\":0}") == Some(0)
  assert read("{\"link\":\"up\",\"level\":null}") == None
}

pub fn the_lamp_steps_finely_near_the_bottom_test() {
  assert dimmer.manual_step(0, True) == 1
  assert dimmer.manual_step(5, True) == 10
  assert dimmer.manual_step(10, True) == 20
  assert dimmer.manual_step(95, True) == 100
  assert dimmer.manual_step(100, True) == 100
  assert dimmer.manual_step(20, False) == 10
  assert dimmer.manual_step(10, False) == 5
  assert dimmer.manual_step(1, False) == 0
  assert dimmer.manual_step(0, False) == 0
}

pub fn the_switch_level_and_its_evening_are_read_test() {
  let assert Ok(clock) =
    json.parse(
      "{\"light_dimmer\":{\"link\":\"up\",\"switch_percent\":30,\"settings\":{\"sunset_percent\":30,\"evening_start\":\"20:00\",\"evening_end\":\"06:30\"}}}",
      snapshot.decoder(),
    )
  assert clock.dimmer.switch
    == dimmer.Switch(
      evening_start: "20:00",
      evening_end: "06:30",
      now_percent: 30,
    )
  assert command.operation(command.SwitchDimmerOn) == "light.dimmer.set"
}
