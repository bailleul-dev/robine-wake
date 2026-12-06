//// The calibration of the lamp behind the dimmer, by eye: the level that
//// lights it from dark, the dimmest it holds, then the levels that look half,
//// a quarter and three quarters of the way up to the brightest. Percentages
//// then mean what they show.
////
//// Levels here are the dimmer's own, from 1 to its maximum, 254 at most.

import gleam/int

pub type Step {
  /// The lowest level that lights the lamp from dark.
  Strike
  /// The lowest level the lit lamp holds, steadily.
  Lowest
  Half
  Quarter
  ThreeQuarters
  Review
}

pub type Wizard {
  Wizard(
    step: Step,
    /// The level being looked at.
    level: Int,
    /// The brightest the dimmer goes.
    top: Int,
    start: Int,
    lowest: Int,
    half: Int,
    quarter: Int,
    three_quarters: Int,
  )
}

/// A level to show: from dark, or on the lit lamp, lighting it with `kick`
/// first should it be dark.
pub type Trial {
  FromDark(level: Int)
  Lit(level: Int, kick: Int)
}

/// What is measured, as `settings.light_dimmer.set` takes it.
pub type Measure {
  Measure(
    min_level: Int,
    start_level: Int,
    quarter: Int,
    half: Int,
    three_quarters: Int,
  )
}

/// The highest `min_level` the clock accepts, plus the lit level above it.
const highest_lowest = 201

pub fn begin(top: Int) -> Wizard {
  Wizard(
    step: Strike,
    level: top * 2 / 5,
    top:,
    start: 0,
    lowest: 0,
    half: 0,
    quarter: 0,
    three_quarters: 0,
  )
}

/// The levels the current step may look at, so that each point of the curve
/// stays above the one before.
pub fn bounds(wizard: Wizard) -> #(Int, Int) {
  let Wizard(step:, top:, start:, lowest:, half:, ..) = wizard
  case step {
    Strike -> #(2, top)
    Lowest -> #(2, int.min(start, int.min(top - 4, highest_lowest)))
    Half -> #(lowest + 2, top - 2)
    Quarter -> #(lowest + 1, half - 1)
    ThreeQuarters -> #(half + 1, top - 1)
    Review -> #(wizard.level, wizard.level)
  }
}

fn clamped(wizard: Wizard, level: Int) -> Wizard {
  let #(from, to) = bounds(wizard)
  Wizard(..wizard, level: int.clamp(level, from, to))
}

pub fn adjust(wizard: Wizard, by: Int) -> Wizard {
  clamped(wizard, wizard.level + by)
}

/// Keeps the level looked at as the answer of the step, and moves on to the
/// next, starting from the middle of what is left to it.
pub fn confirm(wizard: Wizard) -> Wizard {
  let Wizard(step:, level:, top:, ..) = wizard
  case step {
    Strike -> clamped(Wizard(..wizard, step: Lowest, start: level), level)
    Lowest ->
      clamped(Wizard(..wizard, step: Half, lowest: level), { level + top } / 2)
    Half ->
      clamped(
        Wizard(..wizard, step: Quarter, half: level),
        { wizard.lowest + level } / 2,
      )
    Quarter ->
      clamped(
        Wizard(..wizard, step: ThreeQuarters, quarter: level),
        { wizard.half + top } / 2,
      )
    ThreeQuarters -> Wizard(..wizard, step: Review, three_quarters: level)
    Review -> wizard
  }
}

/// How to show the level being looked at.
pub fn trial(wizard: Wizard) -> Trial {
  case wizard.step {
    Strike -> FromDark(wizard.level)
    _ -> Lit(wizard.level, wizard.start)
  }
}

/// The two lights the one being looked at must fall halfway between.
pub fn references(wizard: Wizard) -> Result(#(Int, Int), Nil) {
  case wizard.step {
    Half -> Ok(#(wizard.lowest, wizard.top))
    Quarter -> Ok(#(wizard.lowest, wizard.half))
    ThreeQuarters -> Ok(#(wizard.half, wizard.top))
    Strike | Lowest | Review -> Error(Nil)
  }
}

pub fn measure(wizard: Wizard) -> Result(Measure, Nil) {
  case wizard.step {
    Review ->
      Ok(Measure(
        min_level: wizard.lowest - 1,
        start_level: wizard.start,
        quarter: wizard.quarter,
        half: wizard.half,
        three_quarters: wizard.three_quarters,
      ))
    _ -> Error(Nil)
  }
}

pub fn title(step: Step) -> String {
  case step {
    Strike -> "1/5 · Allumage"
    Lowest -> "2/5 · Minimum"
    Half -> "3/5 · Mi-lumière"
    Quarter -> "4/5 · Quart"
    ThreeQuarters -> "5/5 · Trois quarts"
    Review -> "Résultat"
  }
}

pub fn instructions(step: Step) -> String {
  case step {
    Strike ->
      "La lampe s’éteint puis essaie le niveau. Cherchez le plus bas auquel elle s’allume à chaque essai."
    Lowest ->
      "Descendez tant que la lampe reste allumée sans scintiller. Gardez le plus bas niveau stable."
    Half ->
      "Cherchez la lumière qui paraît à mi-chemin entre le minimum et le maximum. Laissez vos yeux s’habituer."
    Quarter ->
      "Cherchez la lumière à mi-chemin entre le minimum et la mi-lumière."
    ThreeQuarters ->
      "Cherchez la lumière à mi-chemin entre la mi-lumière et le maximum."
    Review ->
      "Enregistrez : les pourcentages, plafonds compris, suivront ces mesures."
  }
}

pub fn confirm_label(step: Step) -> String {
  case step {
    Strike -> "Elle s’allume bien ici"
    Lowest -> "C’est le minimum"
    Half | Quarter | ThreeQuarters -> "C’est à mi-chemin"
    Review -> "Enregistrer"
  }
}
