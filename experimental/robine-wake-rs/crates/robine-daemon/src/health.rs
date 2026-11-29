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
    pub audio: Value,
    pub ipv4: Vec<[u8; 4]>,
    pub night_radio: Value,
    pub storage_error: Option<String>,
    pub active_session: Value,
    pub guide_light: Option<Value>,
    pub metrics: Value,
    pub authentication: Value,
    /// `AirPlay.status/0` and `BluetoothAudio.status/0`, when running.
    pub airplay: Option<Value>,
    pub bluetooth_audio: Option<Value>,
}

/// `ClockQuality.status/0`.
fn clock(trusted: bool) -> Value {
    json!({
        "state": if trusted { "healthy" } else { "degraded" },
        "quality": if trusted { "trusted" } else { "untrusted" },
        "trusted": trusted,
        "source": if trusted { "ntp" } else { "boot" },
        "confirmed_at": null,
        "reason": if trusted { Value::Null } else { json!("confirmation_required") },
    })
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
fn network(ipv4: &[[u8; 4]], night_radio: &Value) -> Value {
    let addresses: Vec<String> = ipv4.iter().map(|[a, b, c, d]| format!("{a}.{b}.{c}.{d}")).collect();
    if addresses.is_empty() {
        if night_radio["state"] == "silenced" {
            return json!({ "state": "silenced", "reason": "night_radio", "ipv4_addresses": [] });
        }
        return json!({ "state": "degraded", "reason": "no_address", "ipv4_addresses": [] });
    }
    json!({ "state": "available", "ipv4_addresses": addresses })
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
fn updates() -> Value {
    let key = std::path::Path::new("/etc/robine-wake/fwup-key.pub").exists();
    let mut status = json!({
        "state": if key { "available" } else { "degraded" },
        "transport": "authenticated_ssh_fwup",
        "signature": "ed25519_required",
        "public_key_present": key,
        "critical_window_seconds": 900,
    });
    if !key {
        status["installable"] = json!(false);
        status["reason"] = json!("signing_key_unavailable");
    }
    status
}

pub fn snapshot(inputs: Inputs) -> Value {
    let clock = clock(inputs.clock_trusted);
    let audio = audio(&inputs.audio);
    let network = network(&inputs.ipv4, &inputs.night_radio);
    let storage_degraded = inputs.storage_error.is_some();

    // health_state/7: scheduler and settings errors are unhealthy; the
    // clock, network, audio (and a camera, absent here) only degrade.
    let degraded = inputs.authentication["state"] != "available"
        || !inputs.clock_trusted
        || !matches!(network["state"].as_str(), Some("available" | "healthy" | "silenced"))
        || audio["capabilities"]["state"] != "available";
    let state = if storage_degraded {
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
        "updates": updates(),
        "scheduler": {
            "state": if inputs.clock_trusted { "healthy" } else { "degraded" },
            "armed": inputs.clock_trusted,
        },
        "audio": audio,
        "airplay": inputs.airplay.unwrap_or_else(|| json!({ "state": "unavailable", "reason": "not_started" })),
        "bluetooth_audio": inputs
            .bluetooth_audio
            .unwrap_or_else(|| json!({ "state": "unavailable", "reason": "not_started" })),
        "camera": { "state": "disabled", "enabled": false },
        "guide_light": inputs.guide_light,
        "storage": { "state": if storage_degraded { "degraded" } else { "available" } },
        "active_session": inputs.active_session,
    })
}
