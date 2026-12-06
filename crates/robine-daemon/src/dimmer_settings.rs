//! `settings.light_dimmer` (ACC-005): how bright each light program may get
//! on the dimmer. The lamp behind it is a powerful one: in the evening it
//! must stay far below what it can do, while the dawn may use all of it.
//!
//! The ceilings are applied by the Pi, on every command it sends: a Matter
//! dimmer's own `MaxLevel` cannot be written.

use chrono::{DateTime, NaiveTime, Timelike, Utc};
use chrono_tz::Tz;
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
    /// Level the lamp needs to light up from dark, when it is above where it
    /// stays lit: a LED driver often does not strike where it holds.
    pub start_level: Option<u8>,
    /// The levels that look a quarter, half and three quarters of the way
    /// from the dimmest light to the brightest, as measured by eye: what a
    /// percentage means on this lamp. `None`: levels in proportion.
    pub curve: Option<[u8; 3]>,
    pub breathing_style: BreathingStyle,
    /// From when the lamp turned on by its own switch takes the reading
    /// light's level, `sunset_percent`, rather than all of it.
    pub evening_start: NaiveTime,
    /// Until when, the next morning.
    pub evening_end: NaiveTime,
    pub timezone: Tz,
}

impl Config {
    /// What the lamp turns on at from its own switch, in percent: the
    /// reading light in the evening, everything in the day.
    pub fn switch_percent(&self, now: DateTime<Utc>) -> u8 {
        let local = now.with_timezone(&self.timezone).time();
        let time = NaiveTime::from_hms_opt(local.hour(), local.minute(), local.second()).unwrap_or(local);
        let (start, end) = (self.evening_start, self.evening_end);
        let evening = if start < end { time >= start && time < end } else { time >= start || time < end };
        if evening {
            self.sunset_percent
        } else {
            100
        }
    }
}

fn clock_time(value: Option<&Value>) -> Option<NaiveTime> {
    let (hour, minute) = value?.as_str()?.split_once(':')?;
    if hour.len() != 2 || minute.len() != 2 {
        return None;
    }
    NaiveTime::from_hms_opt(hour.parse().ok()?, minute.parse().ok()?, 0)
}

fn timezone(value: Option<&Value>) -> Option<Tz> {
    value?.as_str()?.parse().ok()
}

const PERCENTS: [&str; 3] = ["sunset_percent", "breathing_percent", "dawn_percent"];

fn defaults() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("sunset_percent".into(), json!(30));
    map.insert("breathing_percent".into(), json!(10));
    map.insert("dawn_percent".into(), json!(100));
    map.insert("min_level".into(), Value::Null);
    map.insert("start_level".into(), Value::Null);
    map.insert("curve".into(), Value::Null);
    map.insert("breathing_style".into(), json!("pulse"));
    map.insert("evening_start".into(), json!("19:00"));
    map.insert("evening_end".into(), json!("07:00"));
    map.insert("timezone".into(), json!("Europe/Paris"));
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

/// Any level that lights a lamp.
fn lit_level(value: Option<&Value>) -> Option<u8> {
    value.and_then(Value::as_u64).filter(|level| (1..=254).contains(level)).map(|level| level as u8)
}

/// Three levels, each above the one before.
fn curve(value: Option<&Value>) -> Option<[u8; 3]> {
    let [quarter, half, three_quarters] = value?.as_array()?.as_slice() else {
        return None;
    };
    let curve = [lit_level(Some(quarter))?, lit_level(Some(half))?, lit_level(Some(three_quarters))?];
    (curve[0] < curve[1] && curve[1] < curve[2]).then_some(curve)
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
        start_level: lit_level(map.get("start_level")),
        curve: curve(map.get("curve")),
        breathing_style: map
            .get("breathing_style")
            .and_then(Value::as_str)
            .and_then(BreathingStyle::parse)
            .unwrap_or(BreathingStyle::Pulse),
            evening_start: clock_time(map.get("evening_start"))
                .or_else(|| clock_time(default.get("evening_start")))
                .unwrap_or_default(),
            evening_end: clock_time(map.get("evening_end"))
                .or_else(|| clock_time(default.get("evening_end")))
                .unwrap_or_default(),
            timezone: timezone(map.get("timezone")).unwrap_or(chrono_tz::Europe::Paris),
    }
}

/// `settings.light_dimmer.set`: a partial update, validated; returns the
/// object to store, or field errors.
pub fn update(stored: Option<&Value>, attrs: &Map<String, Value>) -> Result<Value, Map<String, Value>> {
    let mut updated = merged(stored);
    for key in PERCENTS.into_iter().chain(["min_level", "start_level", "curve", "breathing_style", "evening_start", "evening_end", "timezone"]) {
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
    if !matches!(updated.get("start_level"), None | Some(Value::Null)) && lit_level(updated.get("start_level")).is_none() {
        errors.insert("start_level".into(), json!("must be null or an integer from 1 to 254"));
    }
    if !matches!(updated.get("curve"), None | Some(Value::Null)) && curve(updated.get("curve")).is_none() {
        errors.insert("curve".into(), json!("must be null or three increasing levels from 1 to 254"));
    }
    if updated.get("breathing_style").and_then(Value::as_str).and_then(BreathingStyle::parse).is_none() {
        errors.insert("breathing_style".into(), json!("must be pulse or steady"));
    }
    for key in ["evening_start", "evening_end"] {
        if clock_time(updated.get(key)).is_none() {
            errors.insert(key.into(), json!("must be HH:MM"));
        }
    }
    if !errors.contains_key("evening_end") && updated.get("evening_start") == updated.get("evening_end") {
        errors.insert("evening_end".into(), json!("must differ from evening_start"));
    }
    if timezone(updated.get("timezone")).is_none() {
        errors.insert("timezone".into(), json!("must be an IANA time zone"));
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
        "start_level": config.start_level,
        "curve": config.curve,
        "breathing_style": match config.breathing_style {
            BreathingStyle::Pulse => "pulse",
            BreathingStyle::Steady => "steady",
        },
        "evening_start": config.evening_start.format("%H:%M").to_string(),
        "evening_end": config.evening_end.format("%H:%M").to_string(),
        "timezone": config.timezone.name(),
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
                start_level: None,
                curve: None,
                breathing_style: BreathingStyle::Pulse,
                evening_start: NaiveTime::from_hms_opt(19, 0, 0).unwrap(),
                evening_end: NaiveTime::from_hms_opt(7, 0, 0).unwrap(),
                timezone: chrono_tz::Europe::Paris,
            }
        );
    }

    #[test]
    fn the_switch_turns_the_lamp_on_at_the_reading_level_in_the_evening_only() {
        use chrono::TimeZone;
        let paris = |hour, minute| {
            chrono_tz::Europe::Paris.with_ymd_and_hms(2026, 12, 2, hour, minute, 0).unwrap().with_timezone(&Utc)
        };
        let config = config(None);
        assert_eq!(config.switch_percent(paris(18, 59)), 100);
        assert_eq!(config.switch_percent(paris(19, 0)), 30);
        assert_eq!(config.switch_percent(paris(23, 30)), 30);
        assert_eq!(config.switch_percent(paris(6, 59)), 30);
        assert_eq!(config.switch_percent(paris(7, 0)), 100);
        assert_eq!(config.switch_percent(paris(12, 0)), 100);

        // A window that does not span midnight.
        let stored = update(None, &attrs(json!({ "evening_start": "13:00", "evening_end": "14:00", "sunset_percent": 12 }))).unwrap();
        let config = super::config(Some(&stored));
        assert_eq!(config.switch_percent(paris(13, 30)), 12);
        assert_eq!(config.switch_percent(paris(20, 0)), 100);
    }

    #[test]
    fn refuses_an_evening_that_is_not_one() {
        for (body, field) in [
            (json!({ "evening_start": "7h" }), "evening_start"),
            (json!({ "evening_end": "25:00" }), "evening_end"),
            (json!({ "evening_start": "07:00" }), "evening_end"),
            (json!({ "timezone": "Mars/Olympus" }), "timezone"),
        ] {
            let errors = update(None, &attrs(body.clone())).unwrap_err();
            assert_eq!(errors.keys().collect::<Vec<_>>(), vec![field], "{body}");
        }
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
                "start_level": null,
                "curve": null,
                "breathing_style": "steady",
                "evening_start": "19:00",
                "evening_end": "07:00",
                "timezone": "Europe/Paris",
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
            (json!({ "start_level": 0 }), "start_level"),
            (json!({ "start_level": 255 }), "start_level"),
            (json!({ "curve": [10, 20] }), "curve"),
            (json!({ "curve": [10, 10, 20] }), "curve"),
            (json!({ "curve": [30, 20, 40] }), "curve"),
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
