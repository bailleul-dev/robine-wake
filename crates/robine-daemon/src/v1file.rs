//! The v1 settings file (`RobineWake.Persistence`, `robine_wake.json`).
//!
//! The Raspberry Pi keeps the file of the Elixir firmware, schema 1, so that
//! moving between v1 and this daemon, in either direction, keeps the alarms,
//! the history, the paired buttons and the settings. [`robine_api::Device`]
//! has its own snapshot shape: this module converts between the two, and
//! keeps the v1 keys the device does not model (session details, unknown
//! settings) so that a round trip loses nothing.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use robine_core::Alarm;
use serde_json::{json, Map, Value};

pub const SCHEMA_VERSION: u64 = 1;

/// What the file holds besides the device state.
#[derive(Clone, Debug, Default)]
pub struct Extra {
    /// `settings` keys other than those the device owns (`night_radio`, …).
    pub settings: Map<String, Value>,
    /// v1 session objects by id, merged back when the session is saved.
    pub sessions: HashMap<String, Map<String, Value>>,
    /// Top-level keys this daemon does not know.
    pub unknown: Map<String, Value>,
    pub created_at: Option<String>,
}

/// Settings keys the device snapshot carries.
const DEVICE_SETTINGS: &[&str] = &["smartphone_dismiss_enabled", "remote_buttons"];

pub struct V1File {
    path: PathBuf,
}

/// The file could not be read: the device starts empty and the file is left
/// untouched until the next save (`Persistence` degraded mode).
#[derive(Debug)]
pub struct LoadError(pub String);

impl V1File {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads the file and returns the device snapshot it describes, or
    /// `None` when there is no file yet.
    pub fn load(&self, now: DateTime<Utc>) -> Result<Option<(Vec<u8>, Extra)>, LoadError> {
        let contents = match fs::read(&self.path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(LoadError(error.to_string())),
        };
        let data: Value = serde_json::from_slice(&contents).map_err(|error| LoadError(error.to_string()))?;
        let Value::Object(mut data) = data else {
            return Err(LoadError("not a JSON object".into()));
        };
        match data.get("schema_version").and_then(Value::as_u64) {
            Some(SCHEMA_VERSION) => {}
            other => return Err(LoadError(format!("unsupported schema_version {other:?}"))),
        }
        let (snapshot, extra) = to_snapshot(&mut data, now);
        let snapshot = serde_json::to_vec(&snapshot).expect("snapshot serializes");
        Ok(Some((snapshot, extra)))
    }

    /// Writes the device snapshot in the v1 shape: temporary file, fsync,
    /// mode 0600, then rename (`Persistence.write/1`).
    pub fn save(&self, snapshot: &[u8], extra: &Extra, now: DateTime<Utc>) -> std::io::Result<()> {
        let snapshot: Value = serde_json::from_slice(snapshot)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        let data = from_snapshot(&snapshot, extra, now);
        let bytes = serde_json::to_vec_pretty(&data).expect("JSON serializes");

        write_atomically(&self.path, &bytes)
    }
}

/// `Persistence.save/2`: temporary file, fsync, mode 0600, rename, then
/// the directory.
pub fn write_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("json.tmp");
    {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
    fs::rename(&temporary, path)?;
    if let Some(parent) = path.parent() {
        if let Ok(directory) = fs::File::open(parent) {
            let _ = directory.sync_all();
        }
    }
    Ok(())
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// v1 file → `robine_api` snapshot.
fn to_snapshot(data: &mut Map<String, Value>, now: DateTime<Utc>) -> (Value, Extra) {
    let mut extra = Extra {
        created_at: data.get("created_at").and_then(Value::as_str).map(String::from),
        ..Extra::default()
    };

    let alarms: Vec<Value> = data
        .get("alarms")
        .and_then(Value::as_array)
        .map(|alarms| {
            alarms
                .iter()
                .filter_map(|item| match Alarm::new(item, now) {
                    Ok(alarm) => serde_json::to_value(alarm).ok(),
                    Err(errors) => {
                        eprintln!("v1file: alarm dropped, invalid: {errors:?}");
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let mut sessions = Vec::new();
    for session in data.get("sessions").and_then(Value::as_array).into_iter().flatten() {
        let Value::Object(session) = session else { continue };
        let Some(record) = session_record(session) else { continue };
        if let Some(id) = session.get("id").and_then(Value::as_str) {
            extra.sessions.insert(id.to_string(), session.clone());
        }
        sessions.push(record);
    }

    let mut settings = match data.remove("settings") {
        Some(Value::Object(settings)) => settings,
        _ => Map::new(),
    };
    let smartphone_dismiss_enabled = settings
        .get("smartphone_dismiss_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let buttons: Vec<Value> = match settings.get("remote_buttons") {
        Some(Value::Object(buttons)) => buttons.values().filter_map(button_record).collect(),
        _ => Vec::new(),
    };
    for key in DEVICE_SETTINGS {
        settings.remove(*key);
    }
    extra.settings = settings;

    for (key, value) in data.iter() {
        if !matches!(
            key.as_str(),
            "schema_version" | "alarms" | "sessions" | "settings" | "created_at" | "updated_at"
        ) {
            extra.unknown.insert(key.clone(), value.clone());
        }
    }

    let snapshot = json!({
        "version": 1,
        "alarms": alarms,
        "sessions": sessions,
        "buttons": buttons,
        "smartphone_dismiss_enabled": smartphone_dismiss_enabled,
    });
    (snapshot, extra)
}

/// A v1 session as the device keeps it; `None` when it lacks the keys the
/// device needs.
fn session_record(session: &Map<String, Value>) -> Option<Value> {
    let text = |key: &str| session.get(key).and_then(Value::as_str);
    let id = text("id")?;
    let alarm_id = text("alarm_id")?;
    let created_at = text("created_at")?;
    let scheduled_for = text("scheduled_for").unwrap_or(created_at);
    let state = text("state")?;
    let test_mode = matches!(session.get("test_mode"), Some(Value::Bool(true))) || text("test_mode") == Some("true");
    let mut record = json!({
        "id": id,
        "alarm_id": alarm_id,
        "scheduled_for": scheduled_for,
        "created_at": created_at,
        "state": state,
        "test_mode": test_mode,
    });
    // Missed occurrences carry no snooze count.
    if let Some(count) = session.get("snooze_count").and_then(Value::as_i64) {
        record["snooze_count"] = json!(count);
    }
    // What SessionRecovery needs to resume a session after a reboot.
    for key in ["terminal_reason", "ended_at", "started_at", "audio_phase", "snooze_until_utc", "audio_error"] {
        if let Some(value) = text(key) {
            record[key] = json!(value);
        }
    }
    if let Some(audible) = session.get("audible_ms").and_then(Value::as_i64) {
        record["audible_ms"] = json!(audible);
    }
    Some(record)
}

fn button_record(button: &Value) -> Option<Value> {
    let button = button.as_object()?;
    let text = |key: &str| button.get(key).and_then(Value::as_str);
    Some(json!({
        "id": text("id")?,
        "name": text("name").unwrap_or(""),
        "secret_hex": text("secret_hex")?,
        "last_counter": button.get("last_counter").and_then(Value::as_u64).unwrap_or(0),
        "paired_at": text("paired_at")?,
        "last_seen_at": text("last_seen_at"),
    }))
}

/// `robine_api` snapshot → v1 file.
fn from_snapshot(snapshot: &Value, extra: &Extra, now: DateTime<Utc>) -> Value {
    let alarms: Vec<Value> = snapshot["alarms"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|alarm| serde_json::from_value::<Alarm>(alarm.clone()).ok())
        .map(|alarm| Value::Object(alarm.to_map()))
        .collect();

    let sessions: Vec<Value> = snapshot["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .map(|record| {
            let id = record.get("id").and_then(Value::as_str).unwrap_or_default();
            let mut session = extra.sessions.get(id).cloned().unwrap_or_default();
            for (key, value) in record {
                session.insert(key.clone(), value.clone());
            }
            session.entry("terminal_reason").or_insert(Value::Null);
            session.entry("ended_at").or_insert(Value::Null);
            Value::Object(session)
        })
        .collect();

    let mut buttons = Map::new();
    for button in snapshot["buttons"].as_array().into_iter().flatten() {
        if let Some(id) = button.get("id").and_then(Value::as_str) {
            buttons.insert(id.to_string(), button.clone());
        }
    }

    let mut settings = extra.settings.clone();
    settings.insert(
        "smartphone_dismiss_enabled".into(),
        snapshot["smartphone_dismiss_enabled"].clone(),
    );
    settings.insert("remote_buttons".into(), Value::Object(buttons));

    let mut data = extra.unknown.clone();
    data.insert("schema_version".into(), json!(SCHEMA_VERSION));
    data.insert(
        "created_at".into(),
        json!(extra.created_at.clone().unwrap_or_else(|| iso(now))),
    );
    data.insert("updated_at".into(), json!(iso(now)));
    data.insert("alarms".into(), Value::Array(alarms));
    data.insert("sessions".into(), Value::Array(sessions));
    data.insert("settings".into(), Value::Object(settings));
    Value::Object(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use robine_api::{Device, Platform};

    fn platform() -> Platform {
        Platform {
            target: "rpi3",
            firmware_version: "test",
            http_port: 4000,
            sounds: robine_api::sounds::BUNDLED,
            remote_dismiss_enabled: false,
            audio_available: true,
            light: None,
            light_pixels: 0,
            remote_button_transport: robine_api::RemoteButtonTransport::Lora { frequency_hz: 868_100_000 },
            limits: robine_api::Limits::PI,
        }
    }

    fn v1_file() -> Value {
        json!({
            "schema_version": 1,
            "created_at": "2026-10-01T10:00:00Z",
            "updated_at": "2026-11-28T21:54:40Z",
            "alarms": serde_json::from_str::<Value>(include_str!("../tests/fixtures/v1_robine_wake.json")).unwrap()["alarms"],
            "sessions": [{
                "alarm_id": "2E8CD9E1-B641-46F7-B500-CE4F3CA0E849", "audible_ms": 0,
                "audio_error": null, "audio_phase": "gentle", "created_at": "2026-10-29T06:40:00Z",
                "ended_at": "2026-10-29T07:00:28Z", "id": "C8A56C93-DACB-4749-9DEA-75842404930B",
                "scheduled_for": "2026-10-29T07:00:00Z", "snooze_count": 0, "snooze_until_utc": null,
                "started_at": "2026-10-29T06:40:00Z", "state": "dismissed",
                "terminal_reason": "remote_button", "test_mode": "false"
            }],
            "settings": {
                "night_radio": {"enabled": false, "end": "07:30", "start": "01:00", "timezone": "Europe/Paris"},
                "remote_buttons": {"wifi-246f285256ac": {
                    "id": "wifi-246f285256ac", "last_counter": 75, "last_seen_at": "2026-11-28T21:54:40Z",
                    "name": "Bouton Wi-Fi chevet", "paired_at": "2026-10-27T09:16:13Z",
                    "secret_hex": "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"
                }},
                "smartphone_dismiss_enabled": true
            }
        })
    }

    #[test]
    fn a_v1_file_survives_a_round_trip_through_the_device() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("robine_wake.json");
        fs::write(&path, serde_json::to_vec(&v1_file()).unwrap()).unwrap();
        let file = V1File::new(&path);
        let now = Utc::now();

        let (snapshot, extra) = file.load(now).unwrap().unwrap();
        let device = Device::restore(platform(), &snapshot).expect("the device accepts the v1 data");
        file.save(&device.snapshot(), &extra, now).unwrap();

        let written: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let original = v1_file();
        assert_eq!(written["schema_version"], 1);
        assert_eq!(written["created_at"], "2026-10-01T10:00:00Z");
        assert_eq!(written["alarms"].as_array().unwrap().len(), original["alarms"].as_array().unwrap().len());
        assert_eq!(written["alarms"][0]["id"], original["alarms"][0]["id"]);
        assert_eq!(written["settings"]["night_radio"], original["settings"]["night_radio"]);
        assert_eq!(written["settings"]["smartphone_dismiss_enabled"], true);
        let button = &written["settings"]["remote_buttons"]["wifi-246f285256ac"];
        assert_eq!(button["secret_hex"], original["settings"]["remote_buttons"]["wifi-246f285256ac"]["secret_hex"]);
        assert_eq!(button["last_counter"], 75);
        let session = &written["sessions"][0];
        assert_eq!(session["terminal_reason"], "remote_button");
        assert_eq!(session["audio_phase"], "gentle", "v1-only keys are kept");
        assert_eq!(session["test_mode"], false);
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn a_missing_file_is_no_data() {
        let directory = tempfile::tempdir().unwrap();
        let file = V1File::new(directory.path().join("absent.json"));
        assert!(file.load(Utc::now()).unwrap().is_none());
    }

    #[test]
    fn an_unknown_schema_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("robine_wake.json");
        fs::write(&path, br#"{"schema_version": 2}"#).unwrap();
        assert!(V1File::new(&path).load(Utc::now()).is_err());
    }

    #[test]
    fn a_running_v1_session_keeps_what_recovery_needs() {
        let session = json!({
            "id": "s", "alarm_id": "a", "created_at": "2026-11-29T06:40:00Z",
            "scheduled_for": "2026-11-29T07:00:00Z", "state": "snoozed", "snooze_count": 1,
            "started_at": "2026-11-29T06:40:01Z", "audible_ms": 120000, "audio_phase": "gentle",
            "snooze_until_utc": "2026-11-29T07:09:00Z"
        });
        let record = session_record(session.as_object().unwrap()).unwrap();
        assert_eq!(record["started_at"], "2026-11-29T06:40:01Z");
        assert_eq!(record["audible_ms"], 120000);
        assert_eq!(record["snooze_until_utc"], "2026-11-29T07:09:00Z");
        assert_eq!(record["audio_phase"], "gentle");
        let missed = json!({ "id": "m", "alarm_id": "a", "created_at": "2026-11-29T07:00:00Z", "state": "missed" });
        assert!(session_record(missed.as_object().unwrap()).unwrap().get("snooze_count").is_none());
    }
}
