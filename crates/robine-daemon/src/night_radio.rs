//! Nightly radio quiet window (`RobineWake.NightRadio`, NRV-008 to NRV-011).
//!
//! Silences the Wi-Fi and Bluetooth radios while the user sleeps. The alarm
//! never depends on a radio (ARCH-001). The radios are silenced only when the
//! feature is enabled, local time is inside the window, no wake session runs
//! (the smartphone must reach the ringing clock) and the clock is trusted (a
//! boot at night keeps the radios on until NTP). Kernel rfkill soft blocks
//! are not persisted, so every boot starts with the radios on; any failure to
//! evaluate turns them back on.

use std::path::PathBuf;

use chrono::{DateTime, NaiveTime, Timelike, Utc};
use chrono_tz::Tz;
use serde_json::{json, Map, Value};

/// Re-evaluation period of `night_radio_interval_ms`.
pub const INTERVAL_MS: u64 = 5_000;

/// `Settings.night_radio/0`, defaults merged in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub enabled: bool,
    pub start: String,
    pub end: String,
    pub timezone: String,
}

fn defaults() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("enabled".into(), json!(false));
    map.insert("start".into(), json!("23:00"));
    map.insert("end".into(), json!("07:00"));
    map.insert("timezone".into(), json!("Europe/Paris"));
    map
}

/// The stored `settings.night_radio` object over the defaults.
fn merged(stored: Option<&Value>) -> Map<String, Value> {
    let mut map = defaults();
    if let Some(Value::Object(stored)) = stored {
        for (key, value) in stored {
            map.insert(key.clone(), value.clone());
        }
    }
    map
}

pub fn config(stored: Option<&Value>) -> Config {
    let map = merged(stored);
    let text = |key: &str| map.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    Config {
        enabled: map.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        start: text("start"),
        end: text("end"),
        timezone: text("timezone"),
    }
}

/// `Settings.set_night_radio/1`: a partial update of `enabled`, `start` and
/// `end`, validated; returns the object to store, or field errors.
pub fn update(stored: Option<&Value>, attrs: &Map<String, Value>) -> Result<Value, Map<String, Value>> {
    let mut updated = merged(stored);
    for key in ["enabled", "start", "end"] {
        if let Some(value) = attrs.get(key) {
            updated.insert(key.into(), value.clone());
        }
    }
    let mut errors = Map::new();
    let mut error = |field: &str, ok: bool, message: &str| {
        if !ok && !errors.contains_key(field) {
            errors.insert(field.into(), json!(message));
        }
    };
    error("enabled", updated.get("enabled").is_some_and(Value::is_boolean), "must be a boolean");
    error("start", clock_time(updated.get("start")), "must be HH:MM");
    error("end", clock_time(updated.get("end")), "must be HH:MM");
    error("end", updated.get("start") != updated.get("end"), "must differ from start");
    if errors.is_empty() {
        Ok(Value::Object(updated))
    } else {
        Err(errors)
    }
}

/// `~r/\A([01][0-9]|2[0-3]):[0-5][0-9]\z/`
fn clock_time(value: Option<&Value>) -> bool {
    let Some(text) = value.and_then(Value::as_str) else { return false };
    let bytes = text.as_bytes();
    bytes.len() == 5
        && bytes[2] == b':'
        && matches!((bytes[0], bytes[1]), (b'0'..=b'1', b'0'..=b'9') | (b'2', b'0'..=b'3'))
        && matches!((bytes[3], bytes[4]), (b'0'..=b'5', b'0'..=b'9'))
}

fn parse(text: &str) -> Option<NaiveTime> {
    let (hour, minute) = text.split_once(':')?;
    if hour.len() != 2 || minute.len() != 2 {
        return None;
    }
    NaiveTime::from_hms_opt(hour.parse().ok()?, minute.parse().ok()?, 0)
}

/// `NightRadio.in_window?/2`: the window may span midnight.
pub fn in_window(config: &Config, now: DateTime<Utc>) -> bool {
    let (Ok(zone), Some(from), Some(until)) =
        (config.timezone.parse::<Tz>(), parse(&config.start), parse(&config.end))
    else {
        return false;
    };
    let local = now.with_timezone(&zone).time();
    let time = NaiveTime::from_hms_opt(local.hour(), local.minute(), local.second()).unwrap_or(local);
    if from < until {
        time >= from && time < until
    } else {
        time >= from || time < until
    }
}

/// `NightRadio.decide/4`.
pub fn decide(config: &Config, now: DateTime<Utc>, trusted: bool, session_active: bool) -> (bool, &'static str) {
    if !config.enabled {
        (false, "disabled")
    } else if !in_window(config, now) {
        (false, "outside_window")
    } else if session_active {
        (false, "wake_session")
    } else if !trusted {
        (false, "clock_untrusted")
    } else {
        (true, "quiet_window")
    }
}

/// What keeps the radios on through the quiet window (ACC-005): the Matter
/// dimmer is reached over the Wi-Fi, and paired over Bluetooth LE. A hold
/// only ever turns a `quiet_window` into radios on, under its own reason.
pub fn held(decision: (bool, &'static str), hold: Option<&'static str>) -> (bool, &'static str) {
    match (decision, hold) {
        ((true, _), Some(hold)) => (false, hold),
        (decision, _) => decision,
    }
}

/// `NightRadio.Driver.Rfkill`: soft blocks under `/sys/class/rfkill`.
pub struct Rfkill {
    root: PathBuf,
    types: &'static [&'static str],
}

struct Radio {
    path: PathBuf,
    kind: Option<String>,
    name: Option<String>,
}

impl Rfkill {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into(), types: &["wlan", "bluetooth"] }
    }

    pub fn from_env() -> Self {
        Self::new(std::env::var("ROBINE_RFKILL_ROOT").unwrap_or_else(|_| "/sys/class/rfkill".into()))
    }

    fn read(path: &std::path::Path, attribute: &str) -> Option<String> {
        std::fs::read_to_string(path.join(attribute)).ok().map(|text| text.trim().to_string())
    }

    fn radios(&self) -> Vec<Radio> {
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("rfkill"))
            .map(|entry| entry.path())
            .collect();
        paths.sort();
        paths
            .into_iter()
            .map(|path| Radio {
                kind: Self::read(&path, "type"),
                name: Self::read(&path, "name"),
                path,
            })
            .filter(|radio| radio.kind.as_deref().is_some_and(|kind| self.types.contains(&kind)))
            .collect()
    }

    pub fn set_silenced(&self, silenced: bool) -> Result<(), Value> {
        let radios = self.radios();
        if radios.is_empty() {
            return Err(json!("no_radio"));
        }
        let value = if silenced { "1" } else { "0" };
        let failures: Vec<Value> = radios
            .iter()
            .filter_map(|radio| {
                std::fs::write(radio.path.join("soft"), value)
                    .err()
                    .map(|error| json!([radio.name, error.kind().to_string()]))
            })
            .collect();
        if failures.is_empty() {
            Ok(())
        } else {
            Err(json!(["rfkill_write_failed", failures]))
        }
    }

    pub fn status(&self) -> Value {
        let radios: Vec<Value> = self
            .radios()
            .iter()
            .map(|radio| {
                json!({
                    "type": radio.kind,
                    "name": radio.name,
                    "soft_blocked": Self::read(&radio.path, "soft").as_deref() == Some("1"),
                    "hard_blocked": Self::read(&radio.path, "hard").as_deref() == Some("1"),
                })
            })
            .collect();
        json!({ "source": "rfkill", "radios": radios })
    }
}

/// The running service state (`NightRadio` GenServer).
pub struct NightRadio {
    driver: Rfkill,
    /// Unknown until the first evaluation, so that it is always applied.
    silenced: Option<bool>,
    reason: Option<&'static str>,
    changed_at: Option<DateTime<Utc>>,
    error: Option<Value>,
    last_evaluation_ms: Option<u64>,
    /// Why the radios stay on through the quiet window, while they must.
    hold: Option<&'static str>,
}

impl NightRadio {
    pub fn new(driver: Rfkill) -> Self {
        Self {
            driver,
            silenced: None,
            reason: None,
            changed_at: None,
            error: None,
            last_evaluation_ms: None,
            hold: None,
        }
    }

    /// The radios are needed (or no longer): decided again at the next tick,
    /// without waiting for the interval.
    pub fn set_hold(&mut self, hold: Option<&'static str>) {
        if self.hold != hold {
            self.hold = hold;
            self.last_evaluation_ms = None;
        }
    }

    pub fn silenced(&self) -> bool {
        self.silenced == Some(true)
    }

    /// Re-evaluates when the interval elapsed (`:tick`); returns whether the
    /// radios changed, which publishes `state.changed`.
    pub fn tick(&mut self, monotonic_ms: u64, config: &Config, now: DateTime<Utc>, trusted: bool, session_active: bool) -> bool {
        if self
            .last_evaluation_ms
            .is_some_and(|last| monotonic_ms.saturating_sub(last) < INTERVAL_MS)
        {
            return false;
        }
        self.evaluate(monotonic_ms, config, now, trusted, session_active)
    }

    /// `apply_decision/1`.
    pub fn evaluate(&mut self, monotonic_ms: u64, config: &Config, now: DateTime<Utc>, trusted: bool, session_active: bool) -> bool {
        self.last_evaluation_ms = Some(monotonic_ms);
        let (silenced, reason) = held(decide(config, now, trusted, session_active), self.hold);
        if Some(silenced) == self.silenced && self.error.is_none() {
            self.reason = Some(reason);
            return false;
        }
        match self.driver.set_silenced(silenced) {
            Ok(()) => {
                let changed = Some(silenced) != self.silenced;
                if changed {
                    eprintln!(
                        "night radio {} ({reason})",
                        if silenced { "silenced" } else { "restored" }
                    );
                    self.changed_at = Some(now);
                }
                self.silenced = Some(silenced);
                self.reason = Some(reason);
                self.error = None;
                changed
            }
            Err(error) => {
                if self.error.as_ref() != Some(&error) {
                    eprintln!("night radio could not apply {silenced}: {error}");
                }
                self.reason = Some(reason);
                self.error = Some(error);
                false
            }
        }
    }

    /// `NightRadio.status/0`.
    pub fn status(&self, config: &Config) -> Value {
        let state = if self.error.is_some() {
            "error"
        } else if self.silenced() {
            "silenced"
        } else {
            "radios_on"
        };
        json!({
            "enabled": config.enabled,
            "start": config.start,
            "end": config.end,
            "timezone": config.timezone,
            "state": state,
            "reason": self.reason,
            "changed_at": self.changed_at.map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)),
            "error": self.error,
            "radios": self.driver.status(),
        })
    }

    /// Restores the radios when the daemon stops (`terminate/2`).
    pub fn shutdown(&self) {
        if self.silenced() {
            let _ = self.driver.set_silenced(false);
        }
    }
}

/// `night_radio_dto/1` of the command API.
pub fn dto(status: &Value) -> Value {
    json!({
        "enabled": status["enabled"],
        "start": status["start"],
        "end": status["end"],
        "state": status["state"],
        "reason": status["reason"],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn window(start: &str, end: &str) -> Config {
        Config { enabled: true, start: start.into(), end: end.into(), timezone: "Europe/Paris".into() }
    }

    fn paris(hour: u32, minute: u32) -> DateTime<Utc> {
        chrono_tz::Europe::Paris
            .with_ymd_and_hms(2026, 11, 29, hour, minute, 0)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn a_window_across_midnight_covers_the_night_only() {
        let config = window("23:00", "07:00");
        assert!(in_window(&config, paris(23, 0)));
        assert!(in_window(&config, paris(3, 0)));
        assert!(!in_window(&config, paris(7, 0)), "the end is excluded");
        assert!(!in_window(&config, paris(12, 0)));
    }

    #[test]
    fn a_window_within_a_day() {
        let config = window("01:00", "07:30");
        assert!(in_window(&config, paris(1, 0)));
        assert!(!in_window(&config, paris(0, 59)));
        assert!(!in_window(&config, paris(7, 30)));
    }

    #[test]
    fn a_hold_keeps_the_radios_on_through_the_quiet_window_only() {
        let config = window("23:00", "07:00");
        let quiet = decide(&config, paris(3, 0), true, false);
        assert_eq!(held(quiet, None), (true, "quiet_window"));
        assert_eq!(held(quiet, Some("light_program")), (false, "light_program"));
        // Radios that are on anyway keep their own reason.
        let day = decide(&config, paris(12, 0), true, false);
        assert_eq!(held(day, Some("light_program")), (false, "outside_window"));
    }

    #[test]
    fn the_decision_follows_the_v1_order() {
        let config = window("23:00", "07:00");
        let mut disabled = config.clone();
        disabled.enabled = false;
        assert_eq!(decide(&disabled, paris(3, 0), true, false), (false, "disabled"));
        assert_eq!(decide(&config, paris(12, 0), false, true), (false, "outside_window"));
        assert_eq!(decide(&config, paris(3, 0), false, true), (false, "wake_session"));
        assert_eq!(decide(&config, paris(3, 0), false, false), (false, "clock_untrusted"));
        assert_eq!(decide(&config, paris(3, 0), true, false), (true, "quiet_window"));
    }

    #[test]
    fn updates_are_validated_like_settings() {
        let attrs = |value: Value| value.as_object().unwrap().clone();
        let stored = update(None, &attrs(json!({"enabled": true}))).unwrap();
        assert_eq!(stored, json!({"enabled": true, "start": "23:00", "end": "07:00", "timezone": "Europe/Paris"}));
        let errors = update(None, &attrs(json!({"enabled": "yes", "start": "24:00", "end": "7:00"}))).unwrap_err();
        assert_eq!(errors["enabled"], "must be a boolean");
        assert_eq!(errors["start"], "must be HH:MM");
        assert_eq!(errors["end"], "must be HH:MM");
        let errors = update(None, &attrs(json!({"start": "07:00"}))).unwrap_err();
        assert_eq!(errors["end"], "must differ from start");
    }

    #[test]
    fn rfkill_soft_blocks_wlan_and_bluetooth_only() {
        let root = tempfile::tempdir().unwrap();
        for (name, kind) in [("rfkill0", "wlan"), ("rfkill1", "bluetooth"), ("rfkill2", "nfc")] {
            let path = root.path().join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("type"), format!("{kind}\n")).unwrap();
            std::fs::write(path.join("name"), format!("phy-{kind}\n")).unwrap();
            std::fs::write(path.join("soft"), "0\n").unwrap();
            std::fs::write(path.join("hard"), "0\n").unwrap();
        }
        let mut radio = NightRadio::new(Rfkill::new(root.path()));
        let config = window("23:00", "07:00");
        assert!(radio.evaluate(0, &config, paris(3, 0), true, false));
        assert_eq!(std::fs::read_to_string(root.path().join("rfkill0/soft")).unwrap(), "1");
        assert_eq!(std::fs::read_to_string(root.path().join("rfkill1/soft")).unwrap(), "1");
        assert_eq!(std::fs::read_to_string(root.path().join("rfkill2/soft")).unwrap(), "0\n");
        assert_eq!(radio.status(&config)["state"], "silenced");

        assert!(!radio.tick(1_000, &config, paris(12, 0), true, false), "within the interval");
        assert!(radio.tick(5_000, &config, paris(12, 0), true, false));
        assert_eq!(std::fs::read_to_string(root.path().join("rfkill0/soft")).unwrap(), "0");
        assert_eq!(radio.status(&config)["reason"], "outside_window");
    }

    #[test]
    fn without_radios_the_state_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        let mut radio = NightRadio::new(Rfkill::new(root.path()));
        let config = window("23:00", "07:00");
        radio.evaluate(0, &config, paris(12, 0), true, false);
        assert_eq!(radio.status(&config)["state"], "error");
        assert_eq!(radio.status(&config)["error"], "no_radio");
    }
}
