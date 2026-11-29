//! Stateless Model Context Protocol server (`RobineWake.MCP`): JSON-RPC
//! dispatch, tool discovery and the mapping to the device operations. The
//! HTTP transport (origin, rate limit, content negotiation) is in `http`.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::host::Host;

pub const PROTOCOL_VERSION: &str = "2025-06-18";
pub const SUPPORTED_VERSIONS: &[&str] = &[PROTOCOL_VERSION, "2025-03-26"];
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
/// `mcp_max_requests_per_minute`.
pub const MAX_REQUESTS_PER_MINUTE: u32 = 120;

/// `RobineWake.MCP.RateLimiter`: a fixed one-minute window per peer.
#[derive(Default)]
pub struct RateLimiter {
    peers: Mutex<HashMap<IpAddr, (u32, Instant)>>,
}

impl RateLimiter {
    pub fn allow(&self, peer: IpAddr) -> bool {
        let now = Instant::now();
        let window = Duration::from_secs(60);
        let mut peers = self.peers.lock().unwrap();
        peers.retain(|_, (_, started)| now.duration_since(*started) < window);
        let entry = peers.entry(peer).or_insert((0, now));
        let allowed = entry.0 < MAX_REQUESTS_PER_MINUTE;
        if allowed {
            entry.0 += 1;
        }
        allowed
    }
}

/// What the transport answers.
pub enum Reply {
    /// A notification: the status and an empty body.
    Accepted(u16),
    Response(u16, Value),
}

fn success_response(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: &Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut error = json!({ "code": code, "message": message });
    if let Some(data) = data {
        error["data"] = data;
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": error })
}

fn validate_protocol(version: Option<&str>) -> Result<(), (i64, &'static str, Value)> {
    match version {
        None => Ok(()),
        Some(version) if SUPPORTED_VERSIONS.contains(&version) => Ok(()),
        Some(version) => Err((
            -32_602,
            "Unsupported protocol version",
            json!({ "supported": SUPPORTED_VERSIONS, "requested": version }),
        )),
    }
}

/// `RobineWake.MCP.handle/2`.
pub fn handle(host: &Host, message: &Value, protocol_header: Option<&str>) -> Reply {
    let request_id = message.get("id").cloned().unwrap_or(Value::Null);
    let method = message.get("method").and_then(Value::as_str);
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || method.is_none() {
        let id = if message.is_object() { request_id } else { Value::Null };
        return Reply::Response(400, error_response(&id, -32_600, "Invalid Request", None));
    }
    match message.get("id") {
        Some(id) if id.is_string() || id.is_i64() || id.is_u64() => handle_request(host, message, id, protocol_header),
        Some(_) => Reply::Response(400, error_response(&Value::Null, -32_600, "Invalid Request", None)),
        None => match validate_protocol(protocol_header) {
            Ok(()) => Reply::Accepted(202),
            Err((code, text, data)) => Reply::Response(400, error_response(&Value::Null, code, text, Some(data))),
        },
    }
}

fn handle_request(host: &Host, message: &Value, id: &Value, protocol_header: Option<&str>) -> Reply {
    if message["method"] == "initialize" {
        let Some(requested) = message.pointer("/params/protocolVersion").and_then(Value::as_str) else {
            return Reply::Response(200, error_response(id, -32_602, "Invalid initialize parameters", None));
        };
        let negotiated = if SUPPORTED_VERSIONS.contains(&requested) { requested } else { PROTOCOL_VERSION };
        let result = json!({
            "protocolVersion": negotiated,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "robine-wake", "title": "Robine Wake", "version": SERVER_VERSION },
            "instructions": "Control the local Robine Wake alarm clock. Read current state before writes and preserve alarm revisions when updating or deleting.",
        });
        return Reply::Response(200, success_response(id, result));
    }
    if let Err((code, text, data)) = validate_protocol(protocol_header) {
        return Reply::Response(400, error_response(id, code, text, Some(data)));
    }
    match dispatch(host, message) {
        Ok(result) => Reply::Response(200, success_response(id, result)),
        Err((code, text)) => Reply::Response(200, error_response(id, code, &text, None)),
    }
}

fn dispatch(host: &Host, message: &Value) -> Result<Value, (i64, String)> {
    match message["method"].as_str() {
        Some("ping") => Ok(json!({})),
        Some("tools/list") => Ok(json!({ "tools": tools() })),
        Some("tools/call") => {
            let Some(name) = message.pointer("/params/name").and_then(Value::as_str) else {
                return Err((-32_602, "Invalid tool call parameters".into()));
            };
            let arguments = message.pointer("/params/arguments").cloned().unwrap_or_else(|| json!({}));
            let tools = tools();
            let Some(definition) = tools.iter().find(|tool| tool["name"] == name) else {
                return Err((-32_602, format!("Unknown tool: {name}")));
            };
            validate_arguments(&arguments, &definition["inputSchema"])
                .map_err(|details| (-32_602, format!("Invalid tool arguments: {details}")))?;
            Ok(call_tool(host, name, &arguments))
        }
        _ => Err((-32_601, "Method not found".into())),
    }
}

fn tool_success(data: Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": serde_json::to_string_pretty(&data).unwrap() }],
        "structuredContent": data,
    })
}

/// `tool_error/1`: an operation error, `{code, details}` as v1 reports it.
fn tool_error(code: &str, details: Value) -> Value {
    let mut result = tool_success(json!({ "error": { "code": code, "details": details } }));
    result["isError"] = json!(true);
    result
}

/// A device error as `tool_error/1` sees the v1 reason: a validation map
/// is `validation_failed` with the fields, an atom is its own code.
fn device_error(error: Value) -> Value {
    let code = error["code"].as_str().unwrap_or("internal_error");
    match code {
        "validation_failed" => tool_error(code, error["details"].clone()),
        _ => tool_error(code, json!(code)),
    }
}

fn call_tool(host: &Host, name: &str, arguments: &Value) -> Value {
    let id = arguments.get("id").cloned();
    let result = match name {
        "get_state" => {
            let (alarms, recent_sessions, active_session) = host.with_device(|device, _| {
                (
                    crate::http::alarms_json(device),
                    device.recent_sessions(20),
                    device.active_session(),
                )
            });
            return tool_success(json!({
                "health": host.health(),
                "alarms": alarms,
                "recent_sessions": recent_sessions,
                "active_session": active_session,
            }));
        }
        "list_alarms" => {
            return tool_success(json!({ "alarms": host.with_device(|device, _| crate::http::alarms_json(device)) }))
        }
        "list_sounds" => return tool_success(json!({ "sounds": host.sounds().list() })),
        "preview_alarm" => {
            return match crate::http::preview(arguments) {
                Ok(alarm) => tool_success(json!({ "alarm": alarm })),
                Err(error) => device_error(error),
            }
        }
        "create_alarm" => host.call("alarm.create", arguments.clone()).map(|alarm| json!({ "alarm": strip(alarm) })),
        "update_alarm" => {
            let mut attrs = arguments.as_object().cloned().unwrap_or_default();
            attrs.remove("id");
            host.call("alarm.update", json!({ "alarm_id": id, "alarm": attrs }))
                .map(|alarm| json!({ "alarm": strip(alarm) }))
        }
        "delete_alarm" => host
            .call("alarm.delete", json!({ "alarm_id": id, "revision": arguments["revision"] }))
            .map(|_| json!({ "deleted": true, "id": id })),
        "trigger_alarm" => host
            .call("alarm.trigger", json!({ "alarm_id": id }))
            .map(|_| json!({ "state": "starting", "alarm_id": id })),
        "snooze_session" => host.call("session.snooze", json!({})).map(|session| json!({ "session": session })),
        "dismiss_session" => host.call("session.dismiss", json!({})).map(|session| json!({ "session": session })),
        _ => return tool_error("unknown_tool", json!("unknown_tool")),
    };
    match result {
        Ok(data) => tool_success(data),
        Err(error) => device_error(error),
    }
}

/// `alarm_json/1` and `alarm_dto/1` are the same map.
fn strip(alarm: Value) -> Value {
    alarm
}

// ----- Argument validation (`validate_arguments/2`) ----------------------

fn type_name(value: &Value, wanted: &str) -> bool {
    match wanted {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => false,
    }
}

fn validate_arguments(arguments: &Value, schema: &Value) -> Result<(), String> {
    let Some(arguments) = arguments.as_object() else {
        return Err("arguments must be an object".into());
    };
    let empty = Map::new();
    let properties = schema["properties"].as_object().unwrap_or(&empty);
    let missing: Vec<&str> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|key| !arguments.contains_key(*key))
        .collect();
    if !missing.is_empty() {
        return Err(format!("missing required properties: {}", missing.join(", ")));
    }
    let unknown: Vec<&str> = arguments
        .keys()
        .map(String::as_str)
        .filter(|key| !properties.contains_key(*key))
        .collect();
    if schema["additionalProperties"] == false && !unknown.is_empty() {
        return Err(format!("unknown properties: {}", unknown.join(", ")));
    }
    for (key, value) in arguments {
        if let Some(property) = properties.get(key) {
            validate_property(key, value, property)?;
        }
    }
    Ok(())
}

fn validate_property(key: &str, value: &Value, schema: &Value) -> Result<(), String> {
    match &schema["type"] {
        Value::Array(types) => {
            if !types.iter().filter_map(Value::as_str).any(|wanted| type_name(value, wanted)) {
                return Err(format!("{key} has an invalid type"));
            }
        }
        Value::String(wanted) => {
            if !type_name(value, wanted) {
                return Err(format!("{key} must be {wanted}"));
            }
        }
        _ => {}
    }
    if let Some(choices) = schema["enum"].as_array() {
        if !choices.contains(value) {
            return Err(format!("{key} is not an allowed value"));
        }
    }
    if let (Some(text), Some(maximum)) = (value.as_str(), schema["maxLength"].as_u64()) {
        if text.chars().count() as u64 > maximum {
            return Err(format!("{key} is too long"));
        }
    }
    if let (Some(number), Some(minimum)) = (value.as_f64(), schema["minimum"].as_f64()) {
        if number < minimum {
            return Err(format!("{key} is below its minimum"));
        }
    }
    if let (Some(number), Some(maximum)) = (value.as_f64(), schema["maximum"].as_f64()) {
        if number > maximum {
            return Err(format!("{key} is above its maximum"));
        }
    }
    if schema["uniqueItems"] == true {
        if let Some(items) = value.as_array() {
            let mut seen = Vec::new();
            for item in items {
                if seen.contains(&item) {
                    return Err(format!("{key} must contain unique values"));
                }
                seen.push(item);
            }
        }
    }
    if let (Some(items), true) = (value.as_array(), schema["items"].is_object()) {
        for item in items {
            validate_property(key, item, &schema["items"])?;
        }
    } else if schema["type"] == "object" && value.is_object() {
        validate_arguments(value, schema).map_err(|details| format!("{key}.{details}"))?;
    }
    Ok(())
}

// ----- Tools (`tools/0`) ---------------------------------------------------

fn tool(name: &str, title: &str, description: &str, properties: Value, annotations: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        },
        "annotations": annotations,
    })
}

fn write_annotations(destructive: bool) -> Value {
    json!({
        "readOnlyHint": false,
        "destructiveHint": destructive,
        "idempotentHint": false,
        "openWorldHint": false,
    })
}

pub fn tools() -> Vec<Value> {
    let alarm_properties = json!({
        "label": { "type": "string", "maxLength": 80 },
        "enabled": { "type": "boolean" },
        "local_time": { "type": "string", "description": "Local time as HH:MM" },
        "days_of_week": {
            "type": "array",
            "items": { "type": "integer", "minimum": 1, "maximum": 7 },
            "uniqueItems": true,
        },
        "one_shot_date": { "type": ["string", "null"], "description": "Optional ISO 8601 date (YYYY-MM-DD)" },
        "timezone": { "type": "string", "description": "IANA time zone" },
        "sound_id": { "type": "string" },
        "strong_sound_id": { "type": "string" },
        "prewake_seconds": { "type": "integer", "minimum": 0, "maximum": 3600 },
        "volume_profile": {
            "type": "object",
            "properties": {
                "start": { "type": "integer", "minimum": 0 },
                "ceiling": { "type": "integer", "minimum": 0 },
                "strong": { "type": "integer", "minimum": 0, "description": "Strong-phase volume; defaults to the ceiling" },
                "ramp_seconds": { "type": "integer", "minimum": 0, "maximum": 3600 },
            },
            "additionalProperties": false,
        },
        "light_profile": {
            "type": "object",
            "properties": {
                "enabled": { "type": "boolean" },
                "target_id": { "type": ["string", "null"] },
                "target_name": { "type": ["string", "null"] },
                "start_brightness": { "type": "integer", "minimum": 1, "maximum": 100 },
                "end_brightness": { "type": "integer", "minimum": 1, "maximum": 100 },
                "ramp_seconds": { "type": "integer", "minimum": 0, "maximum": 3600 },
                "end_behavior": { "type": "string", "enum": ["restore", "off", "leave"] },
            },
            "additionalProperties": false,
        },
        "dismiss_policy": { "type": "string", "enum": ["manual", "bed_exit", "either"] },
        "snooze": {
            "type": "object",
            "properties": {
                "enabled": { "type": "boolean" },
                "duration_seconds": { "type": "integer", "minimum": 60, "maximum": 1800 },
                "maximum": { "type": "integer", "minimum": 0, "maximum": 10 },
            },
            "additionalProperties": false,
        },
    });
    let read_only = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false,
    });
    let mut update_properties = alarm_properties.clone();
    update_properties["id"] = json!({ "type": "string" });
    update_properties["revision"] = json!({ "type": "integer", "minimum": 1 });
    vec![
        tool("get_state", "Get Device State", "Read device health, alarms, recent sessions, and the active wake session.", json!({}), read_only.clone(), &[]),
        tool("list_alarms", "List Alarms", "List configured alarms and their next five occurrences.", json!({}), read_only.clone(), &[]),
        tool("list_sounds", "List Sounds", "List validated sounds available on this device.", json!({}), read_only.clone(), &[]),
        tool("preview_alarm", "Preview Alarm", "Validate an alarm without saving it and return its next five occurrences.", alarm_properties.clone(), read_only, &["local_time"]),
        tool("create_alarm", "Create Alarm", "Create and persist an alarm. Use list_sounds first to select valid sound IDs.", alarm_properties, write_annotations(false), &["local_time"]),
        tool("update_alarm", "Update Alarm", "Update an alarm using its current revision for conflict protection.", update_properties, write_annotations(false), &["id", "revision"]),
        tool(
            "delete_alarm",
            "Delete Alarm",
            "Permanently delete an alarm using its current revision.",
            json!({ "id": { "type": "string" }, "revision": { "type": "integer", "minimum": 1 } }),
            write_annotations(true),
            &["id", "revision"],
        ),
        tool("trigger_alarm", "Trigger Alarm", "Start a configured alarm immediately.", json!({ "id": { "type": "string" } }), write_annotations(false), &["id"]),
        tool("snooze_session", "Snooze Session", "Snooze the active wake session.", json!({}), write_annotations(false), &[]),
        tool("dismiss_session", "Dismiss Session", "Stop and dismiss the active wake session.", json!({}), write_annotations(false), &[]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_validated_like_v1() {
        let tools = tools();
        let create = &tools.iter().find(|tool| tool["name"] == "create_alarm").unwrap()["inputSchema"];
        assert_eq!(
            validate_arguments(&json!({}), create),
            Err("missing required properties: local_time".into())
        );
        assert_eq!(
            validate_arguments(&json!({"local_time": "07:00", "color": 1}), create),
            Err("unknown properties: color".into())
        );
        assert_eq!(
            validate_arguments(&json!({"local_time": "07:00", "days_of_week": [1, 1]}), create),
            Err("days_of_week must contain unique values".into())
        );
        assert_eq!(
            validate_arguments(&json!({"local_time": "07:00", "days_of_week": [8]}), create),
            Err("days_of_week is above its maximum".into())
        );
        assert_eq!(
            validate_arguments(&json!({"local_time": "07:00", "snooze": {"maximum": 11}}), create),
            Err("snooze.maximum is above its maximum".into())
        );
        assert!(validate_arguments(&json!({"local_time": "07:00", "one_shot_date": null}), create).is_ok());
    }

    #[test]
    fn the_rate_limit_is_per_peer_and_per_minute() {
        let limiter = RateLimiter::default();
        let peer: IpAddr = "192.168.1.10".parse().unwrap();
        for _ in 0..MAX_REQUESTS_PER_MINUTE {
            assert!(limiter.allow(peer));
        }
        assert!(!limiter.allow(peer));
        assert!(limiter.allow("192.168.1.11".parse().unwrap()));
    }
}
