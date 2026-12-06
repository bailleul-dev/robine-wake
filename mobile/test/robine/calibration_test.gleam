import robine/calibration.{FromDark, Lit, Measure}
import robine/command

pub fn a_calibration_goes_from_the_strike_to_its_curve_test() {
  let wizard = calibration.begin(254)
  assert wizard.level == 101
  assert calibration.trial(wizard) == FromDark(101)

  // Does not light at 101: up to 121, where it does.
  let wizard = wizard |> calibration.adjust(10) |> calibration.adjust(10)
  let wizard = calibration.confirm(wizard)
  assert wizard.step == calibration.Lowest
  assert calibration.trial(wizard) == Lit(121, 121)
  // The minimum is never above what lights the lamp.
  assert calibration.adjust(wizard, 10).level == 121

  let wizard = calibration.confirm(calibration.adjust(wizard, -44))
  assert wizard.step == calibration.Half
  assert wizard.level == 165
  assert calibration.references(wizard) == Ok(#(77, 254))

  let wizard = calibration.confirm(calibration.adjust(wizard, -25))
  assert wizard.step == calibration.Quarter
  assert wizard.level == 108
  assert calibration.adjust(wizard, 200).level == 139
  assert calibration.adjust(wizard, -200).level == 78

  let wizard = calibration.confirm(wizard)
  assert wizard.step == calibration.ThreeQuarters
  assert wizard.level == 197
  assert calibration.measure(wizard) == Error(Nil)

  assert calibration.measure(calibration.confirm(wizard))
    == Ok(Measure(
      min_level: 76,
      start_level: 121,
      quarter: 108,
      half: 140,
      three_quarters: 197,
    ))
}

pub fn the_curve_keeps_rising_even_at_the_edges_test() {
  let wizard =
    calibration.begin(254)
    |> calibration.adjust(500)
    |> calibration.confirm
    |> calibration.adjust(500)
    |> calibration.confirm
    |> calibration.adjust(-500)
    |> calibration.confirm
    |> calibration.adjust(-500)
    |> calibration.confirm
    |> calibration.adjust(-500)
    |> calibration.confirm
  let assert Ok(measure) = calibration.measure(wizard)
  assert measure.min_level == 200
  assert measure.min_level < measure.quarter
  assert measure.quarter < measure.half
  assert measure.half < measure.three_quarters
}

pub fn encodes_the_calibration_commands_test() {
  assert command.encode(command.TryDimmerLevel(FromDark(90)), "id-1")
    == "{\"v\":1,\"id\":\"id-1\",\"op\":\"light.dimmer.test\",\"body\":{\"level\":90,\"from_off\":true}}"
  assert command.encode(command.TryDimmerLevel(Lit(60, 121)), "id-2")
    == "{\"v\":1,\"id\":\"id-2\",\"op\":\"light.dimmer.test\",\"body\":{\"level\":60,\"kick\":121}}"
  assert command.encode(
      command.SetDimmerCalibration(Ok(Measure(76, 121, 108, 140, 197))),
      "id-3",
    )
    == "{\"v\":1,\"id\":\"id-3\",\"op\":\"settings.light_dimmer.set\",\"body\":{\"min_level\":76,\"start_level\":121,\"curve\":[108,140,197]}}"
  assert command.encode(command.SetDimmerCalibration(Error(Nil)), "id-4")
    == "{\"v\":1,\"id\":\"id-4\",\"op\":\"settings.light_dimmer.set\",\"body\":{\"min_level\":null,\"start_level\":null,\"curve\":null}}"
}
