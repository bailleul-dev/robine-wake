//! Brightness of the light programs for a light without colour nor pixels: a
//! dimmer driven by the host.

use robine_api::{parse_program, Breathing, Cadence, Dawn, LightScene, Reading, Sunset};
use serde_json::{json, Value};

fn scene(body: Value, started_ms: u64) -> Result<Option<LightScene>, &'static str> {
    parse_program(body.as_object().unwrap(), started_ms)
}

#[test]
fn dawn_rises_from_a_faint_glow_to_full_light_and_holds() {
    let dawn = Dawn { started_ms: 1_000, duration_ms: 60_000, max_brightness: 60.0 };
    let start = dawn.brightness_at(1_000);
    assert!(start > 0.0 && start < 0.05, "{start}");
    let mut previous = start;
    for ms in (0..=60_000).step_by(500) {
        let now = dawn.brightness_at(1_000 + ms);
        assert!(now >= previous, "{ms} ms: {now} after {previous}");
        previous = now;
    }
    assert_eq!(dawn.brightness_at(1_000 + 60_000), 1.0);
    assert_eq!(dawn.brightness_at(1_000 + 3_600_000), 1.0);
    // Slow near the horizon: half the time is far from half the light.
    assert!(dawn.brightness_at(1_000 + 30_000) < 0.2);
}

#[test]
fn sunset_starts_at_the_ceiling_and_falls_to_dark() {
    let sunset = Sunset { started_ms: 1_000, duration_ms: 60_000, max_brightness: 60.0 };
    assert_eq!(sunset.brightness_at(1_000), 1.0);
    let mut previous = 1.0;
    for ms in (0..60_000).step_by(500) {
        let now = sunset.brightness_at(1_000 + ms);
        assert!(now <= previous && now > 0.0, "{ms} ms: {now} after {previous}");
        previous = now;
    }
    assert!(previous < 0.05, "a faint glow before dark: {previous}");
    assert_eq!(sunset.brightness_at(1_000 + 60_000), 0.0);
    assert_eq!(sunset.brightness_at(1_000 + 3_600_000), 0.0);
}

#[test]
fn the_ceiling_of_the_strip_plays_no_part() {
    let at = |max_brightness| Sunset { started_ms: 0, duration_ms: 60_000, max_brightness }.brightness_at(20_000);
    assert_eq!(at(60.0), at(5.0));
}

#[test]
fn breathing_follows_the_lungs_then_goes_dark() {
    let breathing = Breathing { started_ms: 1_000, duration_ms: 25_000, cadence: Cadence::COHERENCE };
    assert_eq!(breathing.brightness_at(1_000), 0.0);
    assert_eq!(breathing.brightness_at(1_000 + 2_000), 0.5);
    assert_eq!(breathing.brightness_at(1_000 + 4_000), 1.0);
    assert_eq!(breathing.brightness_at(1_000 + 7_000), 0.5);
    // 25 s is three whole breaths of 10 s: the last one is finished.
    assert!(breathing.brightness_at(1_000 + 29_000) > 0.0);
    assert_eq!(breathing.brightness_at(1_000 + 30_000), 0.0);
}

#[test]
fn reading_fades_in_holds_then_sets() {
    let reading = Reading { started_ms: 1_000, duration_ms: 600_000, sunset_ms: 300_000, max_brightness: 60.0 };
    assert_eq!(reading.brightness_at(1_000), 0.0);
    assert_eq!(reading.brightness_at(1_000 + 1_500), 0.5);
    assert_eq!(reading.brightness_at(1_000 + 3_000), 1.0);
    // No jump into the sunset, which starts from the reading light.
    assert_eq!(reading.brightness_at(1_000 + 599_999), 1.0);
    assert_eq!(reading.brightness_at(1_000 + 600_000), 1.0);
    let setting = reading.brightness_at(1_000 + 750_000);
    assert!(setting > 0.0 && setting < 1.0, "{setting}");
    assert_eq!(reading.brightness_at(1_000 + 900_000), 0.0);
}

#[test]
fn reading_without_a_sunset_fades_out() {
    let reading = Reading { started_ms: 0, duration_ms: 600_000, sunset_ms: 0, max_brightness: 60.0 };
    assert_eq!(reading.brightness_at(300_000), 1.0);
    assert_eq!(reading.brightness_at(597_500), 0.5);
    assert_eq!(reading.brightness_at(600_000), 0.0);
}

#[test]
fn a_program_body_reads_into_its_scene() {
    let dawn = scene(json!({ "program": "dawn", "duration_ms": 60_000 }), 500).unwrap().unwrap();
    assert_eq!(dawn.program(), Some("dawn"));
    assert_eq!(dawn.progress(30_500), Some((30_000, 60_000)));
    assert_eq!(dawn.brightness_at(60_500), 1.0);

    let breathing =
        scene(json!({ "program": "breathing", "cadence": "0-4-0-6", "duration_ms": 25_000 }), 0).unwrap().unwrap();
    assert_eq!(breathing.progress(0), Some((0, 30_000)), "whole breaths");

    assert_eq!(scene(json!({ "program": "off" }), 0), Ok(None));
}

#[test]
fn a_program_body_is_refused_with_the_code_of_the_command() {
    for (body, code) in [
        (json!({}), "invalid_program"),
        (json!({ "program": "disco" }), "invalid_program"),
        (json!({ "program": "sunset", "duration_ms": 0 }), "invalid_duration"),
        (json!({ "program": "breathing", "duration_ms": 300_000 }), "invalid_cadence"),
        (json!({ "program": "breathing", "cadence": "0-4-0-6" }), "invalid_duration"),
        (json!({ "program": "reading", "duration_ms": 60_000, "sunset_ms": "long" }), "invalid_duration"),
    ] {
        assert_eq!(scene(body.clone(), 0), Err(code), "{body}");
    }
}
