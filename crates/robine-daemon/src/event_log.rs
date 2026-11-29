//! `RobineWake.EventLog`: bounded, structured, privacy-filtered operational
//! events. Critical events survive a reboot in their own file.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Map, Value};

/// `telemetry_event_limit`.
pub const EVENT_LIMIT: usize = 500;
/// `telemetry_retention_days`.
pub const RETENTION_DAYS: i64 = 7;
const CRITICAL_KEPT: usize = 100;
const FORBIDDEN_FRAGMENTS: [&str; 7] = ["password", "secret", "token", "pixel", "ssid", "frame", "image"];

/// The attributes of `EventLog.emit/2`.
#[derive(Default)]
pub struct Attrs {
    pub source: Option<&'static str>,
    pub severity: Option<&'static str>,
    pub session_id: Option<String>,
    pub alarm_id: Option<String>,
    pub payload: Value,
}

struct State {
    /// Newest first.
    events: Vec<Value>,
    totals: BTreeMap<String, u64>,
}

pub struct EventLog {
    path: PathBuf,
    state: Mutex<State>,
}

/// `Id.generate/0`: a random UUID v4.
fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn redact(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| {
                    let key = key.to_lowercase();
                    !FORBIDDEN_FRAGMENTS.iter().any(|fragment| key.contains(fragment))
                })
                .map(|(key, nested)| (key.clone(), redact(nested)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        other => other.clone(),
    }
}

fn prune(events: &mut Vec<Value>, now: DateTime<Utc>) {
    let cutoff = now - Duration::days(RETENTION_DAYS);
    events.retain(|event| {
        event["occurred_at_utc"]
            .as_str()
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|at| at >= cutoff)
    });
}

impl EventLog {
    /// Loads the critical events of a previous boot (`init/1`).
    pub fn new(path: impl Into<PathBuf>, now: DateTime<Utc>) -> Self {
        let path = path.into();
        let mut events: Vec<Value> = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|data| data["critical_events"].as_array().cloned())
            .unwrap_or_default();
        prune(&mut events, now);
        Self { path, state: Mutex::new(State { events, totals: BTreeMap::new() }) }
    }

    pub fn emit(&self, code: &str, attrs: Attrs, now: DateTime<Utc>, monotonic_ms: u64) -> Value {
        let event = json!({
            "event_id": id(),
            "occurred_at_monotonic": monotonic_ms,
            "occurred_at_utc": now.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            "source": attrs.source.unwrap_or("domain"),
            "code": code,
            "session_id": attrs.session_id,
            "alarm_id": attrs.alarm_id,
            "severity": attrs.severity.unwrap_or("info"),
            "payload": if attrs.payload.is_null() { json!({}) } else { redact(&attrs.payload) },
        });
        let mut state = self.state.lock().unwrap();
        prune(&mut state.events, now);
        *state.totals.entry(code.to_string()).or_default() += 1;
        state.events.insert(0, event.clone());
        state.events.truncate(EVENT_LIMIT);
        if event["severity"] == "critical" {
            if let Err(error) = self.persist_critical(&state.events, now) {
                eprintln!("event log: cannot save {}: {error}", self.path.display());
            }
        }
        event
    }

    /// A `SessionEffect::PublishEvent` of the wake session, with the
    /// severities `wake_session.ex` gives them.
    pub fn session_event(&self, code: &str, data: &Value, now: DateTime<Utc>, monotonic_ms: u64) {
        let severity = match code {
            "audio_failed" => "critical",
            "gentle_wake_escalated" => "warning",
            "session_dismissed" if data["payload"]["reason"] == "timed_out" => "warning",
            _ => "info",
        };
        let text = |key: &str| data[key].as_str().map(String::from);
        self.emit(
            code,
            Attrs {
                source: Some("wake_session"),
                severity: Some(severity),
                session_id: text("session_id"),
                alarm_id: text("alarm_id"),
                payload: data["payload"].clone(),
            },
            now,
            monotonic_ms,
        );
    }

    pub fn recent(&self, limit: usize, now: DateTime<Utc>) -> Vec<Value> {
        let mut state = self.state.lock().unwrap();
        prune(&mut state.events, now);
        state.events.iter().take(limit).cloned().collect()
    }

    pub fn metrics(&self) -> Value {
        let state = self.state.lock().unwrap();
        let by_code: Map<String, Value> = state.totals.iter().map(|(code, n)| (code.clone(), json!(n))).collect();
        json!({ "events_recorded": state.totals.values().sum::<u64>(), "by_code": by_code })
    }

    pub fn clear(&self, now: DateTime<Utc>) -> std::io::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.events.clear();
        state.totals.clear();
        self.persist_critical(&state.events, now)
    }

    fn persist_critical(&self, events: &[Value], now: DateTime<Utc>) -> std::io::Result<()> {
        let critical: Vec<&Value> =
            events.iter().filter(|event| event["severity"] == "critical").take(CRITICAL_KEPT).collect();
        let data = json!({
            "schema_version": 1,
            "critical_events": critical,
            "updated_at": now.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        });
        crate::v1file::write_atomically(&self.path, &serde_json::to_vec_pretty(&data).unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_critical_events_across_a_restart_and_redacts_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("robine_wake_critical_events.json");
        let now = Utc::now();
        let log = EventLog::new(&path, now);
        log.emit("guide_light_failed", Attrs { severity: Some("warning"), ..Attrs::default() }, now, 1);
        log.session_event(
            "audio_failed",
            &json!({ "session_id": "s", "alarm_id": "a", "payload": { "reason": "no_card", "secret_hex": "00" } }),
            now,
            2,
        );
        let recent = log.recent(100, now);
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0]["code"], "audio_failed");
        assert_eq!(recent[0]["severity"], "critical");
        assert_eq!(recent[0]["source"], "wake_session");
        assert_eq!(recent[0]["payload"], json!({ "reason": "no_card" }));
        assert_eq!(log.metrics(), json!({ "events_recorded": 2, "by_code": { "audio_failed": 1, "guide_light_failed": 1 } }));

        let restarted = EventLog::new(&path, now);
        let kept = restarted.recent(100, now);
        assert_eq!(kept.len(), 1, "only critical events are persisted");
        assert_eq!(kept[0]["session_id"], "s");
        assert!(restarted.recent(100, now + Duration::days(8)).is_empty(), "7-day retention");
    }
}
