//! Versioned command envelopes (`RobineWake.Bluetooth.Command`).

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::device::{DismissOrigin, Error, Result};
use crate::dto::{self, iso8601};
use crate::{Context, Device, Outcome};

const VERSION: u64 = 1;

/// Operations supported by this build, in the order of the Elixir list.
const OPERATIONS: &[&str] = &[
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
    "clock.confirm",
    "history.erase",
    "remote_button.status",
    "remote_button.pairing.begin",
    "remote_button.pair",
    "remote_button.remove",
    "remote_button.dismiss",
    "device.factory_reset",
];

/// Operations of a device with a light wired to it.
const LIGHT_OPERATIONS: &[&str] = &["light.set", "light.program", "light.get"];

/// Operations whose dispatch clause accepts any body (`dispatch/2` matches
/// `_body`): a body that is not an object is ignored, where the others answer
/// `invalid_body`.
const ANY_BODY: &[&str] = &[
    "capabilities.get",
    "state.get",
    "nap.cancel",
    "session.get",
    "session.snooze",
    "session.dismiss",
    "clock.confirm",
    "history.erase",
    "breathing.stop",
    "light.get",
    "remote_button.status",
];

/// Read-only operations: replays are answered by executing them again, so
/// only their fingerprint is kept. `CommandCache` keeps every response; not
/// keeping the large read-only ones (`state.get`) saves the ESP32's RAM, and
/// a replayed read answers the current state instead of the first one.
const READ_ONLY: &[&str] = &[
    "capabilities.get",
    "state.get",
    "alarm.preview",
    "session.get",
    "remote_button.status",
    "light.get",
];

struct CacheEntry {
    id: String,
    fingerprint: [u8; 32],
    response: Option<Vec<u8>>,
}

/// Bounded idempotency cache (`RobineWake.CommandCache`).
#[derive(Default)]
pub(crate) struct CommandCache {
    entries: VecDeque<CacheEntry>,
}

impl CommandCache {
    fn get(&self, id: &str) -> Option<&CacheEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    fn put(&mut self, entry: CacheEntry, capacity: usize) {
        self.entries.push_back(entry);
        while self.entries.len() > capacity.max(1) {
            self.entries.pop_front();
        }
    }
}

/// Failure of an [`Extension`] operation, answered like a device error.
#[derive(Debug, PartialEq, Eq)]
pub enum ExtensionError {
    Code(&'static str),
    /// Field messages, answered as `validation_failed`.
    Validation(BTreeMap<String, String>),
}

impl From<ExtensionError> for Error {
    fn from(error: ExtensionError) -> Self {
        match error {
            ExtensionError::Code(code) => Error::Code(code),
            ExtensionError::Validation(errors) => Error::Validation(errors),
        }
    }
}

/// Operations a host adds to the protocol (night radio, breathing, a light
/// on another board on the Raspberry Pi), served through the same envelope,
/// idempotency cache and error codes as the device's own.
pub trait Extension {
    /// The advertised operation list, given the device's own.
    fn operations(&self, device: Vec<&'static str>) -> Vec<&'static str> {
        device
    }

    /// Handles `operation` before the device does; `None` leaves it to the
    /// device.
    fn dispatch(
        &mut self,
        _device: &mut Device,
        _operation: &str,
        _body: &Map<String, Value>,
        _ctx: &Context,
        _out: &mut Outcome,
    ) -> Option<core::result::Result<Value, ExtensionError>> {
        None
    }

    /// Completes the `capabilities.get` answer.
    fn capabilities(&self, _capabilities: &mut Map<String, Value>) {}

    /// Completes the `state.get` payload.
    fn state(&self, _device: &Device, _ctx: &Context, _state: &mut Map<String, Value>) {}

    /// Called after a successful `device.factory_reset`.
    fn factory_reset(&mut self, _out: &mut Outcome) {}
}

/// The device alone, as on the ESP32.
pub struct NoExtension;

impl Extension for NoExtension {}

impl Device {
    /// Executes one `POST /api/v1/command` body and returns the JSON response.
    pub fn handle(&mut self, request: &[u8], ctx: &Context) -> (Vec<u8>, Outcome) {
        self.handle_with(request, ctx, &mut NoExtension)
    }

    /// [`Device::handle`] with the operations of a host [`Extension`].
    pub fn handle_with(&mut self, request: &[u8], ctx: &Context, ext: &mut dyn Extension) -> (Vec<u8>, Outcome) {
        let mut out = Outcome::default();
        let response = match serde_json::from_slice::<Value>(request) {
            Ok(Value::Object(envelope)) => self.handle_envelope(&envelope, ctx, ext, &mut out),
            _ => serialize(&dto::failure(&Value::Null, "invalid_envelope", None)),
        };
        (response, out)
    }

    fn handle_envelope(
        &mut self,
        envelope: &Map<String, Value>,
        ctx: &Context,
        ext: &mut dyn Extension,
        out: &mut Outcome,
    ) -> Vec<u8> {
        let id = envelope.get("id").cloned().unwrap_or(Value::Null);
        let version = envelope.get("v");
        let operation = envelope.get("op").and_then(Value::as_str);
        if let (Some(operation), true) = (operation, version.and_then(Value::as_u64) == Some(VERSION)) {
            return match id.as_str() {
                Some(request_id) => self.execute_cached(request_id, operation, envelope, ctx, ext, out),
                None => self.execute(operation, envelope, ctx, ext, out),
            };
        }
        // `version != @version` compares numbers: 1.0 is not unsupported.
        if version.is_some_and(|version| version.as_f64() != Some(VERSION as f64)) {
            return serialize(&dto::failure(&id, "unsupported_version", None));
        }
        // Kept during the prototype transition (`migrate_legacy/1`).
        if envelope.contains_key("action") {
            return self.handle_envelope(&migrate_legacy(envelope), ctx, ext, out);
        }
        serialize(&dto::failure(&id, "invalid_envelope", None))
    }

    fn execute_cached(
        &mut self,
        request_id: &str,
        operation: &str,
        envelope: &Map<String, Value>,
        ctx: &Context,
        ext: &mut dyn Extension,
        out: &mut Outcome,
    ) -> Vec<u8> {
        let fingerprint: [u8; 32] = Sha256::digest(serialize(&Value::Object(envelope.clone()))).into();
        if let Some(entry) = self.cache.get(request_id) {
            if entry.fingerprint != fingerprint {
                return serialize(&dto::failure(&json!(request_id), "request_id_reused", None));
            }
            if let Some(response) = &entry.response {
                return response.clone();
            }
            return self.execute(operation, envelope, ctx, ext, out);
        }

        let response = self.execute(operation, envelope, ctx, ext, out);
        let stored = (!READ_ONLY.contains(&operation)).then(|| response.clone());
        let capacity = self.platform.limits.command_cache_entries;
        self.cache.put(
            CacheEntry {
                id: request_id.into(),
                fingerprint,
                response: stored,
            },
            capacity,
        );
        response
    }

    fn execute(
        &mut self,
        operation: &str,
        envelope: &Map<String, Value>,
        ctx: &Context,
        ext: &mut dyn Extension,
        out: &mut Outcome,
    ) -> Vec<u8> {
        let id = envelope.get("id").cloned().unwrap_or(Value::Null);
        let empty = Map::new();
        // `Map.get(request, "body", %{})`: `null` is a body, not an object.
        let body = match envelope.get("body") {
            None => &empty,
            Some(Value::Object(body)) => body,
            Some(_) if ANY_BODY.contains(&operation) => &empty,
            Some(_) => {
                let known = OPERATIONS.contains(&operation)
                    || LIGHT_OPERATIONS.contains(&operation)
                    || ext.operations(self.operations()).contains(&operation);
                let code = if known { "invalid_body" } else { "unsupported_operation" };
                return serialize(&dto::failure(&id, code, None));
            }
        };

        let mut local = Outcome::default();
        let result = match ext.dispatch(self, operation, body, ctx, &mut local) {
            Some(result) => result.map_err(Error::from),
            None => self.dispatch(operation, body, ctx, ext, &mut local),
        };
        let response = match result {
            Ok(result) => {
                out.merge(local);
                dto::success(&id, result)
            }
            // A failed operation leaves no side effect to apply.
            Err(Error::Code(code)) => dto::failure(&id, code, None),
            Err(Error::Validation(errors)) => {
                dto::failure(&id, "validation_failed", Some(json!(errors)))
            }
        };
        serialize(&response)
    }

    fn dispatch(
        &mut self,
        operation: &str,
        body: &Map<String, Value>,
        ctx: &Context,
        ext: &mut dyn Extension,
        out: &mut Outcome,
    ) -> Result<Value> {
        let text = |key: &str| body.get(key).and_then(Value::as_str);
        let body_value = || Value::Object(body.clone());

        if self.platform.light.is_none() && LIGHT_OPERATIONS.contains(&operation) {
            return Err(Error::Code("unsupported_operation"));
        }

        match operation {
            "capabilities.get" => {
                let mut capabilities = Map::new();
                capabilities.insert("contract_version".into(), json!(VERSION));
                capabilities.insert("security".into(), json!("remote-button-hmac-sha256-counter"));
                capabilities.insert("operations".into(), json!(ext.operations(self.operations())));
                capabilities.insert("response_transport".into(), json!("http"));
                ext.capabilities(&mut capabilities);
                Ok(Value::Object(capabilities))
            }
            "state.get" => {
                let mut state = match self.state_payload(ctx) {
                    Value::Object(state) => state,
                    _ => unreachable!("the state payload is an object"),
                };
                ext.state(self, ctx, &mut state);
                Ok(Value::Object(state))
            }

            "alarm.create" => {
                let alarm = self.create_alarm(&body_value(), ctx, out)?;
                Ok(dto::alarm(&alarm, ctx.now))
            }
            "alarm.update" => match (text("alarm_id"), body.get("alarm")) {
                (Some(id), Some(Value::Object(attrs))) => {
                    let alarm = self.update_alarm(id, attrs, ctx, out)?;
                    Ok(dto::alarm(&alarm, ctx.now))
                }
                _ => Err(Error::Code("invalid_body")),
            },
            "alarm.delete" => match (text("alarm_id"), body.get("revision")) {
                (Some(id), Some(revision)) if revision.is_i64() => {
                    self.delete_alarm(id, revision, ctx, out)?;
                    Ok(json!({ "deleted": id }))
                }
                _ => Err(Error::Code("invalid_body")),
            },
            "alarm.preview" => {
                let alarm = robine_core::Alarm::new(&body_value(), ctx.now)?;
                let occurrences: Vec<Value> = alarm
                    .next_occurrences(5, ctx.now)
                    .iter()
                    .map(|at| Value::String(iso8601(at)))
                    .collect();
                Ok(json!({ "next_occurrences": occurrences }))
            }
            "alarm.trigger" => {
                let id = text("alarm_id").ok_or(Error::Code("invalid_body"))?;
                self.trigger_alarm(id, false, ctx, out)?;
                Ok(json!({ "state": "starting" }))
            }
            "alarm.trigger_strong" => {
                let id = text("alarm_id").ok_or(Error::Code("invalid_body"))?;
                self.trigger_alarm(id, true, ctx, out)?;
                Ok(json!({ "state": "starting", "phase": "strong" }))
            }

            "nap.start" => {
                let minutes = body.get("duration_minutes").ok_or(Error::Code("invalid_body"))?;
                let alarm = self.start_nap(minutes, ctx, out)?;
                Ok(dto::alarm(&alarm, ctx.now))
            }
            "nap.cancel" => {
                self.cancel_nap(ctx, out)?;
                Ok(json!({ "cancelled": true }))
            }

            "session.get" => Ok(json!({ "active_session": self.active_session() })),
            "session.snooze" => self.snooze(ctx, out),
            "session.dismiss" => {
                let mut session = self.dismiss(DismissOrigin::Smartphone, ctx, out)?;
                // `session_dto/1` defaults `test_mode` to false.
                if let Value::Object(session) = &mut session {
                    session.entry("test_mode").or_insert(Value::Bool(false));
                }
                Ok(session)
            }

            "settings.smartphone_dismiss.set" => match body.get("enabled") {
                Some(Value::Bool(enabled)) => self.set_smartphone_dismiss(*enabled, out),
                _ => Err(Error::Code("invalid_body")),
            },
            // `ClockQuality.confirm/0` and its public status.
            "clock.confirm" => {
                out.clock_confirmed = true;
                out.publish(crate::STATE_CHANGED);
                Ok(json!({
                    "state": "healthy",
                    "quality": "trusted",
                    "trusted": true,
                    "source": "user_confirmed",
                    "confirmed_at": iso8601(&ctx.now),
                    "reason": null,
                }))
            }
            "history.erase" => {
                self.erase_history(out);
                Ok(json!({ "erased": true }))
            }

            "remote_button.status" => Ok(self.remote_button_status(ctx)),
            "remote_button.pairing.begin" => self.begin_pairing(body.get("duration_seconds"), ctx, out),
            "remote_button.pair" => match (text("button_id"), text("name")) {
                (Some(id), Some(name)) => self.pair_button(id, name, ctx, out),
                _ => Err(Error::Code("invalid_body")),
            },
            "remote_button.remove" => {
                let id = text("button_id").ok_or(Error::Code("invalid_body"))?;
                self.remove_button(id, out)?;
                Ok(json!({ "removed": id }))
            }
            "remote_button.dismiss" => self.remote_dismiss(body, ctx, out),

            "light.set" => self.set_light(body, ctx),
            "light.program" => self.start_light_program(body, ctx),
            "light.get" => Ok(self.light_status(ctx)),

            "device.factory_reset" => match text("confirmation") {
                Some("RESET") => {
                    self.factory_reset(ctx, out);
                    ext.factory_reset(out);
                    Ok(json!({ "factory_reset": true }))
                }
                _ => Err(Error::Code("invalid_body")),
            },

            _ => Err(Error::Code("unsupported_operation")),
        }
    }

    fn operations(&self) -> Vec<&'static str> {
        let mut operations = OPERATIONS.to_vec();
        if self.platform.light.is_some() {
            operations.extend_from_slice(LIGHT_OPERATIONS);
        }
        operations
    }

    fn state_payload(&self, ctx: &Context) -> Value {
        let alarms: Vec<Value> = self.alarms().iter().map(|alarm| dto::alarm(alarm, ctx.now)).collect();
        let endpoints: Vec<Value> = ctx
            .ipv4
            .iter()
            .map(|[a, b, c, d]| {
                Value::String(alloc::format!(
                    "http://{a}.{b}.{c}.{d}:{}/api/v1/command",
                    self.platform.http_port
                ))
            })
            .collect();
        let state = if ctx.clock_trusted { "healthy" } else { "degraded" };
        let audio = if self.platform.audio_available { "available" } else { "unavailable" };

        json!({
            "device": {
                "state": state,
                "now": iso8601(&ctx.now),
                "target": self.platform.target,
                "version": self.platform.firmware_version,
                "clock_trusted": ctx.clock_trusted,
                "camera": { "enabled": false, "state": "unavailable", "calibrated": false, "frames": 0 },
                "audio": { "state": audio },
                "network": { "state": if ctx.ipv4.is_some() { "connected" } else { "unavailable" } },
                "firmware": { "version": self.platform.firmware_version, "validation": "unknown" },
                "updates": { "state": "unavailable", "reason": null },
            },
            "alarms": alarms,
            "sounds": self.platform.sounds,
            "recent_sessions": self.recent_sessions(8),
            "active_session": self.active_session(),
            "smartphone_dismiss": self.smartphone_dismiss(),
            "remote_button": self.remote_button_status(ctx),
            "transport": {
                "preferred": "http",
                "http_endpoints": endpoints,
                "fallback": "none",
            },
        })
    }
}

/// `migrate_legacy/1`: the `action` envelope of the prototype.
fn migrate_legacy(legacy: &Map<String, Value>) -> Map<String, Value> {
    let action = legacy.get("action").cloned().unwrap_or(Value::Null);
    let field = |key: &str| legacy.get(key).cloned().unwrap_or(Value::Null);
    let operation = match action.as_str() {
        Some("get_state") => json!("state.get"),
        Some("create_alarm") => json!("alarm.create"),
        Some("update_alarm") => json!("alarm.update"),
        Some("delete_alarm") => json!("alarm.delete"),
        _ => action.clone(),
    };
    let body = match action.as_str() {
        Some("create_alarm") => legacy.get("payload").cloned().unwrap_or_else(|| json!({})),
        Some("update_alarm") => json!({ "alarm_id": field("alarm_id"), "alarm": field("payload") }),
        Some("delete_alarm") => {
            let mut body = Map::new();
            for key in ["alarm_id", "revision"] {
                if let Some(value) = legacy.get(key) {
                    body.insert(key.into(), value.clone());
                }
            }
            Value::Object(body)
        }
        _ => json!({}),
    };
    let mut migrated = Map::new();
    migrated.insert("v".into(), json!(VERSION));
    migrated.insert("id".into(), field("id"));
    migrated.insert("op".into(), operation);
    migrated.insert("body".into(), body);
    migrated
}

fn serialize(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("JSON values always serialize")
}
