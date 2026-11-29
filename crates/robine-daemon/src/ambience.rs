//! `RobineWake.LightAmbience`: a program on the LED strip (`light.program`)
//! with an optional sound ambience, such as the storm and rain, that ends
//! with the light.
//!
//! The volume holds while the light holds, and falls to silence while it
//! fades: over the whole of a sunset, over the sunset that follows a
//! reading light. The ambience of a dawn stops when daylight is reached.
//! `off`, a new program and an alarm stop it.
//!
//! This never touches the wake session or the breathing session: the
//! command layer stops the breathing first, and a wake session interrupts
//! this one.

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};

use crate::speaker::{error_text, id, inspect, iso8601, Env, Time};

/// `@tick_ms`.
const TICK_MS: u64 = 2_000;
/// `@default_sunset_ms`: the sunset after a reading light.
const DEFAULT_SUNSET_MS: i64 = 30 * 60_000;
/// `ambience/1` of the command module: the volume when none is given.
pub const DEFAULT_VOLUME: i64 = 40;

/// `%{sound_id: id, volume: 0..100}`; `volume` is `None` when it is not
/// an integer.
#[derive(Clone, Debug)]
pub struct Request {
    pub sound_id: String,
    pub volume: Option<i64>,
}

/// `timeline/1`: how the volume follows `body`, full for `hold_ms` then
/// down to silence over `fade_ms`. A program without a duration has none
/// (v1 crashes the server on it): its ambience is not played.
pub fn timeline(body: &Map<String, Value>) -> Option<(i64, i64)> {
    let duration = body.get("duration_ms").and_then(integer)?;
    match body.get("program").and_then(Value::as_str) {
        Some("sunset") => Some((0, duration)),
        Some("reading") => Some((duration, body.get("sunset_ms").map_or(Some(DEFAULT_SUNSET_MS), integer)?)),
        _ => Some((duration, 0)),
    }
}

fn integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_f64().map(|value| value as i64))
}

struct Session {
    program: Value,
    sound_id: String,
    volume: i64,
    gain: i64,
    hold_ms: i64,
    fade_ms: i64,
    started_ms: u64,
    started_at: DateTime<Utc>,
    next_tick_ms: u64,
    audio_id: Option<String>,
    audio_error: Option<String>,
}

impl Session {
    fn elapsed_ms(&self, time: &dyn Time) -> i64 {
        time.monotonic_ms() as i64 - self.started_ms as i64
    }

    /// `gain/1`: the volume chosen, scaled down along the fade.
    fn target_gain(&self, time: &dyn Time) -> i64 {
        let fading_ms = self.elapsed_ms(time) - self.hold_ms;
        if fading_ms <= 0 {
            self.volume
        } else if fading_ms >= self.fade_ms {
            0
        } else {
            (self.volume as f64 * (1.0 - fading_ms as f64 / self.fade_ms as f64)).round() as i64
        }
    }

    /// `apply_gain/1`.
    fn apply_gain(&mut self, env: &Env) {
        let Some(audio_id) = &self.audio_id else { return };
        let gain = self.target_gain(env.time);
        if gain != self.gain {
            let _ = env.speaker.set_gain(audio_id, gain);
            self.gain = gain;
        }
    }
}

#[derive(Default)]
pub struct LightAmbience {
    session: Option<Session>,
}

#[derive(Clone, Copy)]
enum End {
    Replaced,
    Stopped,
    Interrupted,
    Completed,
}

impl End {
    fn name(self) -> &'static str {
        match self {
            End::Replaced => "replaced",
            End::Stopped => "stopped",
            End::Interrupted => "interrupted",
            End::Completed => "completed",
        }
    }
}

impl LightAmbience {
    pub fn active(&self) -> bool {
        self.session.is_some()
    }

    /// `start/2`: the `light.program` `body` on the strip and, unless
    /// `ambience` is `None`, its sound along with it. Returns the strip's
    /// answer; errors are v1 reasons (`sound_not_found`, …) or the light's
    /// (`rejected:<code>`, `capability_unavailable`, …).
    pub fn start(
        &mut self,
        env: &mut Env,
        body: Map<String, Value>,
        ambience: Option<Request>,
        sound_exists: impl Fn(&str) -> bool,
        wake_active: bool,
    ) -> Result<Value, String> {
        if let Some(request) = &ambience {
            if !request.volume.is_some_and(|volume| (0..=100).contains(&volume)) {
                return Err("invalid_ambience_volume".into());
            }
            if !sound_exists(&request.sound_id) {
                return Err("sound_not_found".into());
            }
            if wake_active {
                return Err("wake_session_active".into());
            }
        }

        if body.get("program").and_then(Value::as_str) == Some("off") {
            self.end_session(env, End::Stopped, true);
            return env.light.program(Value::Object(body));
        }

        self.end_session(env, End::Replaced, true);
        let status = env.light.program(Value::Object(body.clone()))?;
        self.session = ambience.and_then(|request| begin_session(env, &body, request));
        publish_change(env);
        Ok(status)
    }

    /// `set_volume/1`.
    pub fn set_volume(&mut self, env: &mut Env, volume: Option<i64>) -> Result<Value, &'static str> {
        let in_range = volume.filter(|volume| (0..=100).contains(volume));
        let (Some(volume), Some(session)) = (in_range, self.session.as_mut()) else {
            return Err(if in_range.is_some() { "ambience_not_active" } else { "invalid_ambience_volume" });
        };
        session.volume = volume;
        session.apply_gain(env);
        publish_change(env);
        Ok(self.status(env.time))
    }

    /// `stop/0`: fades the sound out and stops it; the light is left as it is.
    pub fn stop(&mut self, env: &mut Env) -> Value {
        self.end_session(env, End::Stopped, true);
        self.status(env.time)
    }

    /// `interrupt/0`: stops the sound at once, for an alarm about to ring;
    /// the light is left as it is.
    pub fn interrupt(&mut self, env: &mut Env) {
        self.end_session(env, End::Interrupted, false);
    }

    /// `{:tick, token}`, every 2 s: the volume follows the light, and the
    /// ambience ends with it.
    pub fn tick(&mut self, env: &mut Env) {
        let Some(session) = self.session.as_mut() else { return };
        if env.time.monotonic_ms() < session.next_tick_ms {
            return;
        }
        if session.elapsed_ms(env.time) >= session.hold_ms + session.fade_ms {
            // The light went dark, or reached daylight.
            self.end_session(env, End::Completed, true);
        } else {
            session.next_tick_ms = env.time.monotonic_ms() + TICK_MS;
            session.apply_gain(env);
        }
    }

    fn end_session(&mut self, env: &mut Env, reason: End, fade: bool) {
        let Some(session) = self.session.take() else { return };
        if let Some(audio_id) = &session.audio_id {
            if fade {
                for level in (0..session.gain).rev() {
                    let _ = env.speaker.set_gain(audio_id, level);
                    std::thread::sleep(env.fade_step);
                }
            }
            env.speaker.stop(audio_id);
        }
        env.emit(
            "light_ambience_stopped",
            "light_ambience",
            None,
            json!({ "reason": reason.name(), "program": session.program, "sound_id": session.sound_id }),
        );
        publish_change(env);
    }

    /// `status/0` (`public/1`).
    pub fn status(&self, time: &dyn Time) -> Value {
        let Some(session) = &self.session else { return json!({ "active": false }) };
        json!({
            "active": true,
            "program": session.program,
            "sound_id": session.sound_id,
            "volume_percent": session.volume,
            "gain_percent": session.gain,
            "started_at": iso8601(session.started_at),
            "server_time": iso8601(time.now()),
            "elapsed_ms": session.elapsed_ms(time),
            "hold_ms": session.hold_ms,
            "fade_ms": session.fade_ms,
            "audio": { "active": session.audio_id.is_some(), "error": error_text(&session.audio_error) },
        })
    }
}

fn begin_session(env: &mut Env, body: &Map<String, Value>, request: Request) -> Option<Session> {
    let (hold_ms, fade_ms) = timeline(body)?;
    let volume = request.volume.unwrap_or(DEFAULT_VOLUME);
    let audio_id = format!("ambience-{}", id());
    let result = env
        .speaker
        .play(&audio_id, &request.sound_id)
        .and_then(|()| env.speaker.set_gain(&audio_id, volume));
    let audio_error = match result {
        Ok(()) => None,
        Err(reason) => {
            env.speaker.stop(&audio_id);
            env.emit(
                "light_ambience_failed",
                "light_ambience",
                Some("warning"),
                json!({ "reason": inspect(&reason), "sound_id": request.sound_id }),
            );
            Some(reason)
        }
    };
    let started_ms = env.time.monotonic_ms();
    Some(Session {
        program: body.get("program").cloned().unwrap_or(Value::Null),
        sound_id: request.sound_id,
        volume,
        gain: volume,
        hold_ms,
        fade_ms,
        started_ms,
        started_at: env.time.now(),
        next_tick_ms: started_ms + TICK_MS,
        audio_id: if audio_error.is_some() { None } else { Some(audio_id) },
        audio_error,
    })
}

fn publish_change(env: &mut Env) {
    env.publish("state.changed");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_log::EventLog;
    use crate::speaker::fake::{env, FakeLight, FakeSpeaker, FakeTime};

    const STORM: &str = "storm_rain_lasonotheque_2719";

    struct World {
        speaker: FakeSpeaker,
        light: FakeLight,
        log: EventLog,
        time: FakeTime,
        _dir: tempfile::TempDir,
    }

    fn world() -> World {
        let dir = tempfile::tempdir().unwrap();
        World {
            speaker: FakeSpeaker::default(),
            light: FakeLight::default(),
            log: EventLog::new(dir.path().join("events.json"), Utc::now()),
            time: FakeTime::default(),
            _dir: dir,
        }
    }

    fn body(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn storm(volume: i64) -> Option<Request> {
        Some(Request { sound_id: STORM.into(), volume: Some(volume) })
    }

    fn exists(id: &str) -> bool {
        id == STORM
    }

    /// Moves `ms` into the program, then lets it tick.
    fn advance(ambience: &mut LightAmbience, env: &mut Env, time: &FakeTime, ms: u64) -> Value {
        time.advance(ms);
        ambience.tick(env);
        ambience.status(time)
    }

    #[test]
    fn the_volume_holds_with_the_light_and_falls_over_the_sunset() {
        assert_eq!(timeline(&body(json!({ "program": "dawn", "duration_ms": 600_000 }))), Some((600_000, 0)));
        assert_eq!(timeline(&body(json!({ "program": "sunset", "duration_ms": 600_000 }))), Some((0, 600_000)));
        assert_eq!(
            timeline(&body(json!({ "program": "reading", "duration_ms": 600_000 }))),
            Some((600_000, 1_800_000))
        );
        assert_eq!(timeline(&body(json!({ "program": "dawn" }))), None);
    }

    #[test]
    fn a_sunset_plays_the_storm_softer_and_softer_then_stops_with_the_dark() {
        let w = world();
        let mut env = env(&w.speaker, &w.light, &w.log, &w.time);
        let mut ambience = LightAmbience::default();

        ambience
            .start(&mut env, body(json!({ "program": "sunset", "duration_ms": 600_000 })), storm(40), exists, false)
            .unwrap();
        assert_eq!(w.light.requests(), [json!({ "program": "sunset", "duration_ms": 600_000 })]);
        assert!(w.speaker.played(STORM));
        assert_eq!(w.speaker.snapshot().gain, 40);

        let status = advance(&mut ambience, &mut env, &w.time, 300_000);
        assert_eq!((status["active"].clone(), status["gain_percent"].clone()), (json!(true), json!(20)));
        assert_eq!(w.speaker.snapshot().gain, 20);

        assert_eq!(advance(&mut ambience, &mut env, &w.time, 300_000), json!({ "active": false }));
        assert_eq!(w.speaker.snapshot().active_session, None);
        let stopped = &w.log.recent(1, Utc::now())[0];
        assert_eq!(stopped["code"], "light_ambience_stopped");
        assert_eq!(stopped["payload"], json!({ "reason": "completed", "program": "sunset", "sound_id": STORM }));
    }

    #[test]
    fn a_reading_light_keeps_its_volume_then_fades_with_its_sunset() {
        let w = world();
        let mut env = env(&w.speaker, &w.light, &w.log, &w.time);
        let mut ambience = LightAmbience::default();
        let reading = body(json!({ "program": "reading", "duration_ms": 600_000, "sunset_ms": 600_000 }));
        ambience.start(&mut env, reading, storm(40), exists, false).unwrap();

        assert_eq!(advance(&mut ambience, &mut env, &w.time, 590_000)["gain_percent"], 40);
        assert_eq!(advance(&mut ambience, &mut env, &w.time, 160_000)["gain_percent"], 30);
        // Between two ticks the gain holds.
        assert_eq!(advance(&mut ambience, &mut env, &w.time, 1_000)["gain_percent"], 30);
    }

    #[test]
    fn off_a_new_program_or_an_alarm_stop_the_ambience() {
        let w = world();
        let mut env = env(&w.speaker, &w.light, &w.log, &w.time);
        let mut ambience = LightAmbience::default();
        let dawn = || body(json!({ "program": "dawn", "duration_ms": 600_000 }));

        ambience.start(&mut env, dawn(), storm(2), exists, false).unwrap();
        ambience.start(&mut env, body(json!({ "program": "off" })), None, exists, false).unwrap();
        assert!(!ambience.active());
        assert_eq!(w.speaker.snapshot().active_session, None);

        ambience.start(&mut env, dawn(), storm(2), exists, false).unwrap();
        ambience
            .start(&mut env, body(json!({ "program": "sunset", "duration_ms": 1 })), None, exists, false)
            .unwrap();
        assert!(!ambience.active());

        ambience.start(&mut env, dawn(), storm(2), exists, false).unwrap();
        let before = w.speaker.snapshot().commands.len();
        ambience.interrupt(&mut env);
        assert!(!ambience.active());
        assert_eq!(w.speaker.snapshot().commands.len(), before + 1, "no fade before an alarm");
        assert_eq!(
            ambience.start(&mut env, dawn(), storm(2), exists, true),
            Err("wake_session_active".to_string())
        );
    }

    #[test]
    fn validates_the_ambience_and_passes_light_errors_through() {
        let w = world();
        let mut env = env(&w.speaker, &w.light, &w.log, &w.time);
        let mut ambience = LightAmbience::default();
        let sunset = || body(json!({ "program": "sunset", "duration_ms": 600_000 }));

        let nope = Some(Request { sound_id: "nope".into(), volume: Some(40) });
        assert_eq!(ambience.start(&mut env, sunset(), nope, exists, false), Err("sound_not_found".into()));
        assert_eq!(ambience.start(&mut env, sunset(), storm(101), exists, false), Err("invalid_ambience_volume".into()));
        assert!(w.light.requests().is_empty());

        w.light.fail(Some("rejected:invalid_program"));
        assert_eq!(ambience.start(&mut env, sunset(), storm(40), exists, false), Err("rejected:invalid_program".into()));
        assert!(!ambience.active());
        assert!(!w.speaker.played(STORM));

        assert_eq!(ambience.set_volume(&mut env, Some(10)), Err("ambience_not_active"));
        assert_eq!(ambience.set_volume(&mut env, None), Err("invalid_ambience_volume"));
    }

    #[test]
    fn the_volume_changes_while_it_plays() {
        let w = world();
        let mut env = env(&w.speaker, &w.light, &w.log, &w.time);
        let mut ambience = LightAmbience::default();
        ambience
            .start(&mut env, body(json!({ "program": "dawn", "duration_ms": 600_000 })), storm(30), exists, false)
            .unwrap();
        let status = ambience.set_volume(&mut env, Some(10)).unwrap();
        assert_eq!(status["volume_percent"], 10);
        assert_eq!(status["gain_percent"], 10);
        assert_eq!(status["hold_ms"], 600_000);
        assert_eq!(status["sound_id"], STORM);
        assert_eq!(w.speaker.snapshot().gain, 10);

        // Stopping fades from the current gain, then stops.
        assert_eq!(ambience.stop(&mut env), json!({ "active": false }));
        let commands = w.speaker.snapshot().commands;
        let fade: Vec<&str> = commands.iter().filter(|c| c.0 == "gain").map(|c| c.2.as_str()).collect();
        assert_eq!(fade[fade.len() - 10..], ["9", "8", "7", "6", "5", "4", "3", "2", "1", "0"]);
        assert_eq!(commands.last().unwrap().0, "stop");
    }
}
