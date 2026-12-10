//! What the Raspberry Pi adds to the shared protocol (`RobineWake.Bluetooth.Command`
//! on the Pi): the night radio, the guide light on the ESP32, imported
//! sounds, breathing and ambience, and the Pi's `state.get` payload.


use robine_api::{Context, Device, Extension, ExtensionError, Outcome, STATE_CHANGED};
use serde_json::{json, Map, Value};

use crate::ambience::{self, LightAmbience};
use crate::breathing::{self, Breathing};
use crate::dimmer_light::{self, DimmerLight};
use crate::dimmer_settings;
use crate::room_light::RoomLight;
use crate::night_radio::{self, NightRadio};
use crate::speaker::Env;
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
    "settings.light_dimmer.set",
    "clock.confirm",
    "camera.calibrate",
    "history.erase",
    "breathing.start",
    "breathing.volume",
    "breathing.stop",
    "light.program",
    "light.get",
    "light.ambience.volume",
    "light.dimmer.status",
    "light.dimmer.pair",
    "light.dimmer.pairing.cancel",
    "light.dimmer.remove",
    "light.dimmer.test",
    "light.dimmer.set",
    "light.dimmer.share",
    "remote_button.status",
    "remote_button.pairing.begin",
    "remote_button.pair",
    "remote_button.remove",
    "remote_button.dismiss",
    "device.factory_reset",
];

const LIGHT_OPERATIONS: &[&str] = &["light.program", "light.get", "light.ambience.volume"];

/// Offered by a build that drives a Matter dimmer (ACC-005).
const DIMMER_OPERATIONS: &[&str] = &[
    "light.dimmer.status",
    "light.dimmer.pair",
    "light.dimmer.pairing.cancel",
    "light.dimmer.remove",
    "light.dimmer.test",
    "light.dimmer.set",
    "light.dimmer.share",
];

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
    pub light: &'a RoomLight,
    /// The Matter dimmer, when this build drives one.
    pub dimmer: Option<&'a DimmerLight>,
    pub status: &'a Status,
    pub clock_trusted: bool,
    pub monotonic_ms: u64,
    pub event_log: &'a crate::event_log::EventLog,
    pub auth: &'a crate::auth::Auth,
    pub evening: &'a mut Evening,
    /// The speaker, the light and the clock of the evening sessions.
    pub env: Env<'a>,
}

/// The evening sessions: `RobineWake.Breathing` and `RobineWake.LightAmbience`.
#[derive(Default)]
pub struct Evening {
    pub breathing: Breathing,
    pub ambience: LightAmbience,
}

impl Evening {
    /// `WakeSession.begin_ringing/1`: `Breathing.interrupt/0` and
    /// `LightAmbience.interrupt/0`, before the dawn and the alarm sound.
    pub fn wake_started(&mut self, env: &mut Env) {
        if self.breathing.active() {
            self.breathing.interrupt(env);
        }
        if self.ambience.active() {
            self.ambience.interrupt(env);
        }
    }

    /// The timers of both sessions: the last breath, the ambience ticks.
    pub fn tick(&mut self, env: &mut Env) {
        self.breathing.tick(env);
        self.ambience.tick(env);
    }
}

/// `is_integer/1` on a JSON value; integers beyond `i64` saturate (they are
/// out of every range anyway).
fn json_integer(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) if number.is_i64() => number.as_i64(),
        Value::Number(number) if number.is_u64() => Some(i64::MAX),
        _ => None,
    }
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

    /// `settings.light_dimmer.set`: the ceilings of the light programs on
    /// the dimmer (ACC-005).
    fn set_light_dimmer(&mut self, body: &Map<String, Value>, out: &mut Outcome) -> Result<Value, ExtensionError> {
        let stored = dimmer_settings::update(self.extra.settings.get("light_dimmer"), body).map_err(|errors| {
            ExtensionError::Validation(
                errors
                    .into_iter()
                    .map(|(field, message)| (field, message.as_str().unwrap_or_default().to_string()))
                    .collect(),
            )
        })?;
        self.extra.settings.insert("light_dimmer".into(), stored);
        out.persist = true;
        publish(out, STATE_CHANGED);
        if let Some(dimmer) = self.dimmer {
            dimmer.set_config(dimmer_settings::config(self.extra.settings.get("light_dimmer")));
        }
        Ok(self.light_dimmer_dto())
    }

    /// `light_dimmer` of the state: the dimmer and its ceilings.
    fn light_dimmer_dto(&self) -> Value {
        let mut dto = self.dimmer.map_or_else(dimmer_light::absent_dto, DimmerLight::dto);
        dto.insert("settings".into(), dimmer_settings::dto(self.extra.settings.get("light_dimmer")));
        Value::Object(dto)
    }

    /// `light.dimmer.*`: the pairing of the dimmer and the trial of a level.
    fn light_dimmer(
        &mut self,
        device: &Device,
        operation: &str,
        body: &Map<String, Value>,
        out: &mut Outcome,
    ) -> Result<Value, ExtensionError> {
        let dimmer = self.dimmer.ok_or(ExtensionError::Code("capability_unavailable"))?;
        match operation {
            "light.dimmer.pair" => {
                // The evening sessions keep the strip until the pairing is done.
                dimmer.pair(body, device.active_session_id().is_some())
            }
            "light.dimmer.pairing.cancel" => {
                dimmer.cancel_pairing();
                Ok(())
            }
            "light.dimmer.remove" => {
                // What plays on the dimmer ends with it.
                self.evening.breathing.stop(&mut self.env);
                self.evening.ambience.stop(&mut self.env);
                dimmer.remove()
            }
            "light.dimmer.test" => dimmer.test(body),
            "light.dimmer.set" => dimmer.set(body),
            "light.dimmer.share" => dimmer.share(),
            _ => Ok(()),
        }
        .map_err(ExtensionError::Code)?;
        publish(out, STATE_CHANGED);
        Ok(self.light_dimmer_dto())
    }

    /// `light.program`, forwarded to the ESP32 (`LightAmbience.start/2`).
    /// A new program ends the breathing session, whose strip it takes; the
    /// optional `ambience` plays along and ends with the light.
    fn light_program(&mut self, device: &Device, body: &Map<String, Value>) -> Result<Value, ExtensionError> {
        // `ambience/1`.
        let request = match body.get("ambience") {
            None | Some(Value::Null) => None,
            Some(ambience) => match ambience.get("sound_id").and_then(Value::as_str) {
                Some(sound_id) => Some(ambience::Request {
                    sound_id: sound_id.to_string(),
                    volume: ambience.get("volume_percent").map_or(Some(ambience::DEFAULT_VOLUME), json_integer),
                }),
                None => return Err(ExtensionError::Code("validation_failed")),
            },
        };
        self.evening.breathing.stop(&mut self.env);
        let mut forwarded = body.clone();
        forwarded.remove("ambience");
        let sounds = &self.status.sounds;
        let exists = |id: &str| sounds.iter().any(|sound| sound["id"] == id);
        let wake_active = device.active_session_id().is_some();
        light_reply(self.evening.ambience.start(&mut self.env, forwarded, request, exists, wake_active))
    }

    /// `breathing.start`: the light ambience stops first.
    fn breathing_start(&mut self, device: &Device, body: &Map<String, Value>) -> Result<Value, ExtensionError> {
        let cadence = body.get("cadence").and_then(Value::as_str);
        let minutes = body.get("duration_minutes").and_then(json_integer);
        let (Some(cadence), Some(minutes)) = (cadence, minutes) else {
            return Err(ExtensionError::Code("invalid_body"));
        };
        self.evening.ambience.stop(&mut self.env);
        let volume = body.get("volume_percent").map_or(Some(breathing::DEFAULT_VOLUME), json_integer);
        let wake_active = device.active_session_id().is_some();
        self.evening
            .breathing
            .start(&mut self.env, cadence, minutes, volume, wake_active)
            .map_err(ExtensionError::Code)
    }

    fn volume_percent(body: &Map<String, Value>) -> Result<i64, ExtensionError> {
        body.get("volume_percent").and_then(json_integer).ok_or(ExtensionError::Code("invalid_body"))
    }
}

/// `light_reply/1`: an ESP32 refusal keeps its code, anything else means the
/// light could not be reached.
fn light_reply(result: Result<Value, String>) -> Result<Value, ExtensionError> {
    match result {
        Ok(body) => Ok(body),
        Err(error) => match error.strip_prefix("rejected:") {
            Some(code) => Err(ExtensionError::Code(leak(code))),
            None => Err(ExtensionError::Code(match error.as_str() {
                "capability_unavailable" => "capability_unavailable",
                "invalid_ambience_volume" => "invalid_ambience_volume",
                "sound_not_found" => "sound_not_found",
                "wake_session_active" => "wake_session_active",
                _ => "light_unavailable",
            })),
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
            .filter(|operation| self.light.available() || !LIGHT_OPERATIONS.contains(operation))
            .filter(|operation| self.dimmer.is_some() || !DIMMER_OPERATIONS.contains(operation))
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
            "settings.light_dimmer.set" => self.set_light_dimmer(body, out),
            "camera.calibrate" => Err(ExtensionError::Code("capability_unavailable")),
            "light.program" => self.light_program(device, body),
            "light.get" => light_reply(self.light.get()),
            operation if DIMMER_OPERATIONS.contains(&operation) => self.light_dimmer(device, operation, body, out),
            "breathing.start" => self.breathing_start(device, body),
            "breathing.volume" => Self::volume_percent(body).and_then(|volume| {
                self.evening.breathing.set_volume(&mut self.env, Some(volume)).map_err(ExtensionError::Code)
            }),
            "breathing.stop" => Ok(self.evening.breathing.stop(&mut self.env)),
            "light.ambience.volume" => Self::volume_percent(body).and_then(|volume| {
                self.evening.ambience.set_volume(&mut self.env, Some(volume)).map_err(ExtensionError::Code)
            }),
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
        state.insert("breathing".into(), self.evening.breathing.status(self.env.time));
        state.insert("light_ambience".into(), self.evening.ambience.status(self.env.time));
        state.insert("light_dimmer".into(), self.light_dimmer_dto());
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
        self.evening.breathing.stop(&mut self.env);
        self.evening.ambience.stop(&mut self.env);
        // The dimmer is forgotten, and told so if it can be reached.
        if let Some(dimmer) = self.dimmer {
            dimmer.cancel_pairing();
            let _ = dimmer.remove();
            dimmer.set_config(dimmer_settings::config(None));
        }
        if let Err(error) = self.event_log.clear(chrono::Utc::now()) {
            eprintln!("event log: cannot clear: {error}");
        }
        if let Err(error) = self.auth.factory_reset() {
            eprintln!("auth: cannot remove {}: {error}", self.auth.path().display());
        }
    }
}
