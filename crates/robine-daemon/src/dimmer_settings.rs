//! `settings.light_dimmer` (ACC-005): how bright each light program may get
//! on the dimmer. The lamp behind it is a powerful one: in the evening it
//! must stay far below what it can do, while the dawn may use all of it.
//!
//! The ceilings are applied by the Pi, on every command it sends: a Matter
//! dimmer's own `MaxLevel` cannot be written.

use serde_json::{json, Map, Value};

/// How the breathing shows on the dimmer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BreathingStyle {
    /// The light swells and fades with the lungs.
    Pulse,
    /// A steady glow for the session, for a dimmer that flickers when it is
    /// moved every few seconds: the sound alone guides the breath.
    Steady,
}

impl BreathingStyle {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "pulse" => Some(BreathingStyle::Pulse),
            "steady" => Some(BreathingStyle::Steady),
            _ => None,
        }
    }
}

/// `settings.light_dimmer`, defaults merged in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Ceiling of the sunset and of the reading light, in percent.
    pub sunset_percent: u8,
    /// Ceiling of the breathing, in percent.
    pub breathing_percent: u8,
    /// Ceiling of the dawn, in percent.
    pub dawn_percent: u8,
    /// Lowest level the lamp holds without flickering, when the dimmer's own
    /// `MinLevel` is too optimistic for it.
    pub min_level: Option<u8>,
    pub breathing_style: BreathingStyle,
}

const PERCENTS: [&str; 3] = ["sunset_percent", "breathing_percent", "dawn_percent"];

fn defaults() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("sunset_percent".into(), json!(30));
    map.insert("breathing_percent".into(), json!(10));
    map.insert("dawn_percent".into(), json!(100));
    map.insert("min_level".into(), Value::Null);
    map.insert("breathing_style".into(), json!("pulse"));
    map
}

/// The stored `settings.light_dimmer` object over the defaults.
fn merged(stored: Option<&Value>) -> Map<String, Value> {
    let mut map = defaults();
    if let Some(Value::Object(stored)) = stored {
        for (key, value) in stored {
            map.insert(key.clone(), value.clone());
        }
    }
    map
}

fn percent(value: Option<&Value>) -> Option<u8> {
    value.and_then(Value::as_u64).filter(|percent| (1..=100).contains(percent)).map(|percent| percent as u8)
}

/// A Level Control level, below the top so that a ceiling fits above it.
fn level(value: Option<&Value>) -> Option<u8> {
    value.and_then(Value::as_u64).filter(|level| (1..=200).contains(level)).map(|level| level as u8)
}

/// A value the file holds that no longer validates falls back to its default:
/// a ceiling never widens because the file was edited by hand.
pub fn config(stored: Option<&Value>) -> Config {
    let map = merged(stored);
    let default = defaults();
    let percent_of = |key: &str| percent(map.get(key)).or_else(|| percent(default.get(key))).unwrap_or(1);
    Config {
        sunset_percent: percent_of("sunset_percent"),
        breathing_percent: percent_of("breathing_percent"),
        dawn_percent: percent_of("dawn_percent"),
        min_level: level(map.get("min_level")),
        breathing_style: map
            .get("breathing_style")
            .and_then(Value::as_str)
            .and_then(BreathingStyle::parse)
            .unwrap_or(BreathingStyle::Pulse),
    }
}

/// `settings.light_dimmer.set`: a partial update, validated; returns the
/// object to store, or field errors.
pub fn update(stored: Option<&Value>, attrs: &Map<String, Value>) -> Result<Value, Map<String, Value>> {
    let mut updated = merged(stored);
    for key in PERCENTS.into_iter().chain(["min_level", "breathing_style"]) {
        if let Some(value) = attrs.get(key) {
            updated.insert(key.into(), value.clone());
        }
    }
    let mut errors = Map::new();
    for key in PERCENTS {
        if percent(updated.get(key)).is_none() {
            errors.insert(key.into(), json!("must be an integer from 1 to 100"));
        }
    }
    if !matches!(updated.get("min_level"), None | Some(Value::Null)) && level(updated.get("min_level")).is_none() {
        errors.insert("min_level".into(), json!("must be null or an integer from 1 to 200"));
    }
    if updated.get("breathing_style").and_then(Value::as_str).and_then(BreathingStyle::parse).is_none() {
        errors.insert("breathing_style".into(), json!("must be pulse or steady"));
    }
    if errors.is_empty() {
        Ok(Value::Object(updated))
    } else {
        Err(errors)
    }
}

/// The settings as the state and the command answer show them.
pub fn dto(stored: Option<&Value>) -> Value {
    let config = config(stored);
    json!({
        "sunset_percent": config.sunset_percent,
        "breathing_percent": config.breathing_percent,
        "dawn_percent": config.dawn_percent,
        "min_level": config.min_level,
        "breathing_style": match config.breathing_style {
            BreathingStyle::Pulse => "pulse",
            BreathingStyle::Steady => "steady",
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn the_evening_is_dim_by_default_and_the_dawn_is_not() {
        assert_eq!(
            config(None),
            Config {
                sunset_percent: 30,
                breathing_percent: 10,
                dawn_percent: 100,
                min_level: None,
                breathing_style: BreathingStyle::Pulse,
            }
        );
    }

    #[test]
    fn a_partial_update_keeps_the_other_ceilings() {
        let stored = update(None, &attrs(json!({ "sunset_percent": 15 }))).unwrap();
        let stored = update(Some(&stored), &attrs(json!({ "min_level": 12, "breathing_style": "steady" }))).unwrap();
        assert_eq!(
            dto(Some(&stored)),
            json!({
                "sunset_percent": 15,
                "breathing_percent": 10,
                "dawn_percent": 100,
                "min_level": 12,
                "breathing_style": "steady",
            })
        );
        let cleared = update(Some(&stored), &attrs(json!({ "min_level": null }))).unwrap();
        assert_eq!(config(Some(&cleared)).min_level, None);
    }

    #[test]
    fn refuses_what_is_not_a_ceiling() {
        for (body, field) in [
            (json!({ "sunset_percent": 0 }), "sunset_percent"),
            (json!({ "breathing_percent": 101 }), "breathing_percent"),
            (json!({ "dawn_percent": 12.5 }), "dawn_percent"),
            (json!({ "dawn_percent": "50" }), "dawn_percent"),
            (json!({ "min_level": 0 }), "min_level"),
            (json!({ "min_level": 254 }), "min_level"),
            (json!({ "breathing_style": "strobe" }), "breathing_style"),
        ] {
            let errors = update(None, &attrs(body.clone())).unwrap_err();
            assert_eq!(errors.keys().collect::<Vec<_>>(), vec![field], "{body}");
        }
    }

    #[test]
    fn unknown_keys_of_the_file_survive_and_others_are_not_taken_from_a_command() {
        let stored = json!({ "sunset_percent": 20, "from_a_later_version": true });
        let updated = update(Some(&stored), &attrs(json!({ "dawn_percent": 80, "rogue": 1 }))).unwrap();
        assert_eq!(updated["from_a_later_version"], true);
        assert_eq!(updated.get("rogue"), None);
    }

    #[test]
    fn a_broken_stored_value_falls_back_to_its_default() {
        let stored = json!({ "sunset_percent": 400, "min_level": "low", "breathing_style": 3 });
        let config = config(Some(&stored));
        assert_eq!(config.sunset_percent, 30);
        assert_eq!(config.min_level, None);
        assert_eq!(config.breathing_style, BreathingStyle::Pulse);
    }
}
