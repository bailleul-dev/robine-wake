//! What the Raspberry Pi adds to the shared protocol (`RobineWake.Bluetooth.Command`
//! on the Pi): the night radio, the guide light on the ESP32, imported
//! sounds, breathing and ambience, and the Pi's `state.get` payload.

use std::sync::Arc;

use robine_api::{Context, Device, Extension, ExtensionError, Outcome, STATE_CHANGED};
use serde_json::{json, Map, Value};

use crate::guide_light::GuideLight;
use crate::night_radio::{self, NightRadio};
use crate::v1file::Extra;

/// `@operations` of the Elixir command module, in its order.
pub const OPERATIONS: &[&str] = &[
    "capabilities.get",
    "state.get",
    "alarm.create",
    "alarm.update",
    "alarm.delete",
    "alarm.preview",
    "alarm.trigger",
    "alarm.trigger_strong",
    "nap.start",
    "nap.cancel",
    "session.get",
    "session.snooze",
    "session.dismiss",
    "settings.smartphone_dismiss.set",
    "settings.night_radio.set",
    "clock.confirm",
    "camera.calibrate",
    "history.erase",
    "breathing.start",
    "breathing.volume",
    "breathing.stop",
    "light.program",
    "light.get",
    "light.ambience.volume",
    "remote_button.status",
    "remote_button.pairing.begin",
    "remote_button.pair",
    "remote_button.remove",
    "remote_button.dismiss",
    "device.factory_reset",
];

const LIGHT_OPERATIONS: &[&str] = &["light.program", "light.get", "light.ambience.volume"];

/// Everything outside the device the payloads read, gathered by the host.
pub struct Status {
    /// `Health.snapshot/0`.
    pub health: Value,
    /// `SoundLibrary.list/0`.
    pub sounds: Vec<Value>,
    /// `LoRaServer.safe_status/0`.
    pub lora: Value,
    /// Port of the web server, for the advertised endpoints.
    pub http_port: u16,
}

pub struct Pi<'a> {
    pub extra: &'a mut Extra,
    pub night_radio: &'a mut NightRadio,
    pub light: Option<&'a Arc<GuideLight>>,
    pub status: &'a Status,
    pub clock_trusted: bool,
    pub monotonic_ms: u64,
    pub event_log: &'a crate::event_log::EventLog,
    pub auth: &'a crate::auth::Auth,
}

impl Pi<'_> {
    fn night_radio_config(&self) -> night_radio::Config {
        night_radio::config(self.extra.settings.get("night_radio"))
    }

    fn set_night_radio(
        &mut self,
        device: &Device,
        body: &Map<String, Value>,
        ctx: &Context,
        out: &mut Outcome,
    ) -> Result<Value, ExtensionError> {
        let stored = night_radio::update(self.extra.settings.get("night_radio"), body).map_err(|errors| {
            ExtensionError::Validation(
                errors
                    .into_iter()
                    .map(|(field, message)| (field, message.as_str().unwrap_or_default().to_string()))
                    .collect(),
            )
        })?;
        self.extra.settings.insert("night_radio".into(), stored);
        out.persist = true;
        publish(out, STATE_CHANGED);
        let config = self.night_radio_config();
        let session_active = device.active_session_id().is_some();
        if self
            .night_radio
            .evaluate(self.monotonic_ms, &config, ctx.now, self.clock_trusted, session_active)
        {
            publish(out, STATE_CHANGED);
        }
        Ok(night_radio::dto(&self.night_radio.status(&config)))
    }

    /// `light.program`, forwarded to the ESP32 (`LightAmbience.start/2`).
    fn light_program(&mut self, body: &Map<String, Value>) -> Result<Value, ExtensionError> {
        let light = self.light.ok_or(ExtensionError::Code("capability_unavailable"))?;
        if let Some(ambience) = body.get("ambience") {
            if !ambience.is_null() && ambience.get("sound_id").and_then(Value::as_str).is_none() {
                return Err(ExtensionError::Code("validation_failed"));
            }
        }
        let mut forwarded = body.clone();
        forwarded.remove("ambience");
        light_reply(light.request_blocking("light.program", Value::Object(forwarded)))
    }
}

/// `light_reply/1`: an ESP32 refusal keeps its code, anything else means the
/// light could not be reached.
fn light_reply(result: Result<Value, String>) -> Result<Value, ExtensionError> {
    match result {
        Ok(body) => Ok(body),
        Err(error) => match error.strip_prefix("rejected:") {
            Some(code) => Err(ExtensionError::Code(leak(code))),
            None => Err(ExtensionError::Code("light_unavailable")),
        },
    }
}

/// Error codes are `&'static str`; ESP32 codes come from a small fixed set.
fn leak(code: &str) -> &'static str {
    const KNOWN: &[&str] = &[
        "invalid_body",
        "validation_failed",
        "unsupported_operation",
        "unknown_program",
        "invalid_program",
        "busy",
        "capability_unavailable",
    ];
    KNOWN.iter().find(|known| **known == code).copied().unwrap_or("light_rejected")
}

fn publish(out: &mut Outcome, event: &'static str) {
    if !out.events.contains(&event) {
        out.events.push(event);
    }
}

fn text(value: &Value) -> Value {
    match value {
        Value::Null => Value::Null,
        Value::String(_) => value.clone(),
        other => Value::String(other.to_string()),
    }
}

fn nested<'v>(value: &'v Value, path: &[&str]) -> Option<&'v Value> {
    path.iter()
        .try_fold(value, |value, key| value.get(*key))
        .filter(|value| !value.is_null())
}

/// `device_dto/1`.
pub fn device_dto(health: &Value) -> Value {
    let or = |path: &[&str], default: Value| nested(health, path).cloned().unwrap_or(default);
    json!({
        "state": text(&health["state"]),
        "now": health["now"],
        "target": health["target"],
        "version": health["version"],
        "clock_trusted": or(&["clock", "trusted"], json!(false)),
        "camera": {
            "enabled": false,
            "state": text(&or(&["camera", "driver_health", "state"], json!("unavailable"))),
            "calibrated": or(&["camera", "calibrated"], json!(false)),
            "frames": or(&["camera", "frames"], json!(0)),
        },
        "audio": { "state": text(&or(&["audio", "capabilities", "state"], json!("unavailable"))) },
        "network": { "state": text(&or(&["network", "state"], json!("unavailable"))) },
        "firmware": {
            "version": or(&["firmware", "version"], health["version"].clone()),
            "validation": text(&or(&["firmware", "validation"], json!("unknown"))),
        },
        "updates": {
            "state": text(&or(&["updates", "state"], json!("unavailable"))),
            "reason": text(&or(&["updates", "reason"], Value::Null)),
        },
    })
}

/// `transport_dto/1`.
fn transport_dto(health: &Value, port: u16) -> Value {
    let endpoints: Vec<Value> = nested(health, &["network", "ipv4_addresses"])
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|address| json!(format!("http://{address}:{port}/api/v1/command")))
        .collect();
    json!({ "preferred": "http", "http_endpoints": endpoints, "fallback": "bluetooth" })
}

/// `sound_dto/1`.
fn sound_dto(sound: &Value) -> Value {
    let mut selected = Map::new();
    for key in ["id", "title", "artist", "duration_ms", "intensity", "source"] {
        if let Some(value) = sound.get(key).filter(|value| !value.is_null()) {
            selected.insert(key.into(), value.clone());
        }
    }
    Value::Object(selected)
}

impl Extension for Pi<'_> {
    fn operations(&self, _device: Vec<&'static str>) -> Vec<&'static str> {
        OPERATIONS
            .iter()
            .copied()
            // camera_enabled: false on the Pi 3 (config/target.exs).
            .filter(|operation| *operation != "camera.calibrate")
            .filter(|operation| self.light.is_some() || !LIGHT_OPERATIONS.contains(operation))
            .collect()
    }

    fn dispatch(
        &mut self,
        device: &mut Device,
        operation: &str,
        body: &Map<String, Value>,
        ctx: &Context,
        out: &mut Outcome,
    ) -> Option<Result<Value, ExtensionError>> {
        let result = match operation {
            "settings.night_radio.set" => self.set_night_radio(device, body, ctx, out),
            "camera.calibrate" => Err(ExtensionError::Code("capability_unavailable")),
            "light.program" => self.light_program(body),
            "light.get" => match self.light {
                Some(light) => light_reply(light.request_blocking("light.get", json!({}))),
                None => Err(ExtensionError::Code("capability_unavailable")),
            },
            // Breathing and the light ambience play procedural sound on the
            // speaker: not ported yet (docs/PARITY_V1.md).
            "breathing.start" | "breathing.volume" | "breathing.stop" | "light.ambience.volume" => {
                Err(ExtensionError::Code("capability_unavailable"))
            }
            // The guide light is on the ESP32: light.set is not a Pi operation.
            "light.set" => Err(ExtensionError::Code("unsupported_operation")),
            _ => return None,
        };
        Some(result)
    }

    fn capabilities(&self, capabilities: &mut Map<String, Value>) {
        capabilities.insert("response_transport".into(), json!("paged-read-v1"));
    }

    fn state(&self, _device: &Device, _ctx: &Context, state: &mut Map<String, Value>) {
        let health = &self.status.health;
        let config = self.night_radio_config();
        state.insert("device".into(), device_dto(health));
        state.insert(
            "sounds".into(),
            Value::Array(self.status.sounds.iter().map(sound_dto).collect()),
        );
        state.remove("hue");
        state.remove("hue_targets");
        state.insert("breathing".into(), json!({ "active": false }));
        state.insert("light_ambience".into(), json!({ "active": false }));
        state.insert("lora".into(), self.status.lora.clone());
        state.insert(
            "night_radio".into(),
            night_radio::dto(&self.night_radio.status(&config)),
        );
        state.insert("transport".into(), transport_dto(health, self.status.http_port));
    }

    fn factory_reset(&mut self, out: &mut Outcome) {
        // Settings.reset/0 starts from empty settings: the quiet window goes
        // back to its defaults.
        self.extra.settings.clear();
        out.persist = true;
        if let Err(error) = self.event_log.clear(chrono::Utc::now()) {
            eprintln!("event log: cannot clear: {error}");
        }
        if let Err(error) = self.auth.factory_reset() {
            eprintln!("auth: cannot remove {}: {error}", self.auth.path().display());
        }
    }
}
