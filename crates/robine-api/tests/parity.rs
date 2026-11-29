//! Ports of the Elixir tests of `Settings`, `Scheduler`, `SessionRecovery`,
//! `RemoteButton`, `Nap` and the command boundary
//! (`test/robine_wake/*_test.exs`, `bluetooth/server_test.exs`,
//! `robine_wake_web/router_test.exs`), through the command boundary.

use chrono::{DateTime, Duration, TimeZone, Utc};
use robine_api::{sounds, Context, Device, Limits, Platform, RemoteButtonTransport, SESSION_CHANGED};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};

fn platform(remote_dismiss_enabled: bool) -> Platform {
    Platform {
        target: "rpi3",
        firmware_version: "test",
        http_port: 4000,
        sounds: sounds::BUNDLED,
        remote_dismiss_enabled,
        audio_available: true,
        light: None,
        light_pixels: 0,
        remote_button_transport: RemoteButtonTransport::Lora { frequency_hz: 868_100_000 },
        limits: Limits::PI,
    }
}

fn esp32() -> Platform {
    Platform {
        target: "esp32",
        remote_button_transport: RemoteButtonTransport::Wifi,
        limits: Limits::ESP32,
        ..platform(false)
    }
}

/// `DomainCase`: Thursday 15 January 2026, 06:00 UTC (07:00 in Paris).
fn start() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 15, 6, 0, 0).unwrap()
}

fn ctx(now: DateTime<Utc>) -> Context {
    Context {
        now,
        monotonic_ms: (now - start()).num_milliseconds().max(0) as u64 + 1_000_000,
        clock_trusted: true,
        ipv4: None,
    }
}

fn untrusted(now: DateTime<Utc>) -> Context {
    Context { clock_trusted: false, ..ctx(now) }
}

fn command(device: &mut Device, now: DateTime<Utc>, op: &str, body: Value) -> Value {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let request = json!({ "v": 1, "id": format!("parity-{id}"), "op": op, "body": body });
    raw(device, &ctx(now), &request.to_string())
}

fn raw(device: &mut Device, ctx: &Context, request: &str) -> Value {
    let (response, _) = device.handle(request.as_bytes(), ctx);
    serde_json::from_slice(&response).unwrap()
}

fn ok(response: Value) -> Value {
    assert_eq!(response["status"], "ok", "unexpected response: {response}");
    response["body"].clone()
}

fn error_code(response: &Value) -> String {
    assert_eq!(response["status"], "error", "unexpected response: {response}");
    response["error"]["code"].as_str().unwrap().to_string()
}

fn create(device: &mut Device, now: DateTime<Utc>, alarm: Value) -> Value {
    ok(command(device, now, "alarm.create", alarm))
}

fn state(device: &mut Device, now: DateTime<Utc>) -> Value {
    ok(command(device, now, "state.get", json!({})))
}

fn daily(local_time: &str) -> Value {
    json!({ "local_time": local_time, "days_of_week": [1, 2, 3, 4, 5, 6, 7] })
}

// ----- scheduler_test.exs -----------------------------------------------------

#[test]
fn triggers_a_due_alarm_once_and_advances_its_schedule() {
    let mut device = Device::new(platform(true));
    let alarm = create(&mut device, start(), daily("07:01"));
    let id = alarm["id"].as_str().unwrap();
    assert_eq!(
        device.scheduler_status(&ctx(start()))["next"][id],
        "2026-01-15T07:01:00+01:00"
    );

    let at = start() + Duration::seconds(60);
    assert!(device.tick(&ctx(at)).events.contains(&SESSION_CHANGED));
    let status = device.scheduler_status(&ctx(at));
    assert_eq!(status["triggers"], 1);
    assert_eq!(status["armed"], true);
    assert_eq!(status["next"][id], "2026-01-16T07:01:00+01:00");
    let active = state(&mut device, at)["active_session"].clone();
    assert_eq!(active["alarm_id"], id);
    assert_eq!(active["test_mode"], false);
    // `WakeSession.public/1` has no timestamps.
    assert!(active.get("created_at").is_none() && active.get("ended_at").is_none());

    ok(command(&mut device, at, "session.dismiss", json!({})));
    device.tick(&ctx(at + Duration::seconds(1)));
    assert_eq!(state(&mut device, at)["recent_sessions"].as_array().unwrap().len(), 1);
}

#[test]
fn manual_triggers_count_and_bypass_the_button_only_gate() {
    let mut device = Device::new(platform(false));
    let id = create(&mut device, start(), json!({ "local_time": "23:00", "days_of_week": [1] }))["id"].clone();

    for op in ["alarm.trigger", "alarm.trigger_strong"] {
        ok(command(&mut device, start(), op, json!({ "alarm_id": id })));
        let active = state(&mut device, start())["active_session"].clone();
        assert_eq!(active["test_mode"], true);
        assert_eq!(active["smartphone_dismiss_allowed"], true);
        assert_eq!(ok(command(&mut device, start(), "session.dismiss", json!({})))["state"], "dismissed");
        assert_eq!(state(&mut device, start())["smartphone_dismiss"]["enabled"], false);
    }
    assert_eq!(device.scheduler_status(&ctx(start()))["triggers"], 2);

    // A real alarm (catching up on the Monday occurrence would be long gone:
    // make it ring now instead).
    let real = create(&mut device, start(), daily("07:00"))["id"].clone();
    device.tick(&ctx(start()));
    let active = state(&mut device, start())["active_session"].clone();
    assert_eq!(active["alarm_id"], real);
    assert_eq!(active["smartphone_dismiss_allowed"], false);
    let refused = command(&mut device, start(), "session.dismiss", json!({}));
    assert_eq!(error_code(&refused), "smartphone_dismiss_disabled");
}

#[test]
fn starts_the_gentle_phase_at_the_configured_lead_time() {
    let mut device = Device::new(platform(true));
    let mut alarm = daily("07:20");
    alarm["prewake_seconds"] = json!(1_200);
    create(&mut device, start(), alarm);
    device.tick(&ctx(start()));
    let active = state(&mut device, start())["active_session"].clone();
    assert_eq!(active["audio_phase"], "gentle");
    assert_eq!(active["current_gain"], 15);
}

#[test]
fn triggers_the_strong_phase_immediately() {
    let mut device = Device::new(platform(true));
    let id = create(
        &mut device,
        start(),
        json!({
            "local_time": "23:00",
            "days_of_week": [1],
            "strong_sound_id": "wake_up_call",
            "volume_profile": { "start": 10, "ceiling": 40, "ramp_seconds": 300 }
        }),
    )["id"]
        .clone();
    let body = ok(command(&mut device, start(), "alarm.trigger_strong", json!({ "alarm_id": id })));
    assert_eq!(body, json!({ "state": "starting", "phase": "strong" }));
    let active = state(&mut device, start())["active_session"].clone();
    assert_eq!((active["audio_phase"].clone(), active["current_gain"].clone()), (json!("strong"), json!(40)));
}

#[test]
fn does_not_arm_until_an_untrusted_clock_is_confirmed() {
    let mut device = Device::new(platform(true));
    create(&mut device, start(), daily("07:01"));
    let at = start() + Duration::seconds(60);
    device.tick(&untrusted(at));
    let status = device.scheduler_status(&untrusted(at));
    assert_eq!(status["armed"], false);
    assert_eq!(status["state"], "degraded");
    assert_eq!(status["triggers"], 0);
    assert!(device.audio().is_none());

    let (response, outcome) = device.handle(br#"{"v":1,"id":"c","op":"clock.confirm","body":{}}"#, &untrusted(at));
    assert!(outcome.clock_confirmed);
    let confirmed = ok(serde_json::from_slice(&response).unwrap());
    assert_eq!(confirmed["trusted"], true);
    assert_eq!(confirmed["state"], "healthy");
    assert_eq!(confirmed["quality"], "trusted");
    assert_eq!(confirmed["source"], "user_confirmed");
    assert!(confirmed["reason"].is_null() && confirmed.get("reason").is_some());

    device.tick(&ctx(at));
    assert!(device.audio().is_some());
}

#[test]
fn records_but_does_not_play_an_occurrence_beyond_the_catch_up_window() {
    let mut device = Device::new(platform(true));
    let mut alarm = daily("06:50");
    alarm["created_at"] = json!("2026-01-15T05:00:00Z");
    let id = create(&mut device, start(), alarm)["id"].clone();
    // A second refresh does not record it twice (`session_recorded?`).
    device.refresh_schedule(&ctx(start()));
    device.tick(&ctx(start()));

    assert!(device.audio().is_none());
    let sessions = state(&mut device, start())["recent_sessions"].clone();
    assert_eq!(sessions.as_array().unwrap().len(), 1);
    assert_eq!(sessions[0]["alarm_id"], id);
    assert_eq!(sessions[0]["state"], "missed");
    assert_eq!(sessions[0]["terminal_reason"], "catch_up_expired");
    assert!(sessions[0].get("snooze_count").is_none());
}

#[test]
fn a_ten_minute_forward_clock_jump_marks_the_occurrence_missed() {
    let mut device = Device::new(platform(true));
    let id = create(&mut device, start(), daily("07:01"))["id"].clone();
    let at = start() + Duration::minutes(11);
    device.tick(&ctx(at));
    assert!(device.audio().is_none());
    let sessions = state(&mut device, at)["recent_sessions"].clone();
    assert_eq!(sessions[0]["alarm_id"], id);
    assert_eq!(sessions[0]["state"], "missed");
    assert_eq!(sessions[0]["terminal_reason"], "catch_up_expired");
}

#[test]
fn a_one_shot_alarm_missed_beyond_the_window_is_disabled() {
    let mut device = Device::new(platform(true));
    let id = create(
        &mut device,
        start(),
        json!({ "local_time": "07:01", "one_shot_date": "2026-01-15", "days_of_week": [] }),
    )["id"]
        .clone();
    device.tick(&ctx(start() + Duration::minutes(11)));
    let alarms = state(&mut device, start())["alarms"].clone();
    assert_eq!(alarms[0]["id"], id);
    assert_eq!(alarms[0]["enabled"], false);
    assert_eq!(alarms[0]["revision"], 2);
}

// ----- session_recovery_test.exs ----------------------------------------------

/// A snapshot holding `alarm` and the given session records.
fn snapshot_with(alarm: &Value, sessions: Value) -> Vec<u8> {
    let mut device = Device::new(platform(true));
    create(&mut device, start(), alarm.clone());
    let mut snapshot: Value = serde_json::from_slice(&device.snapshot()).unwrap();
    snapshot["sessions"] = sessions;
    serde_json::to_vec(&snapshot).unwrap()
}

fn alarm_id_of(snapshot: &[u8]) -> String {
    let snapshot: Value = serde_json::from_slice(snapshot).unwrap();
    snapshot["alarms"][0]["id"].as_str().unwrap().to_string()
}

fn with_alarm_id(snapshot: Vec<u8>) -> Vec<u8> {
    let id = alarm_id_of(&snapshot);
    let mut value: Value = serde_json::from_slice(&snapshot).unwrap();
    for session in value["sessions"].as_array_mut().unwrap() {
        session["alarm_id"] = json!(id);
    }
    serde_json::to_vec(&value).unwrap()
}

#[test]
fn restores_a_recent_ringing_session_without_creating_a_duplicate() {
    let now = start();
    let snapshot = with_alarm_id(snapshot_with(
        &json!({ "local_time": "07:00", "days_of_week": [1] }),
        json!([{
            "id": "session-1", "alarm_id": "", "scheduled_for": now, "created_at": now,
            "started_at": now, "state": "ringing", "snooze_count": 1
        }]),
    ));
    let mut device = Device::restore(platform(true), &snapshot).unwrap();
    assert!(device.tick(&ctx(now + Duration::seconds(5))).events.contains(&SESSION_CHANGED));
    let state = state(&mut device, now);
    assert_eq!(state["active_session"]["id"], "session-1");
    assert_eq!(state["active_session"]["state"], "ringing");
    assert_eq!(state["active_session"]["snooze_count"], 1);
    assert_eq!(state["recent_sessions"].as_array().unwrap().len(), 1);
    assert!(device.audio().is_some());
}

#[test]
fn expires_a_stale_active_session_instead_of_replaying_it() {
    let old = start() - Duration::milliseconds(1_000_000) - Duration::minutes(90);
    let snapshot = with_alarm_id(snapshot_with(
        &json!({ "local_time": "07:00", "days_of_week": [1] }),
        json!([{
            "id": "stale", "alarm_id": "", "scheduled_for": old, "created_at": old,
            "started_at": old, "state": "ringing"
        }]),
    ));
    let mut device = Device::restore(platform(true), &snapshot).unwrap();
    device.tick(&ctx(start()));
    assert!(device.audio().is_none());
    let state = state(&mut device, start());
    assert!(state["active_session"].is_null());
    assert_eq!(state["recent_sessions"][0]["state"], "timed_out");
    assert_eq!(state["recent_sessions"][0]["terminal_reason"], "expired_during_restart");
}

#[test]
fn session_recovery_runs_at_boot_whatever_the_clock_quality() {
    // SessionRecovery is a boot task: it does not wait for ClockQuality.
    let now = start();
    let snapshot = with_alarm_id(snapshot_with(
        &json!({ "local_time": "07:00", "days_of_week": [1] }),
        json!([{
            "id": "session-1", "alarm_id": "", "scheduled_for": now, "created_at": now,
            "started_at": now, "state": "ringing", "snooze_count": 0
        }]),
    ));
    let mut device = Device::restore(platform(true), &snapshot).unwrap();
    device.tick(&untrusted(now + Duration::seconds(5)));
    assert!(device.audio().is_some(), "the restored alarm rings before NTP");
}

#[test]
fn restores_a_snoozed_session_without_restarting_audio_early() {
    let now = start();
    let snapshot = with_alarm_id(snapshot_with(
        &json!({
            "local_time": "07:00",
            "days_of_week": [1],
            "snooze": { "enabled": true, "duration_seconds": 480, "maximum": 3 }
        }),
        json!([{
            "id": "snoozed", "alarm_id": "", "scheduled_for": now, "created_at": now - Duration::seconds(60),
            "started_at": now - Duration::seconds(60), "state": "snoozed", "snooze_count": 2,
            "snooze_until_utc": now + Duration::seconds(120), "audible_ms": 30_000
        }]),
    ));
    let mut device = Device::restore(platform(true), &snapshot).unwrap();
    device.tick(&ctx(now));
    let active = state(&mut device, now)["active_session"].clone();
    assert_eq!((active["id"].clone(), active["state"].clone()), (json!("snoozed"), json!("snoozed")));
    assert_eq!(active["snooze_count"], 2);
    assert!(device.audio().is_none());

    device.tick(&ctx(now + Duration::seconds(120)));
    let active = state(&mut device, now)["active_session"].clone();
    assert_eq!(active["state"], "ringing");
    assert_eq!(active["snooze_count"], 2);
    assert!(device.audio().is_some());
}

#[test]
fn a_restored_test_session_stays_a_test_session() {
    let now = start();
    let snapshot = with_alarm_id(snapshot_with(
        &json!({ "local_time": "07:00", "days_of_week": [1] }),
        json!([{
            "id": "test", "alarm_id": "", "scheduled_for": now, "created_at": now,
            "state": "ringing", "test_mode": true
        }]),
    ));
    let mut device = Device::restore(platform(false), &snapshot).unwrap();
    device.tick(&ctx(now + Duration::seconds(1)));
    // Button-only mode, yet a test session is stopped from the phone.
    let stopped = ok(command(&mut device, now, "session.dismiss", json!({})));
    assert_eq!(stopped["id"], "test");
    assert_eq!(stopped["terminal_reason"], "smartphone");
}

#[test]
fn a_restored_session_keeps_its_audible_time() {
    let now = start();
    let snapshot = with_alarm_id(snapshot_with(
        &json!({ "local_time": "07:00", "days_of_week": [1], "prewake_seconds": 0 }),
        json!([{
            "id": "long", "alarm_id": "", "scheduled_for": now, "created_at": now - Duration::minutes(80),
            "started_at": now - Duration::minutes(80), "state": "ringing", "audible_ms": 5_340_000
        }]),
    ));
    let mut device = Device::restore(platform(true), &snapshot).unwrap();
    device.tick(&ctx(now));
    assert!(device.audio().is_some());
    // 89 minutes heard before the restart: one more and the session ends.
    device.tick(&ctx(now + Duration::seconds(30)));
    device.tick(&ctx(now + Duration::seconds(61)));
    let state = state(&mut device, now);
    assert!(state["active_session"].is_null());
    assert_eq!(state["recent_sessions"][0]["state"], "timed_out");
    assert_eq!(state["recent_sessions"][0]["terminal_reason"], "timed_out");
}

// ----- settings_test.exs --------------------------------------------------------

#[test]
fn smartphone_dismissal_defaults_on_and_is_locked_during_an_alarm() {
    let mut device = Device::new(platform(true));
    assert_eq!(state(&mut device, start())["smartphone_dismiss"], json!({ "enabled": true, "locked": false }));
    let set = ok(command(&mut device, start(), "settings.smartphone_dismiss.set", json!({ "enabled": false })));
    assert_eq!(set, json!({ "enabled": false, "locked": false }));
    let snapshot = device.snapshot();
    let mut device = Device::restore(platform(true), &snapshot).unwrap();
    assert_eq!(state(&mut device, start())["smartphone_dismiss"]["enabled"], false);

    create(&mut device, start(), daily("07:00"));
    device.tick(&ctx(start()));
    let locked = command(&mut device, start(), "settings.smartphone_dismiss.set", json!({ "enabled": true }));
    assert_eq!(error_code(&locked), "smartphone_dismiss_setting_locked");
    let refused = command(&mut device, start(), "session.dismiss", json!({}));
    assert_eq!(error_code(&refused), "smartphone_dismiss_disabled");
    let invalid = command(&mut device, start(), "settings.smartphone_dismiss.set", json!({ "enabled": "false" }));
    assert_eq!(error_code(&invalid), "invalid_body");
}

#[test]
fn alarms_are_listed_by_local_time_then_id() {
    let mut device = Device::new(platform(true));
    for (id, time) in [("b", "08:00"), ("c", "06:00"), ("a", "08:00")] {
        create(&mut device, start(), json!({ "id": id, "local_time": time, "days_of_week": [1] }));
    }
    let ids: Vec<Value> = state(&mut device, start())["alarms"]
        .as_array()
        .unwrap()
        .iter()
        .map(|alarm| alarm["id"].clone())
        .collect();
    assert_eq!(ids, vec![json!("c"), json!("a"), json!("b")]);
}

fn ring_and_dismiss(device: &mut Device, id: &Value, at: DateTime<Utc>) {
    ok(command(device, at, "alarm.trigger", json!({ "alarm_id": id })));
    ok(command(device, at, "session.dismiss", json!({})));
}

#[test]
fn the_history_keeps_the_newest_sessions_up_to_the_platform_limit() {
    for (platform, limit) in [(platform(true), 500), (esp32(), 20)] {
        let mut device = Device::new(platform);
        let id = create(&mut device, start(), json!({ "local_time": "23:00", "days_of_week": [1] }))["id"].clone();
        for _ in 0..limit + 3 {
            ring_and_dismiss(&mut device, &id, start());
        }
        let snapshot: Value = serde_json::from_slice(&device.snapshot()).unwrap();
        assert_eq!(snapshot["sessions"].as_array().unwrap().len(), limit);
    }
}

#[test]
fn purges_sessions_past_the_retention_window_and_erases_history() {
    let mut device = Device::new(platform(true));
    let id = create(&mut device, start(), json!({ "local_time": "23:00", "days_of_week": [1] }))["id"].clone();
    ring_and_dismiss(&mut device, &id, start() - Duration::days(31));
    ring_and_dismiss(&mut device, &id, start() - Duration::days(1));
    let mut later = ctx(start());
    assert!(device.tick(&later).persist);
    assert_eq!(state(&mut device, start())["recent_sessions"].as_array().unwrap().len(), 1);

    // Once a day only.
    ring_and_dismiss(&mut device, &id, start() - Duration::days(40));
    later.monotonic_ms += 1_000;
    device.tick(&later);
    assert_eq!(state(&mut device, start())["recent_sessions"].as_array().unwrap().len(), 2);
    later.monotonic_ms += 24 * 3_600 * 1_000;
    device.tick(&later);
    assert_eq!(state(&mut device, start())["recent_sessions"].as_array().unwrap().len(), 1);

    // `history.erase` takes the running session's record too.
    ok(command(&mut device, start(), "alarm.trigger", json!({ "alarm_id": id })));
    assert_eq!(ok(command(&mut device, start(), "history.erase", json!({}))), json!({ "erased": true }));
    assert_eq!(state(&mut device, start())["recent_sessions"], json!([]));
    ok(command(&mut device, start(), "session.dismiss", json!({})));
    assert_eq!(state(&mut device, start())["recent_sessions"], json!([]));
}

#[test]
fn recent_sessions_carry_the_persisted_audio_phase() {
    let mut device = Device::new(platform(true));
    let id = create(&mut device, start(), json!({ "local_time": "23:00", "days_of_week": [1] }))["id"].clone();
    ok(command(&mut device, start(), "alarm.trigger_strong", json!({ "alarm_id": id })));
    let sessions = state(&mut device, start())["recent_sessions"].clone();
    assert_eq!(sessions[0]["state"], "ringing");
    assert_eq!(sessions[0]["audio_phase"], "strong");
    assert_eq!(sessions[0]["snooze_count"], 0);
    assert_eq!(sessions[0]["test_mode"], true);
}

#[test]
fn factory_reset_erases_the_settings_but_not_a_ringing_alarm() {
    let mut device = Device::new(platform(true));
    ok(command(&mut device, start(), "settings.smartphone_dismiss.set", json!({ "enabled": false })));
    let id = create(&mut device, start(), json!({ "local_time": "23:00", "days_of_week": [1] }))["id"].clone();
    ok(command(&mut device, start(), "alarm.trigger", json!({ "alarm_id": id })));
    let reset = ok(command(&mut device, start(), "device.factory_reset", json!({ "confirmation": "RESET" })));
    assert_eq!(reset, json!({ "factory_reset": true }));
    let state = state(&mut device, start());
    assert_eq!(state["alarms"], json!([]));
    assert_eq!(state["recent_sessions"], json!([]));
    assert_eq!(state["active_session"]["alarm_id"], id);
    assert!(device.audio().is_some());
    ok(command(&mut device, start(), "session.dismiss", json!({})));
    assert_eq!(self::state(&mut device, start())["smartphone_dismiss"]["enabled"], true);
}

// ----- remote_button_test.exs ---------------------------------------------------

fn pair(device: &mut Device) -> Vec<u8> {
    let begun = ok(command(device, start(), "remote_button.pairing.begin", json!({ "duration_seconds": 30 })));
    assert_eq!(begun["pairing"]["active"], true);
    assert!(begun["pairing"]["expires_at"].is_string());
    let paired = ok(command(device, start(), "remote_button.pair", json!({ "button_id": "bedside", "name": "Bouton chevet" })));
    assert_eq!(paired["algorithm"], "hmac-sha256");
    assert_eq!(paired["protocol"], "rw-remote-v1");
    assert_eq!(paired["next_counter"], 1);
    hex::decode(paired["secret_hex"].as_str().unwrap()).unwrap()
}

fn press(device: &mut Device, secret: &[u8], counter: u64) -> Value {
    let mac = robine_core::remote_button::compute_dismiss_hmac(secret, "bedside", counter).unwrap();
    command(device, start(), "remote_button.dismiss", json!({ "button_id": "bedside", "counter": counter, "mac": mac }))
}

#[test]
fn pairing_reports_the_lora_link_without_exposing_the_secret() {
    let mut device = Device::new(platform(true));
    let secret = pair(&mut device);
    let status = ok(command(&mut device, start(), "remote_button.status", json!({})));
    assert_eq!(status["state"], "available");
    assert_eq!(status["transport"], "lora");
    assert_eq!(status["frequency_hz"], 868_100_000);
    assert_eq!(status["pairing"]["active"], false);
    assert_eq!(status["buttons"][0]["name"], "Bouton chevet");
    assert_eq!(status["buttons"][0]["last_counter"], 0);
    assert!(!status.to_string().contains(&hex::encode(&secret)));

    let mut wifi = Device::new(esp32());
    let status = ok(command(&mut wifi, start(), "remote_button.status", json!({})));
    assert_eq!(status["transport"], "wifi");
    assert!(status.get("frequency_hz").is_none());
}

#[test]
fn authenticates_dismissal_and_rejects_forged_stale_malformed_and_removed_commands() {
    let mut device = Device::new(platform(true));
    let secret = pair(&mut device);
    let id = create(&mut device, start(), json!({ "local_time": "07:00", "days_of_week": [1] }))["id"].clone();
    ok(command(&mut device, start(), "alarm.trigger", json!({ "alarm_id": id })));

    let forged = json!({ "button_id": "bedside", "counter": 1, "mac": "0".repeat(64) });
    assert_eq!(error_code(&command(&mut device, start(), "remote_button.dismiss", forged)), "invalid_remote_button_signature");

    let fresh = ok(press(&mut device, &secret, 2));
    assert_eq!((fresh["accepted"].clone(), fresh["duplicate"].clone()), (json!(true), json!(false)));
    assert!(device.audio().is_none());
    assert_eq!(ok(press(&mut device, &secret, 2))["duplicate"], true);
    assert_eq!(error_code(&press(&mut device, &secret, 1)), "remote_button_replay");
    assert_eq!(error_code(&press(&mut device, &secret, 0)), "invalid_remote_button_counter");
    let status = ok(command(&mut device, start(), "remote_button.status", json!({})));
    assert_eq!(status["buttons"][0]["last_counter"], 2);
    assert!(status["buttons"][0]["last_seen_at"].is_string());

    ok(command(&mut device, start(), "remote_button.remove", json!({ "button_id": "bedside" })));
    assert_eq!(error_code(&press(&mut device, &secret, 3)), "remote_button_not_paired");
}

// ----- nap_test.exs -------------------------------------------------------------

#[test]
fn a_nap_rings_then_a_new_nap_replaces_the_spent_one() {
    let mut device = Device::new(platform(true));
    let nap = ok(command(&mut device, start(), "nap.start", json!({ "duration_minutes": 20 })));
    assert_eq!(nap["local_time"], "07:20:00");
    assert_eq!(nap["one_shot_date"], "2026-01-15");
    assert_eq!(device.scheduler_status(&ctx(start()))["next"]["nap"], "2026-01-15T07:20:00+01:00");
    ok(command(&mut device, start(), "nap.start", json!({ "duration_minutes": 10 })));

    device.tick(&ctx(start() + Duration::minutes(7)));
    assert!(device.audio().is_none());
    device.tick(&ctx(start() + Duration::minutes(8)));
    assert_eq!(state(&mut device, start())["active_session"]["alarm_id"], "nap");
    let later = start() + Duration::minutes(9);
    // This platform lets the phone stop a real alarm.
    ok(command(&mut device, later, "session.dismiss", json!({})));
    assert_eq!(state(&mut device, later)["alarms"][0]["enabled"], false);
    let again = ok(command(&mut device, later, "nap.start", json!({ "duration_minutes": 15 })));
    assert_eq!(again["enabled"], true);
    assert_eq!(state(&mut device, later)["alarms"].as_array().unwrap().len(), 1);
}

#[test]
fn nap_rejects_durations_outside_the_supported_range() {
    let mut device = Device::new(platform(true));
    for minutes in [json!(0), json!(181), json!("20"), json!(20.0)] {
        let response = command(&mut device, start(), "nap.start", json!({ "duration_minutes": minutes }));
        assert_eq!(error_code(&response), "validation_failed");
        assert!(response["error"]["details"]["duration_minutes"].is_string());
    }
    assert_eq!(error_code(&command(&mut device, start(), "nap.start", json!({}))), "invalid_body");
}

// ----- bluetooth/server_test.exs, the command boundary --------------------------

#[test]
fn bodies_that_are_not_objects_follow_the_dispatch_clauses() {
    let mut device = Device::new(platform(true));
    let context = ctx(start());
    // Operations matching `_body` ignore it.
    let state = raw(&mut device, &context, r#"{"v":1,"op":"state.get","body":[1]}"#);
    assert_eq!(state["status"], "ok");
    let session = raw(&mut device, &context, r#"{"v":1,"op":"session.get","body":null}"#);
    assert_eq!(session["status"], "ok");
    // The others need an object.
    let create = raw(&mut device, &context, r#"{"v":1,"op":"alarm.create","body":null}"#);
    assert_eq!(error_code(&create), "invalid_body");
    let unknown = raw(&mut device, &context, r#"{"v":1,"op":"device.explode","body":"x"}"#);
    assert_eq!(error_code(&unknown), "unsupported_operation");
}

#[test]
fn the_legacy_action_envelope_is_migrated() {
    let mut device = Device::new(platform(true));
    let context = ctx(start());
    let created = raw(
        &mut device,
        &context,
        r#"{"action":"create_alarm","id":"legacy-1","payload":{"local_time":"07:15","days_of_week":[1]}}"#,
    );
    assert_eq!(created["id"], "legacy-1");
    let id = ok(created)["id"].as_str().unwrap().to_string();
    let deleted = raw(
        &mut device,
        &context,
        &json!({ "action": "delete_alarm", "id": "legacy-2", "alarm_id": id, "revision": 1 }).to_string(),
    );
    assert_eq!(ok(deleted)["deleted"], id);
    let state = raw(&mut device, &context, r#"{"action":"get_state"}"#);
    assert_eq!(state["id"], Value::Null);
    assert_eq!(ok(state)["alarms"], json!([]));
    // Not a version-1 number: unsupported; 1.0 equals 1 and is merely malformed.
    assert_eq!(error_code(&raw(&mut device, &context, r#"{"v":"1","op":"state.get"}"#)), "unsupported_version");
    assert_eq!(error_code(&raw(&mut device, &context, r#"{"v":1.0,"op":"state.get"}"#)), "invalid_envelope");
}

#[test]
fn the_idempotency_cache_holds_the_platform_number_of_requests() {
    for (platform, entries) in [(platform(true), 256), (esp32(), 32)] {
        let mut device = Device::new(platform);
        let context = ctx(start());
        let first = r#"{"v":1,"id":"first","op":"nap.cancel","body":{}}"#;
        raw(&mut device, &context, first);
        for index in 0..entries - 1 {
            raw(&mut device, &context, &format!(r#"{{"v":1,"id":"other-{index}","op":"nap.cancel","body":{{}}}}"#));
        }
        let reused = r#"{"v":1,"id":"first","op":"nap.cancel","body":{"x":1}}"#;
        assert_eq!(error_code(&raw(&mut device, &context, reused)), "request_id_reused");
        raw(&mut device, &context, r#"{"v":1,"id":"one-more","op":"nap.cancel","body":{}}"#);
        assert_eq!(raw(&mut device, &context, reused)["status"], "ok", "evicted after {entries}");
    }
}

#[test]
fn scheduler_status_reports_start_failures() {
    let mut device = Device::new(platform(true));
    let test = create(&mut device, start(), json!({ "local_time": "23:00", "days_of_week": [1] }))["id"].clone();
    let real = create(&mut device, start(), daily("07:01"))["id"].clone();
    ok(command(&mut device, start(), "alarm.trigger", json!({ "alarm_id": test })));
    device.tick(&ctx(start() + Duration::seconds(60)));
    let status = device.scheduler_status(&ctx(start() + Duration::seconds(60)));
    assert_eq!(status["errors"][0], json!(["active_session", real, "2026-01-15T06:01:00Z"]));
    assert_eq!(status["last_tick_at"], "2026-01-15T06:01:00Z");
    let sessions = state(&mut device, start())["recent_sessions"].clone();
    assert_eq!(sessions[0]["terminal_reason"], "another_session_active");
}

#[test]
fn a_replayed_read_gets_its_first_response_like_command_cache() {
    let mut device = Device::new(platform(true));
    let now = start();
    let read = |device: &mut Device| {
        device.handle(br#"{"v":1,"id":"read-1","op":"state.get","body":{}}"#, &ctx(now)).0
    };
    let first = read(&mut device);
    command(&mut device, now, "alarm.create", json!({ "local_time": "07:00" }));
    assert_eq!(read(&mut device), first, "the replay answers the cached state, as v1");
}
