//! What the breathing session and the light ambience drive, as v1's
//! `Breathing` and `LightAmbience` call `Audio`, `GuideLight` and
//! `EventLog`: blocking calls, made off the async runtime.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use robine_ports::AudioPort;
use serde_json::Value;

use crate::audio::AudioSink;
use crate::event_log::EventLog;
use crate::guide_light::GuideLight;

/// `Audio.play/2`, `set_gain/2`, `stop/1`.
pub trait Speaker: Send + Sync {
    fn play(&self, session_id: &str, sound_id: &str) -> Result<(), String>;
    fn set_gain(&self, session_id: &str, gain: i64) -> Result<(), String>;
    fn stop(&self, session_id: &str);
}

/// `GuideLight.program/1` (waits for the ESP32) and `start_program/1`.
pub trait Light {
    fn program(&self, body: Value) -> Result<Value, String>;
    fn start_program(&self, body: Value);
}

impl Light for GuideLight {
    fn program(&self, body: Value) -> Result<Value, String> {
        self.request_blocking("light.program", body)
    }

    fn start_program(&self, body: Value) {
        GuideLight::start_program(self, body)
    }
}

/// No guide light configured: `{:error, :capability_unavailable}`.
pub struct NoLight;

impl Light for NoLight {
    fn program(&self, _body: Value) -> Result<Value, String> {
        Err("capability_unavailable".into())
    }

    fn start_program(&self, _body: Value) {}
}

/// `System.monotonic_time/1` and `DateTime.utc_now/0`.
pub trait Time {
    fn monotonic_ms(&self) -> u64;
    fn now(&self) -> DateTime<Utc>;
}

/// Everything a session reaches during one call.
pub struct Env<'a> {
    pub speaker: &'a dyn Speaker,
    pub light: &'a dyn Light,
    pub log: &'a EventLog,
    pub time: &'a dyn Time,
    /// `@fade_step_ms`: 40 ms between two gain steps of a fade-out.
    pub fade_step: Duration,
    /// Server-sent events to publish (`EventStream.publish/1`).
    pub events: Vec<&'static str>,
}

impl Env<'_> {
    pub fn publish(&mut self, event: &'static str) {
        self.events.push(event);
    }

    pub fn emit(&self, code: &str, source: &'static str, severity: Option<&'static str>, payload: Value) {
        self.log.emit(
            code,
            crate::event_log::Attrs { source: Some(source), severity, payload, ..Default::default() },
            self.time.now(),
            self.time.monotonic_ms(),
        );
    }
}

/// `@fade_step_ms`.
pub const FADE_STEP: Duration = Duration::from_millis(40);

/// The speaker of the daemon: the [`AudioSink`] the wake session plays on,
/// so a wake session and an evening session never hold it at once.
pub struct SinkSpeaker {
    sink: Arc<AudioSink>,
    runtime: Option<tokio::runtime::Handle>,
}

impl SinkSpeaker {
    pub fn new(sink: Arc<AudioSink>) -> SinkSpeaker {
        SinkSpeaker { sink, runtime: tokio::runtime::Handle::try_current().ok() }
    }

    fn run<T: Send + 'static>(&self, future: impl std::future::Future<Output = T> + Send + 'static) -> T {
        match &self.runtime {
            Some(runtime) => {
                let (tx, rx) = std::sync::mpsc::channel();
                runtime.spawn(async move {
                    let _ = tx.send(future.await);
                });
                rx.recv().expect("the audio runtime stopped")
            }
            None => tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("audio runtime")
                .block_on(future),
        }
    }
}

impl Speaker for SinkSpeaker {
    fn play(&self, session_id: &str, sound_id: &str) -> Result<(), String> {
        let (sink, session, sound) = (self.sink.clone(), session_id.to_string(), sound_id.to_string());
        // `Audio.play/2` starts at gain 0; the session sets its level next.
        self.run(async move { sink.play(&session, &sound, 0).await }).map_err(|error| {
            if error.starts_with("audio output already owned") {
                "stale_session".to_string()
            } else {
                error
            }
        })
    }

    fn set_gain(&self, session_id: &str, gain: i64) -> Result<(), String> {
        let (sink, session) = (self.sink.clone(), session_id.to_string());
        self.run(async move { sink.set_gain(&session, gain).await })
    }

    fn stop(&self, session_id: &str) {
        let (sink, session) = (self.sink.clone(), session_id.to_string());
        let _ = self.run(async move { sink.stop(&session).await });
    }
}

/// `error_text/1`: atoms as their name, anything else inspected.
pub fn error_text(error: &Option<String>) -> Value {
    match error {
        None => Value::Null,
        Some(error) => Value::String(error.clone()),
    }
}

/// `inspect/1` of a v1 reason: `:atom`, or the text as is.
pub fn inspect(reason: &str) -> String {
    if !reason.is_empty() && reason.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
        format!(":{reason}")
    } else {
        reason.to_string()
    }
}

/// `DateTime.to_iso8601/1` of a `DateTime.utc_now/0`: microseconds.
pub fn iso8601(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

/// `Id.generate/0`.
pub fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[cfg(test)]
pub mod fake {
    //! v1's test drivers: `Audio` over the test audio driver, and
    //! `GuideLight.Driver.Test`.

    use super::*;
    use std::cell::Cell;
    use std::sync::Mutex;

    /// `RobineWake.Audio` with a driver that always works: one session at a
    /// time, `stale_session` for the others.
    #[derive(Default)]
    pub struct FakeSpeaker {
        pub state: Mutex<SpeakerState>,
    }

    #[derive(Default, Clone, Debug)]
    pub struct SpeakerState {
        pub active_session: Option<String>,
        pub gain: i64,
        /// `{:play, session, sound}` and the others, oldest first.
        pub commands: Vec<(String, String, String)>,
        pub fail_play: Option<String>,
    }

    impl FakeSpeaker {
        pub fn snapshot(&self) -> SpeakerState {
            self.state.lock().unwrap().clone()
        }

        pub fn played(&self, sound: &str) -> bool {
            self.snapshot().commands.iter().any(|(op, _, s)| op == "play" && s == sound)
        }
    }

    impl Speaker for FakeSpeaker {
        fn play(&self, session_id: &str, sound_id: &str) -> Result<(), String> {
            let mut state = self.state.lock().unwrap();
            if state.active_session.as_deref().is_some_and(|active| active != session_id) {
                return Err("stale_session".into());
            }
            if let Some(reason) = state.fail_play.clone() {
                return Err(reason);
            }
            state.active_session = Some(session_id.into());
            state.gain = 0;
            state.commands.push(("play".into(), session_id.into(), sound_id.into()));
            Ok(())
        }

        fn set_gain(&self, session_id: &str, gain: i64) -> Result<(), String> {
            let mut state = self.state.lock().unwrap();
            if state.active_session.as_deref() != Some(session_id) {
                return Err("stale_session".into());
            }
            state.gain = gain;
            state.commands.push(("gain".into(), session_id.into(), gain.to_string()));
            Ok(())
        }

        fn stop(&self, session_id: &str) {
            let mut state = self.state.lock().unwrap();
            if state.active_session.as_deref() == Some(session_id) {
                state.active_session = None;
                state.gain = 0;
                state.commands.push(("stop".into(), session_id.into(), String::new()));
            }
        }
    }

    /// `GuideLight.Driver.Test`: records the programs, answers `result`.
    #[derive(Default)]
    pub struct FakeLight {
        pub requests: Mutex<Vec<Value>>,
        pub result: Mutex<Option<String>>,
    }

    impl FakeLight {
        pub fn requests(&self) -> Vec<Value> {
            self.requests.lock().unwrap().clone()
        }

        pub fn fail(&self, reason: Option<&str>) {
            *self.result.lock().unwrap() = reason.map(String::from);
        }
    }

    impl Light for FakeLight {
        fn program(&self, body: Value) -> Result<Value, String> {
            self.requests.lock().unwrap().push(body.clone());
            match self.result.lock().unwrap().clone() {
                Some(reason) => Err(reason),
                None => Ok(serde_json::json!({ "program": body["program"] })),
            }
        }

        fn start_program(&self, body: Value) {
            let _ = self.program(body);
        }
    }

    /// A clock the test moves.
    pub struct FakeTime {
        pub monotonic: Cell<u64>,
    }

    impl Default for FakeTime {
        fn default() -> Self {
            FakeTime { monotonic: Cell::new(1_000_000) }
        }
    }

    impl FakeTime {
        pub fn advance(&self, ms: u64) {
            self.monotonic.set(self.monotonic.get() + ms);
        }
    }

    impl Time for FakeTime {
        fn monotonic_ms(&self) -> u64 {
            self.monotonic.get()
        }

        fn now(&self) -> DateTime<Utc> {
            Utc::now()
        }
    }

    pub fn env<'a>(speaker: &'a FakeSpeaker, light: &'a dyn Light, log: &'a EventLog, time: &'a FakeTime) -> Env<'a> {
        Env { speaker, light, log, time, fade_step: Duration::ZERO, events: Vec::new() }
    }
}
