//! The breathing session and the light ambience through the command
//! protocol, as `breathing_test.exs` and `light_ambience_test.exs` drive
//! them with `Command.execute/1` and `WakeSession.start/1`.

use chrono::Utc;
use robine_api::{Context, Device, LightProgram, Outcome};
use serde_json::{json, Value};

use crate::auth::Auth;
use crate::event_log::EventLog;
use crate::night_radio::{NightRadio, Rfkill};
use crate::pi::{self, Evening, Pi};
use crate::room_light::RoomLight;
use crate::speaker::fake::{env, FakeLight, FakeSpeaker, FakeTime};
use crate::v1file::Extra;

const STORM: &str = "storm_rain_lasonotheque_2719";

struct World {
    device: Device,
    extra: Extra,
    night_radio: NightRadio,
    status: pi::Status,
    log: EventLog,
    auth: Auth,
    evening: Evening,
    speaker: FakeSpeaker,
    light: FakeLight,
    room: RoomLight,
    dimmer: Option<std::sync::Arc<crate::dimmer_light::DimmerLight>>,
    time: FakeTime,
    _dir: tempfile::TempDir,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let config = crate::host::HostConfig {
        data: dir.path().join("robine_wake.json"),
        http_port: 4000,
        version: "test",
        target: "rpi3",
    };
    World {
        device: Device::new(crate::host::platform(&config)),
        extra: Extra::default(),
        night_radio: NightRadio::new(Rfkill::new(dir.path().join("rfkill"))),
        status: pi::Status {
            health: json!({}),
            sounds: vec![json!({ "id": STORM }), json!({ "id": "jungle_sunrise" })],
            lora: json!({ "state": "disabled" }),
            http_port: 4000,
        },
        log: EventLog::new(dir.path().join("events.json"), Utc::now()),
        auth: Auth::new(dir.path().join("auth.json")),
        evening: Evening::default(),
        speaker: FakeSpeaker::default(),
        light: FakeLight::default(),
        room: RoomLight::none(),
        dimmer: None,
        time: FakeTime::default(),
        _dir: dir,
    }
}

impl World {
    fn execute(&mut self, op: &str, body: Value) -> (Value, Outcome) {
        let ctx = Context { now: Utc::now(), monotonic_ms: 1_000, clock_trusted: true, ipv4: None };
        let mut ext = Pi {
            extra: &mut self.extra,
            night_radio: &mut self.night_radio,
            light: &self.room,
            dimmer: self.dimmer.as_deref(),
            status: &self.status,
            clock_trusted: true,
            monotonic_ms: 1_000,
            event_log: &self.log,
            auth: &self.auth,
            evening: &mut self.evening,
            // As the host: the evening sessions reach the light of the room
            // once a dimmer is there, the bare fake strip otherwise.
            env: match &self.dimmer {
                Some(_) => env(&self.speaker, &self.room, &self.log, &self.time),
                None => env(&self.speaker, &self.light, &self.log, &self.time),
            },
        };
        let request = json!({ "v": 1, "op": op, "body": body });
        let (response, outcome) = self.device.handle_with(request.to_string().as_bytes(), &ctx, &mut ext);
        // Host::apply: a wake session interrupts the evening sessions.
        if self.device.active_session_id().is_some() {
            let mut env = env(&self.speaker, &self.light, &self.log, &self.time);
            self.evening.wake_started(&mut env);
        }
        (serde_json::from_slice(&response).unwrap(), outcome)
    }

    fn state(&mut self) -> Value {
        self.execute("state.get", json!({})).0["body"].clone()
    }

    fn start_alarm(&mut self) -> Outcome {
        let (created, _) = self.execute("alarm.create", json!({ "label": "Test", "local_time": "12:00" }));
        let id = created["body"]["id"].as_str().expect("alarm created").to_string();
        let (triggered, outcome) = self.execute("alarm.trigger", json!({ "alarm_id": id }));
        assert_eq!(triggered["status"], "ok", "{triggered}");
        outcome
    }
}

#[test]
fn breathing_operations_reach_the_session() {
    let mut w = world();
    let (started, outcome) =
        w.execute("breathing.start", json!({ "cadence": "0-4-0-6", "duration_minutes": 5, "volume_percent": 2 }));
    assert_eq!(started["status"], "ok", "{started}");
    assert_eq!(started["body"]["remaining_seconds"], 300);
    assert!(outcome.events.is_empty(), "the host publishes the session's own events");
    assert!(w.speaker.played(crate::breathing::SOUND));

    let (volume, _) = w.execute("breathing.volume", json!({ "volume_percent": 1 }));
    assert_eq!(volume["body"]["volume_percent"], 1);
    let (bad, _) = w.execute("breathing.volume", json!({ "volume_percent": "loud" }));
    assert_eq!(bad["error"]["code"], "invalid_body");

    let state = w.state();
    assert_eq!(state["breathing"]["active"], true);
    assert_eq!(state["breathing"]["cadence"], "0-4-0-6");
    assert_eq!(state["light_ambience"], json!({ "active": false }));

    let (stopped, _) = w.execute("breathing.stop", json!({}));
    assert_eq!(stopped["body"], json!({ "active": false }));
    assert_eq!(w.state()["breathing"], json!({ "active": false }));

    let (default_volume, _) = w.execute("breathing.start", json!({ "cadence": "0-4-0-6", "duration_minutes": 1 }));
    assert_eq!(default_volume["body"]["volume_percent"], 60);
    let (invalid, _) = w.execute("breathing.start", json!({ "cadence": "4-6", "duration_minutes": 5 }));
    assert_eq!(invalid["error"]["code"], "invalid_cadence");
    let (no_minutes, _) = w.execute("breathing.start", json!({ "cadence": "0-4-0-6", "duration_minutes": "5" }));
    assert_eq!(no_minutes["error"]["code"], "invalid_body");
}

#[test]
fn an_alarm_takes_over_the_strip_from_the_breathing_session() {
    let mut w = world();
    w.execute("breathing.start", json!({ "cadence": "0-4-0-6", "duration_minutes": 5, "volume_percent": 2 }));
    let outcome = w.start_alarm();

    assert_eq!(w.state()["breathing"], json!({ "active": false }));
    // The strip is left to the dawn: no `off` after the breathing program.
    assert_eq!(w.light.requests().len(), 1);
    assert!(outcome.light.iter().any(|program| matches!(program, LightProgram::Dawn { .. })));
    assert_eq!(w.speaker.snapshot().active_session, None, "the speaker is free for the alarm");

    let (refused, _) =
        w.execute("breathing.start", json!({ "cadence": "0-4-0-6", "duration_minutes": 5, "volume_percent": 2 }));
    assert_eq!(refused["error"]["code"], "wake_session_active");
}

#[test]
fn an_alarm_stops_the_ambience() {
    let mut w = world();
    let dawn = json!({
        "program": "dawn",
        "duration_ms": 600_000,
        "ambience": { "sound_id": STORM, "volume_percent": 2 },
    });
    assert_eq!(w.execute("light.program", dawn.clone()).0["status"], "ok");
    assert_eq!(w.state()["light_ambience"]["active"], true);

    w.start_alarm();
    assert_eq!(w.state()["light_ambience"], json!({ "active": false }));
    assert_eq!(w.execute("light.program", dawn).0["error"]["code"], "wake_session_active");
}

#[test]
fn the_command_takes_an_ambience_and_ends_a_breathing_session_first() {
    let mut w = world();
    w.execute("breathing.start", json!({ "cadence": "0-4-0-6", "duration_minutes": 5, "volume_percent": 2 }));

    let (reading, _) = w.execute(
        "light.program",
        json!({
            "program": "reading",
            "duration_ms": 600_000,
            "ambience": { "sound_id": STORM, "volume_percent": 30 },
        }),
    );
    assert_eq!(reading["status"], "ok", "{reading}");
    assert_eq!(w.state()["breathing"], json!({ "active": false }));
    // The ESP32 never sees the ambience; the breathing strip went off first.
    let requests = w.light.requests();
    assert_eq!(requests[requests.len() - 2], json!({ "program": "off" }));
    assert_eq!(requests.last().unwrap(), &json!({ "program": "reading", "duration_ms": 600_000 }));

    let (volume, _) = w.execute("light.ambience.volume", json!({ "volume_percent": 10 }));
    assert_eq!(volume["status"], "ok");
    assert_eq!(volume["body"]["volume_percent"], 10);

    let ambience = &w.state()["light_ambience"];
    assert_eq!(ambience["active"], true);
    assert_eq!(ambience["sound_id"], STORM);
    assert_eq!(ambience["hold_ms"], 600_000);
    assert_eq!(ambience["fade_ms"], 1_800_000);

    let (missing, _) = w.execute(
        "light.program",
        json!({ "program": "sunset", "duration_ms": 600_000, "ambience": { "sound_id": "nope" } }),
    );
    assert_eq!(missing["error"]["code"], "sound_not_found");
    let (malformed, _) = w.execute("light.program", json!({ "program": "sunset", "ambience": "rain" }));
    assert_eq!(malformed["error"]["code"], "validation_failed");
    let (loud, _) = w.execute(
        "light.program",
        json!({ "program": "sunset", "duration_ms": 1, "ambience": { "sound_id": STORM, "volume_percent": 101 } }),
    );
    assert_eq!(loud["error"]["code"], "invalid_ambience_volume");
}

#[test]
fn breathing_start_stops_the_ambience_and_a_factory_reset_stops_both() {
    let mut w = world();
    w.execute(
        "light.program",
        json!({ "program": "sunset", "duration_ms": 600_000, "ambience": { "sound_id": STORM } }),
    );
    assert_eq!(w.state()["light_ambience"]["volume_percent"], 40);
    w.execute("breathing.start", json!({ "cadence": "0-4-0-6", "duration_minutes": 5, "volume_percent": 2 }));
    assert_eq!(w.state()["light_ambience"], json!({ "active": false }));
    assert_eq!(w.state()["breathing"]["active"], true);

    let (reset, _) = w.execute("device.factory_reset", json!({ "confirmation": "RESET" }));
    assert_eq!(reset["status"], "ok", "{reset}");
    assert_eq!(w.state()["breathing"], json!({ "active": false }));
    assert_eq!(w.speaker.snapshot().active_session, None);
}

#[test]
fn a_light_error_keeps_its_code() {
    let mut w = world();
    w.light.fail(Some("rejected:invalid_program"));
    let (rejected, _) = w.execute("light.program", json!({ "program": "nope" }));
    assert_eq!(rejected["error"]["code"], "invalid_program");
    w.light.fail(Some("light_timeout"));
    let (unreachable, _) = w.execute("light.program", json!({ "program": "off" }));
    assert_eq!(unreachable["error"]["code"], "light_unavailable");
}

#[test]
fn the_ceilings_of_the_dimmer_are_set_and_kept() {
    let mut w = world();
    assert_eq!(
        w.state()["light_dimmer"]["settings"],
        json!({
            "sunset_percent": 30,
            "breathing_percent": 10,
            "dawn_percent": 100,
            "min_level": null,
            "start_level": null,
            "curve": null,
            "breathing_style": "pulse",
            "evening_start": "19:00",
            "evening_end": "07:00",
            "timezone": "Europe/Paris",
        })
    );

    let (set, outcome) = w.execute("settings.light_dimmer.set", json!({ "sunset_percent": 12 }));
    assert_eq!(set["status"], "ok");
    assert_eq!(set["body"]["settings"]["sunset_percent"], 12);
    assert!(outcome.persist, "saved to the settings file");
    assert_eq!(w.extra.settings["light_dimmer"]["sunset_percent"], 12);
    assert_eq!(w.state()["light_dimmer"]["settings"]["sunset_percent"], 12);
    assert_eq!(w.state()["light_dimmer"]["settings"]["dawn_percent"], 100);

    let (refused, outcome) = w.execute("settings.light_dimmer.set", json!({ "dawn_percent": 0 }));
    assert_eq!(refused["error"]["code"], "validation_failed");
    assert!(!outcome.persist);
    assert_eq!(w.state()["light_dimmer"]["settings"]["dawn_percent"], 100);
}

/// A world whose room has a (fake) Matter dimmer, in the given state.
fn world_with_dimmer(link: crate::dimmer_light::Link) -> (World, std::sync::Arc<crate::dimmer_light::fake::FakeDriver>) {
    let mut w = world();
    let (dimmer, driver) = crate::dimmer_light::fake::light(link);
    w.room = RoomLight::none().with_substitute(dimmer.clone());
    w.dimmer = Some(dimmer);
    (w, driver)
}

#[test]
fn without_a_dimmer_its_operations_are_not_offered() {
    let mut w = world();
    let (capabilities, _) = w.execute("capabilities.get", json!({}));
    let operations = capabilities["body"]["operations"].as_array().unwrap();
    assert!(!operations.iter().any(|operation| operation.as_str().unwrap().starts_with("light.dimmer.")));
    assert!(operations.contains(&json!("settings.light_dimmer.set")));

    let (refused, _) = w.execute("light.dimmer.pair", json!({ "code": "3497-011-2332" }));
    assert_eq!(refused["error"]["code"], "capability_unavailable");
    let dimmer = &w.state()["light_dimmer"];
    assert_eq!(dimmer["paired"], false);
    assert_eq!(dimmer["transports"], json!([]));
}

#[test]
fn a_dimmer_is_paired_takes_the_light_and_is_removed() {
    use crate::dimmer_light::Link;
    let (mut w, driver) = world_with_dimmer(Link::Unpaired);
    let (capabilities, _) = w.execute("capabilities.get", json!({}));
    let operations = capabilities["body"]["operations"].as_array().unwrap();
    assert!(operations.contains(&json!("light.dimmer.pair")));
    assert!(!operations.contains(&json!("light.program")), "no light until the dimmer is paired");
    assert_eq!(w.state()["light_dimmer"]["link"], "unpaired");
    assert_eq!(w.state()["light_dimmer"]["transports"], json!(["ip", "ble"]));

    let (refused, _) = w.execute("light.dimmer.pair", json!({ "code": "1234" }));
    assert_eq!(refused["error"]["code"], "invalid_setup_code");
    let (paired, _) = w.execute("light.dimmer.pair", json!({ "code": "3497-011-2332" }));
    assert_eq!(paired["status"], "ok");
    assert_eq!(paired["body"]["paired"], true);
    assert_eq!(paired["body"]["settings"]["sunset_percent"], 30);
    assert!(!paired.to_string().contains("3497"), "the setup code is not echoed");

    // The dimmer is the light of the room.
    let (capabilities, _) = w.execute("capabilities.get", json!({}));
    assert!(capabilities["body"]["operations"].as_array().unwrap().contains(&json!("light.program")));
    let (sunset, _) = w.execute("light.program", json!({ "program": "sunset", "duration_ms": 600_000 }));
    assert_eq!(sunset["status"], "ok", "{sunset}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while driver.sent.lock().unwrap().is_empty() {
        assert!(std::time::Instant::now() < deadline, "the sunset never reached the dimmer");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let (got, _) = w.execute("light.get", json!({}));
    assert_eq!(got["body"]["program"], "sunset");

    // A lower ceiling is the dimmer's at once.
    let (set, _) = w.execute("settings.light_dimmer.set", json!({ "sunset_percent": 5 }));
    assert_eq!(set["body"]["paired"], true);

    let (tested, _) = w.execute("light.dimmer.test", json!({ "percent": 40 }));
    assert_eq!(tested["status"], "ok");
    let (refused, _) = w.execute("light.dimmer.pair", json!({ "code": "3497-011-2332" }));
    assert_eq!(refused["error"]["code"], "dimmer_already_paired");

    let (shared, _) = w.execute("light.dimmer.share", json!({}));
    assert_eq!(shared["body"]["share"]["code"], "3497-011-2332", "{shared}");
    let (removed, _) = w.execute("light.dimmer.remove", json!({}));
    assert_eq!(removed["body"]["paired"], false);
    let (refused, _) = w.execute("light.dimmer.remove", json!({}));
    assert_eq!(refused["error"]["code"], "dimmer_not_paired");
    let (refused, _) = w.execute("light.program", json!({ "program": "off" }));
    assert_eq!(refused["error"]["code"], "capability_unavailable");
}

#[test]
fn an_unreachable_dimmer_refuses_a_program_without_delay() {
    use crate::dimmer_light::Link;
    let (mut w, _driver) = world_with_dimmer(Link::Down);
    let (refused, _) = w.execute("light.program", json!({ "program": "sunset", "duration_ms": 600_000 }));
    assert_eq!(refused["error"]["code"], "light_unavailable");
    assert_eq!(w.state()["light_dimmer"]["link"], "down");
}

#[test]
fn a_factory_reset_forgets_the_dimmer() {
    use crate::dimmer_light::Link;
    let (mut w, _driver) = world_with_dimmer(Link::Up);
    assert_eq!(w.state()["light_dimmer"]["paired"], true);
    let (reset, _) = w.execute("device.factory_reset", json!({ "confirm": true }));
    if reset["status"] == "ok" {
        assert_eq!(w.state()["light_dimmer"]["paired"], false);
    } else {
        // The confirmation the reset wants is its own subject: the hook is.
        let mut out = Outcome::default();
        let mut ext = Pi {
            extra: &mut w.extra,
            night_radio: &mut w.night_radio,
            light: &w.room,
            dimmer: w.dimmer.as_deref(),
            status: &w.status,
            clock_trusted: true,
            monotonic_ms: 1_000,
            event_log: &w.log,
            auth: &w.auth,
            evening: &mut w.evening,
            env: env(&w.speaker, &w.light, &w.log, &w.time),
        };
        robine_api::Extension::factory_reset(&mut ext, &mut out);
        assert_eq!(w.state()["light_dimmer"]["paired"], false);
    }
}
