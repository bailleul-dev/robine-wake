//! `RobineWake.Breathing`: the evening breathing session. The LED strip
//! breathes at a cadence while the speaker plays the meditation ambience.
//!
//! The ESP32 renders the breathing on its own (`light.program`
//! `breathing`) and ends it with the last full breath; this side starts it,
//! plays and stops the ambience at the same time, and tells the app where
//! the breath is. Without the strip the ambience still plays, and the
//! reverse.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::speaker::{error_text, id, inspect, iso8601, Env, Time};

/// The sound id of the ambience: the recorded storm, or the procedural
/// soundscape when the recording is missing (the ALSA output decides).
pub const SOUND: &str = "breathing_meditation_ambience";
/// `@meditation_recording_id` of the v1 ALSA driver.
pub const RECORDING: &str = "storm_rain_lasonotheque_2719";
pub const DEFAULT_VOLUME: i64 = 60;
const MAX_MINUTES: i64 = 60;

/// Phase durations of one breath, in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cadence {
    pub hold_empty_ms: u64,
    pub inhale_ms: u64,
    pub hold_full_ms: u64,
    pub exhale_ms: u64,
}

impl Cadence {
    pub fn breath_ms(&self) -> u64 {
        self.hold_empty_ms + self.inhale_ms + self.hold_full_ms + self.exhale_ms
    }
}

/// `parse_cadence/1`: `hold empty-inhale-hold full-exhale`, in seconds from
/// 0 to 60 (decimals allowed, `Float.parse/1` syntax). A breath needs an
/// inhale and an exhale.
pub fn parse_cadence(text: &str) -> Option<Cadence> {
    let parts: Vec<&str> = text.trim().split('-').collect();
    let [hold_empty, inhale, hold_full, exhale] = parts[..] else { return None };
    let ms = |part: &str| {
        let seconds = parse_float(part.trim())?;
        (0.0..=60.0).contains(&seconds).then(|| (seconds * 1_000.0).round() as u64)
    };
    let cadence = Cadence {
        hold_empty_ms: ms(hold_empty)?,
        inhale_ms: ms(inhale)?,
        hold_full_ms: ms(hold_full)?,
        exhale_ms: ms(exhale)?,
    };
    (cadence.inhale_ms > 0 && cadence.exhale_ms > 0).then_some(cadence)
}

/// `Float.parse/1` that must consume the whole text:
/// `[+-]digits[.digits][(e|E)[+-]digits]`.
fn parse_float(text: &str) -> Option<f64> {
    let bytes = text.as_bytes();
    let mut i = 0;
    let digits = |i: &mut usize| {
        let start = *i;
        while *i < bytes.len() && bytes[*i].is_ascii_digit() {
            *i += 1;
        }
        *i > start
    };
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    if !digits(&mut i) {
        return None;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        if !digits(&mut i) {
            return None;
        }
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        if !digits(&mut i) {
            return None;
        }
    }
    if i != bytes.len() {
        return None;
    }
    text.parse().ok()
}

/// `session_ms/2`: the length of a session in whole breaths, `minutes`
/// rounded up.
pub fn session_ms(cadence: &Cadence, minutes: u64) -> u64 {
    let breath_ms = cadence.breath_ms();
    (minutes * 60_000 + breath_ms - 1) / breath_ms * breath_ms
}

struct Session {
    cadence_text: String,
    cadence: Cadence,
    minutes: i64,
    session_ms: u64,
    started_ms: u64,
    started_at: DateTime<Utc>,
    /// When the strip goes dark on its own (`{:complete, token}`).
    complete_at_ms: u64,
    volume: i64,
    audio_id: Option<String>,
    audio_error: Option<String>,
    light_error: Option<String>,
}

#[derive(Default)]
pub struct Breathing {
    session: Option<Session>,
}

/// Why a session ended (`breathing_stopped`).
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

/// A light error as v1 holds it: `{:guide_light_rejected, code}` for a
/// refusal of the ESP32, an atom otherwise.
pub fn light_reason(error: String) -> String {
    match error.strip_prefix("rejected:") {
        Some(code) => format!("{{:guide_light_rejected, \"{code}\"}}"),
        None => error,
    }
}

impl Breathing {
    pub fn active(&self) -> bool {
        self.session.is_some()
    }

    /// `start/3`: `minutes` of `text` with the ambience at `volume`
    /// percent (`None`: not an integer). It replaces a session in progress.
    pub fn start(
        &mut self,
        env: &mut Env,
        text: &str,
        minutes: i64,
        volume: Option<i64>,
        wake_active: bool,
    ) -> Result<Value, &'static str> {
        let cadence = parse_cadence(text).ok_or("invalid_cadence")?;
        if !(1..=MAX_MINUTES).contains(&minutes) {
            return Err("invalid_breathing_duration");
        }
        let volume = volume.filter(|volume| (0..=100).contains(volume)).ok_or("invalid_breathing_volume")?;
        if wake_active {
            return Err("wake_session_active");
        }
        self.end_session(env, End::Replaced, true, true);
        self.session = Some(begin_session(env, text.trim(), cadence, minutes, volume));
        publish_change(env);
        Ok(self.status(env.time))
    }

    /// `set_volume/1`.
    pub fn set_volume(&mut self, env: &mut Env, volume: Option<i64>) -> Result<Value, &'static str> {
        let in_range = volume.filter(|volume| (0..=100).contains(volume));
        let (Some(volume), Some(session)) = (in_range, self.session.as_mut()) else {
            return Err(if in_range.is_some() { "breathing_not_active" } else { "invalid_breathing_volume" });
        };
        session.volume = volume;
        if let Some(audio_id) = &session.audio_id {
            if let Err(reason) = env.speaker.set_gain(audio_id, volume) {
                session.audio_error = Some(reason);
            }
        }
        publish_change(env);
        Ok(self.status(env.time))
    }

    /// `stop/0`: the strip goes dark, the ambience fades out.
    pub fn stop(&mut self, env: &mut Env) -> Value {
        self.end_session(env, End::Stopped, true, true);
        publish_change(env);
        self.status(env.time)
    }

    /// `interrupt/0`, for a wake session that takes over the strip: the
    /// light is left to it. The ambience stops at once so the alarm finds
    /// the speaker free (v1 fades it in the background, racing the alarm).
    pub fn interrupt(&mut self, env: &mut Env) {
        self.end_session(env, End::Interrupted, false, false);
        publish_change(env);
    }

    /// `{:complete, token}`: the strip went dark on its own with the last
    /// breath.
    pub fn tick(&mut self, env: &mut Env) {
        let due = self.session.as_ref().is_some_and(|session| env.time.monotonic_ms() >= session.complete_at_ms);
        if due {
            self.end_session(env, End::Completed, false, true);
            publish_change(env);
        }
    }

    fn end_session(&mut self, env: &mut Env, reason: End, light_off: bool, fade: bool) {
        let Some(session) = self.session.take() else { return };
        if light_off {
            env.light.start_program(json!({ "program": "off" }));
        }
        if let Some(audio_id) = &session.audio_id {
            if fade {
                for gain in (0..session.volume).rev() {
                    let _ = env.speaker.set_gain(audio_id, gain);
                    std::thread::sleep(env.fade_step);
                }
            }
            env.speaker.stop(audio_id);
        }
        env.emit(
            "breathing_stopped",
            "breathing",
            None,
            json!({ "reason": reason.name(), "cadence": session.cadence_text }),
        );
    }

    /// `status/0` (`public/1`).
    pub fn status(&self, time: &dyn Time) -> Value {
        let Some(session) = &self.session else { return json!({ "active": false }) };
        let elapsed_ms = time.monotonic_ms().saturating_sub(session.started_ms).min(session.session_ms);
        json!({
            "active": true,
            "cadence": session.cadence_text,
            "hold_empty_ms": session.cadence.hold_empty_ms,
            "inhale_ms": session.cadence.inhale_ms,
            "hold_full_ms": session.cadence.hold_full_ms,
            "exhale_ms": session.cadence.exhale_ms,
            "duration_minutes": session.minutes,
            "started_at": iso8601(session.started_at),
            "server_time": iso8601(time.now()),
            "elapsed_ms": elapsed_ms,
            "remaining_seconds": (session.session_ms - elapsed_ms + 999) / 1_000,
            "volume_percent": session.volume,
            "audio": { "active": session.audio_id.is_some(), "error": error_text(&session.audio_error) },
            "light": { "active": session.light_error.is_none(), "error": error_text(&session.light_error) },
        })
    }
}

fn begin_session(env: &mut Env, text: &str, cadence: Cadence, minutes: i64, volume: i64) -> Session {
    let session_ms = session_ms(&cadence, minutes as u64);
    let light_error = env
        .light
        .program(json!({ "program": "breathing", "cadence": text, "duration_ms": minutes * 60_000 }))
        .err()
        .map(light_reason);

    let started_ms = env.time.monotonic_ms();
    let (audio_id, audio_error) = start_audio(env, volume);

    env.emit(
        "breathing_started",
        "breathing",
        None,
        json!({
            "cadence": text,
            "duration_minutes": minutes,
            "light": light_error.as_deref().map(inspect).unwrap_or_else(|| "strip".into()),
            "audio": if audio_id.is_some() { "meditation_ambience" } else { "unavailable" },
        }),
    );

    Session {
        cadence_text: text.to_string(),
        cadence,
        minutes,
        session_ms,
        started_ms,
        started_at: env.time.now(),
        complete_at_ms: env.time.monotonic_ms() + session_ms,
        volume,
        audio_id,
        audio_error,
        light_error,
    }
}

fn start_audio(env: &mut Env, volume: i64) -> (Option<String>, Option<String>) {
    let audio_id = format!("breathing-{}", id());
    let result = env.speaker.play(&audio_id, SOUND).and_then(|()| env.speaker.set_gain(&audio_id, volume));
    match result {
        Ok(()) => (Some(audio_id), None),
        Err(reason) => {
            env.speaker.stop(&audio_id);
            env.emit(
                "breathing_audio_failed",
                "breathing",
                Some("warning"),
                json!({ "reason": inspect(&reason) }),
            );
            (None, Some(reason))
        }
    }
}

fn publish_change(env: &mut Env) {
    env.publish("breathing.changed");
    env.publish("state.changed");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_log::EventLog;
    use crate::speaker::fake::{env, FakeLight, FakeSpeaker, FakeTime};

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

    fn codes(log: &EventLog) -> Vec<String> {
        let mut codes: Vec<String> =
            log.recent(100, Utc::now()).iter().map(|e| e["code"].as_str().unwrap().to_string()).collect();
        codes.reverse();
        codes
    }

    #[test]
    fn parses_the_cadence_like_the_esp32_and_counts_whole_breaths() {
        assert_eq!(
            parse_cadence(" 0-4-0-6 "),
            Some(Cadence { hold_empty_ms: 0, inhale_ms: 4_000, hold_full_ms: 0, exhale_ms: 6_000 })
        );
        let decimals = parse_cadence("0-4.5-0-5.5").unwrap();
        assert_eq!((decimals.inhale_ms, decimals.exhale_ms), (4_500, 5_500));

        for text in ["", "4-6", "0-0-0-6", "0-4-0-0", "0-4-0-6-1", "0-x-0-6", "0-61-0-6", "0-.5-0-6", "0-4.-0-6"] {
            assert_eq!(parse_cadence(text), None, "{text:?}");
        }
        assert_eq!(parse_cadence("0-+4-0-6e0").map(|c| c.exhale_ms), Some(6_000));

        let coherence = parse_cadence("0-4-0-6").unwrap();
        assert_eq!(session_ms(&coherence, 5), 300_000);
        let square = parse_cadence("4-4-4-4").unwrap();
        // 5 minutes at 16 s a breath: 19 breaths, the last one finished.
        assert_eq!(session_ms(&square, 5), 304_000);
    }

    #[test]
    fn breathes_on_the_strip_with_the_ambience_then_stops_both() {
        let w = world();
        let mut env = env(&w.speaker, &w.light, &w.log, &w.time);
        let mut breathing = Breathing::default();

        let status = breathing.start(&mut env, "0-4-0-6", 5, Some(2), false).unwrap();
        assert_eq!(status["active"], true);
        assert_eq!(status["cadence"], "0-4-0-6");
        assert_eq!(status["inhale_ms"], 4_000);
        assert_eq!(status["exhale_ms"], 6_000);
        assert_eq!(status["duration_minutes"], 5);
        assert_eq!(status["remaining_seconds"], 300);
        assert_eq!(status["volume_percent"], 2);
        assert_eq!(status["light"], json!({ "active": true, "error": null }));
        assert_eq!(status["audio"], json!({ "active": true, "error": null }));

        assert_eq!(
            w.light.requests(),
            [json!({ "program": "breathing", "cadence": "0-4-0-6", "duration_ms": 300_000 })]
        );
        assert!(w.speaker.played(SOUND));
        assert_eq!(w.speaker.snapshot().gain, 2);
        assert_eq!(env.events, ["breathing.changed", "state.changed"]);

        w.time.advance(12_500);
        let status = breathing.set_volume(&mut env, Some(1)).unwrap();
        assert_eq!((status["active"].clone(), status["volume_percent"].clone()), (json!(true), json!(1)));
        assert_eq!(status["elapsed_ms"], 12_500);
        assert_eq!(status["remaining_seconds"], 288);
        assert_eq!(w.speaker.snapshot().gain, 1);

        assert_eq!(breathing.stop(&mut env), json!({ "active": false }));
        assert_eq!(w.light.requests().last().unwrap(), &json!({ "program": "off" }));
        assert_eq!(w.speaker.snapshot().active_session, None);
        // The fade from 1 went through 0 before the stop.
        let commands = w.speaker.snapshot().commands;
        assert_eq!(commands[commands.len() - 2].2, "0");
        assert_eq!(codes(&w.log), ["breathing_started", "breathing_stopped"]);
        let stopped = &w.log.recent(1, Utc::now())[0];
        assert_eq!(stopped["payload"], json!({ "reason": "stopped", "cadence": "0-4-0-6" }));
    }

    #[test]
    fn rejects_a_bad_cadence_duration_or_volume() {
        let w = world();
        let mut env = env(&w.speaker, &w.light, &w.log, &w.time);
        let mut breathing = Breathing::default();
        assert_eq!(breathing.start(&mut env, "4-6", 5, Some(2), false), Err("invalid_cadence"));
        assert_eq!(breathing.start(&mut env, "0-4-0-6", 0, Some(2), false), Err("invalid_breathing_duration"));
        assert_eq!(breathing.start(&mut env, "0-4-0-6", 61, Some(2), false), Err("invalid_breathing_duration"));
        assert_eq!(breathing.start(&mut env, "0-4-0-6", 5, Some(101), false), Err("invalid_breathing_volume"));
        assert_eq!(breathing.start(&mut env, "0-4-0-6", 5, None, false), Err("invalid_breathing_volume"));
        assert_eq!(breathing.set_volume(&mut env, Some(10)), Err("breathing_not_active"));
        assert_eq!(breathing.set_volume(&mut env, Some(101)), Err("invalid_breathing_volume"));
        assert_eq!(breathing.start(&mut env, "0-4-0-6", 5, Some(2), true), Err("wake_session_active"));
        assert!(w.light.requests().is_empty());
        assert!(env.events.is_empty());
    }

    #[test]
    fn ends_with_the_last_breath_the_strip_goes_dark_on_its_own() {
        let w = world();
        let mut env = env(&w.speaker, &w.light, &w.log, &w.time);
        let mut breathing = Breathing::default();
        breathing.start(&mut env, "0-4-0-6", 1, Some(2), false).unwrap();

        w.time.advance(59_999);
        breathing.tick(&mut env);
        assert!(breathing.active());
        w.time.advance(1);
        breathing.tick(&mut env);

        assert_eq!(breathing.status(&w.time), json!({ "active": false }));
        assert_eq!(w.light.requests().len(), 1, "no off: the ESP32 ended the program");
        assert_eq!(w.speaker.snapshot().active_session, None);
        assert_eq!(w.log.recent(1, Utc::now())[0]["payload"]["reason"], "completed");
    }

    #[test]
    fn an_interruption_leaves_the_strip_to_the_alarm() {
        let w = world();
        let mut env = env(&w.speaker, &w.light, &w.log, &w.time);
        let mut breathing = Breathing::default();
        breathing.start(&mut env, "0-4-0-6", 5, Some(50), false).unwrap();
        let before = w.speaker.snapshot().commands.len();

        breathing.interrupt(&mut env);
        assert!(!breathing.active());
        assert_eq!(w.light.requests().len(), 1);
        let commands = w.speaker.snapshot().commands;
        assert_eq!(commands.len(), before + 1, "stopped at once");
        assert_eq!(commands.last().unwrap().0, "stop");
        assert_eq!(w.log.recent(1, Utc::now())[0]["payload"]["reason"], "interrupted");
    }

    #[test]
    fn a_new_session_replaces_the_one_in_progress() {
        let w = world();
        let mut env = env(&w.speaker, &w.light, &w.log, &w.time);
        let mut breathing = Breathing::default();
        breathing.start(&mut env, "0-4-0-6", 5, Some(2), false).unwrap();
        breathing.start(&mut env, "4-4-4-4", 5, Some(3), false).unwrap();
        let programs: Vec<Value> = w.light.requests().iter().map(|r| r["program"].clone()).collect();
        assert_eq!(programs, [json!("breathing"), json!("off"), json!("breathing")]);
        assert_eq!(breathing.status(&w.time)["remaining_seconds"], 304);
        assert_eq!(w.speaker.snapshot().gain, 3);
        assert_eq!(w.log.recent(2, Utc::now())[1]["payload"]["reason"], "replaced");
    }

    #[test]
    fn keeps_the_ambience_when_the_esp32_is_unreachable() {
        let w = world();
        w.light.fail(Some("light_unavailable"));
        let mut env = env(&w.speaker, &w.light, &w.log, &w.time);
        let mut breathing = Breathing::default();

        let status = breathing.start(&mut env, "0-4-0-6", 5, Some(2), false).unwrap();
        assert_eq!(status["light"], json!({ "active": false, "error": "light_unavailable" }));
        assert_eq!(status["audio"]["active"], true);
        assert!(w.speaker.played(SOUND));
        let started = &w.log.recent(1, Utc::now())[0];
        assert_eq!(started["payload"]["light"], ":light_unavailable");
        assert_eq!(started["payload"]["audio"], "meditation_ambience");

        w.light.fail(None);
        assert_eq!(breathing.stop(&mut env), json!({ "active": false }));
    }

    #[test]
    fn breathes_on_the_strip_alone_when_the_speaker_fails() {
        let w = world();
        w.speaker.state.lock().unwrap().fail_play = Some("aplay_not_found".into());
        let mut env = env(&w.speaker, &w.light, &w.log, &w.time);
        let mut breathing = Breathing::default();

        let status = breathing.start(&mut env, "0-4-0-6", 5, Some(2), false).unwrap();
        assert_eq!(status["audio"], json!({ "active": false, "error": "aplay_not_found" }));
        assert_eq!(status["light"]["active"], true);
        assert_eq!(codes(&w.log), ["breathing_audio_failed", "breathing_started"]);
        let failed = &w.log.recent(2, Utc::now())[1];
        assert_eq!(failed["severity"], "warning");
        assert_eq!(failed["payload"], json!({ "reason": ":aplay_not_found" }));
        // No audio to set: the volume is only remembered.
        assert_eq!(breathing.set_volume(&mut env, Some(9)).unwrap()["volume_percent"], 9);
    }
}
