//! `Health.snapshot/0`: the aggregated local health, in the v1 shape.

use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, Utc};
use serde_json::{json, Value};

pub struct Inputs {
    pub version: &'static str,
    pub target: &'static str,
    pub uptime_ms: u64,
    pub clock_trusted: bool,
    pub clock: Value,
    /// `Scheduler.status().next` values.
    pub next_occurrences: Vec<String>,
    /// `Scheduler.status/0`.
    pub scheduler: Value,
    pub audio: Value,
    pub interfaces: Vec<(String, [u8; 4])>,
    pub night_radio: Value,
    pub storage_error: Option<String>,
    pub active_session: Value,
    pub guide_light: Option<Value>,
    /// The Matter dimmer (ACC-005), when this build drives one.
    pub matter_light: Option<Value>,
    pub metrics: Value,
    pub authentication: Value,
    /// `AirPlay.status/0` and `BluetoothAudio.status/0`, when running.
    pub airplay: Option<Value>,
    pub bluetooth_audio: Option<Value>,
}

/// `Audio.status/0`: the ALSA capabilities and the last error.
fn audio(output: &Value) -> Value {
    let available = output["state"] == "available";
    json!({
        "capabilities": {
            "state": if available { "available" } else { "unavailable" },
            "driver": "alsa",
            "device": output["device"],
            "card": output["card"],
        },
        "active_session": null,
        "last_error": output["last_error"],
    })
}

/// `Network.status/0` (system driver), annotated by the night radio.
/// `Network.status/0` over the system driver: an interface with a
/// non-loopback IPv4 address is connected; a link lost to the quiet window
/// is `silenced`, not degraded.
fn network(interfaces: &[(String, [u8; 4])], night_radio: &Value) -> Value {
    let mut names: Vec<&str> = interfaces.iter().map(|(name, _)| name.as_str()).collect();
    names.sort();
    names.dedup();
    let mut addresses: Vec<[u8; 4]> =
        interfaces.iter().map(|(_, address)| *address).filter(|address| address[..2] != [169, 254]).collect();
    addresses.sort();
    addresses.dedup();
    let addresses: Vec<String> = addresses.iter().map(|[a, b, c, d]| format!("{a}.{b}.{c}.{d}")).collect();
    if names.is_empty() {
        if night_radio["state"] == "silenced" {
            return json!({ "state": "silenced", "reason": "night_radio", "interfaces": [], "ipv4_addresses": [] });
        }
        return json!({ "state": "degraded", "reason": "network_unavailable", "interfaces": [], "ipv4_addresses": [] });
    }
    json!({ "state": "available", "interfaces": names, "ipv4_addresses": addresses })
}

struct FirmwareCache {
    at: Instant,
    value: Value,
}

static FIRMWARE: Mutex<Option<FirmwareCache>> = Mutex::new(None);

fn output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// `Firmware.status/0` from the A/B slots (`robine-fw`, the fwup
/// environment), refreshed every ten seconds.
fn firmware(version: &str, target: &str) -> Value {
    let mut cache = FIRMWARE.lock().unwrap();
    if let Some(cached) = cache.as_ref().filter(|cached| cached.at.elapsed() < Duration::from_secs(10)) {
        return cached.value.clone();
    }
    let value = match output("robine-fw", &["slot"]).filter(|slot| slot == "a" || slot == "b") {
        None => json!({
            "state": "available",
            "version": version,
            "target": "host",
            "validation": "not_applicable",
            "slots": { "active": "host", "next": "host" },
        }),
        Some(slot) => {
            let env = |key: String| output("fw_printenv", &["-n", &key]);
            let validated = env(format!("{slot}.robine_fw_validated")).as_deref() == Some("1");
            let validation = if validated { "validated" } else { "unvalidated" };
            json!({
                "state": if validated { "available" } else { "degraded" },
                "version": version,
                "target": target,
                "build_id": env(format!("{slot}.robine_fw_uuid")),
                "validation": validation,
                "slots": { "active": slot, "next": slot },
            })
        }
    };
    *cache = Some(FirmwareCache { at: Instant::now(), value: value.clone() });
    value
}

/// `UpdatePolicy.status/0`.
pub const CRITICAL_WINDOW_SECONDS: i64 = 15 * 60;

/// `UpdatePolicy.precheck/0`: why a signed update may not be installed now.
fn update_refusal(inputs: &Inputs, key_present: bool) -> Option<&'static str> {
    let now = Utc::now();
    if inputs.target == "host" {
        Some("host_target")
    } else if !key_present {
        Some("signing_key_unavailable")
    } else if !inputs.clock_trusted {
        Some("clock_untrusted")
    } else if !inputs.active_session.is_null() {
        Some("wake_session_active")
    } else if inputs.next_occurrences.iter().any(|at| {
        chrono::DateTime::parse_from_rfc3339(at)
            .map_or(true, |at| (at.with_timezone(&Utc) - now).num_seconds() <= CRITICAL_WINDOW_SECONDS)
    }) {
        Some("alarm_critical_window")
    } else {
        None
    }
}

/// `UpdatePolicy.status/0`.
fn updates(inputs: &Inputs) -> Value {
    let key = std::path::Path::new("/etc/robine-wake/fwup-key.pub").is_file();
    let mut status = json!({
        "state": "available",
        "transport": "authenticated_ssh_fwup",
        "signature": "ed25519_required",
        "public_key_present": key,
        "critical_window_seconds": CRITICAL_WINDOW_SECONDS,
    });
    if let Some(reason) = update_refusal(inputs, key) {
        status["state"] = json!(if reason == "host_target" { "available" } else { "degraded" });
        status["installable"] = json!(false);
        status["reason"] = json!(reason);
    }
    status
}

pub fn snapshot(inputs: Inputs) -> Value {
    let clock = inputs.clock.clone();
    let audio = audio(&inputs.audio);
    let network = network(&inputs.interfaces, &inputs.night_radio);
    let storage_degraded = inputs.storage_error.is_some();

    // health_state/7: scheduler and settings errors are unhealthy; the
    // clock, network, audio (and a camera, absent here) only degrade.
    let degraded = inputs.authentication["state"] != "available"
        || !inputs.clock_trusted
        || !matches!(network["state"].as_str(), Some("available" | "healthy" | "silenced"))
        || audio["capabilities"]["state"] != "available";
    let state = if storage_degraded || inputs.scheduler["state"] == "unhealthy" {
        "unhealthy"
    } else if degraded {
        "degraded"
    } else {
        "healthy"
    };

    json!({
        "state": state,
        "version": inputs.version,
        "target": inputs.target,
        "authentication": inputs.authentication,
        "now": Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true),
        "clock": clock,
        "uptime_ms": inputs.uptime_ms,
        "metrics": inputs.metrics,
        "firmware": firmware(inputs.version, inputs.target),
        "network": network,
        "night_radio": inputs.night_radio,
        "updates": updates(&inputs),
        "scheduler": inputs.scheduler,
        "audio": audio,
        "airplay": inputs.airplay.unwrap_or_else(|| json!({ "state": "unavailable", "reason": "not_started" })),
        "bluetooth_audio": inputs
            .bluetooth_audio
            .unwrap_or_else(|| json!({ "state": "unavailable", "reason": "not_started" })),
        "camera": { "state": "disabled", "enabled": false },
        "guide_light": inputs.guide_light,
        "matter_light": inputs.matter_light,
        "storage": { "state": if storage_degraded { "degraded" } else { "available" } },
        "active_session": inputs.active_session,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs() -> Inputs {
        Inputs {
            version: "0.1.0",
            target: "rpi3",
            uptime_ms: 0,
            clock_trusted: true,
            clock: json!({}),
            next_occurrences: Vec::new(),
            scheduler: json!({ "state": "healthy" }),
            audio: json!({}),
            interfaces: Vec::new(),
            night_radio: json!({}),
            storage_error: None,
            active_session: Value::Null,
            guide_light: None,
            matter_light: None,
            metrics: json!({}),
            authentication: json!({ "state": "available" }),
            airplay: None,
            bluetooth_audio: None,
        }
    }

    #[test]
    fn network_status_follows_the_system_driver() {
        let interfaces = vec![("wlan0".to_string(), [192, 168, 1, 154]), ("eth0".to_string(), [169, 254, 3, 1])];
        assert_eq!(
            network(&interfaces, &json!({})),
            json!({ "state": "available", "interfaces": ["eth0", "wlan0"], "ipv4_addresses": ["192.168.1.154"] })
        );
        assert_eq!(network(&[], &json!({}))["reason"], "network_unavailable");
        assert_eq!(network(&[], &json!({ "state": "silenced" }))["state"], "silenced");
    }

    #[test]
    fn the_update_policy_refuses_like_update_policy_ex() {
        assert_eq!(update_refusal(&inputs(), true), None);
        assert_eq!(update_refusal(&inputs(), false), Some("signing_key_unavailable"));
        assert_eq!(update_refusal(&Inputs { target: "host", ..inputs() }, true), Some("host_target"));
        assert_eq!(update_refusal(&Inputs { clock_trusted: false, ..inputs() }, true), Some("clock_untrusted"));
        assert_eq!(
            update_refusal(&Inputs { active_session: json!({ "id": "s" }), ..inputs() }, true),
            Some("wake_session_active")
        );
        let soon = (Utc::now() + chrono::Duration::minutes(10)).to_rfc3339();
        let later = (Utc::now() + chrono::Duration::minutes(20)).to_rfc3339();
        assert_eq!(update_refusal(&Inputs { next_occurrences: vec![later.clone()], ..inputs() }, true), None);
        assert_eq!(
            update_refusal(&Inputs { next_occurrences: vec![later, soon], ..inputs() }, true),
            Some("alarm_critical_window")
        );
        assert_eq!(
            update_refusal(&Inputs { next_occurrences: vec!["garbage".into()], ..inputs() }, true),
            Some("alarm_critical_window"),
            "an unreadable occurrence is treated as imminent"
        );
    }
}
