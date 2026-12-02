//! The light of the room: the LED strip on the ESP32, or the light that took
//! its place (ACC-005, a Matter dimmer once paired).
//!
//! The wake session, the breathing and the light ambience all reach the light
//! through here, so that they follow whichever one is in place. With no other
//! light, every program goes to the strip as it did before.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::guide_light::GuideLight;
use crate::speaker::Light;

/// A light that takes the strip's place once it is set up.
pub trait Substitute: Light + Send + Sync {
    /// Whether it took the strip's place: the strip is no longer driven.
    fn in_place(&self) -> bool;
    /// `light.get`.
    fn get(&self) -> Result<Value, String>;
    /// Why it cannot be reached, while it cannot.
    fn failure(&self) -> Option<Value>;
}

/// An outage of the light in place: the event to log once, and its reason.
#[derive(Debug, PartialEq)]
pub struct Failure {
    pub code: &'static str,
    pub source: &'static str,
    pub reason: Value,
}

pub struct RoomLight {
    strip: Option<Arc<GuideLight>>,
    substitute: Option<Arc<dyn Substitute>>,
}

impl RoomLight {
    pub fn new(strip: Option<Arc<GuideLight>>) -> Self {
        RoomLight { strip, substitute: None }
    }

    /// No light at all.
    #[cfg(test)]
    pub fn none() -> Self {
        RoomLight::new(None)
    }

    /// The light that takes the strip's place while it is `in_place`.
    pub fn with_substitute(mut self, substitute: Arc<dyn Substitute>) -> Self {
        self.substitute = Some(substitute);
        self
    }

    fn substitute(&self) -> Option<&Arc<dyn Substitute>> {
        self.substitute.as_ref().filter(|substitute| substitute.in_place())
    }

    /// Whether the light operations can be offered at all.
    pub fn available(&self) -> bool {
        self.strip.is_some() || self.substitute().is_some()
    }

    /// `light.get`, from the light in place.
    pub fn get(&self) -> Result<Value, String> {
        match (self.substitute(), &self.strip) {
            (Some(substitute), _) => substitute.get(),
            (None, Some(strip)) => strip.request_blocking("light.get", json!({})),
            (None, None) => Err("capability_unavailable".into()),
        }
    }

    /// The outage of the light in place, if it is failing.
    pub fn failure(&self) -> Option<Failure> {
        if let Some(substitute) = self.substitute() {
            return substitute.failure().map(|reason| Failure {
                code: "matter_light_failed",
                source: "matter_light",
                reason,
            });
        }
        let last_error = self.strip.as_ref()?.status()["last_error"].take();
        (!last_error.is_null()).then_some(Failure {
            code: "guide_light_failed",
            source: "guide_light",
            reason: last_error,
        })
    }

    /// The strip goes dark: another light took its place.
    pub fn strip_off(&self) {
        if let Some(strip) = &self.strip {
            Light::start_program(&**strip, json!({ "program": "off" }));
        }
    }

    /// `GuideLight.status/0`, for the health report.
    pub fn strip_status(&self) -> Option<Value> {
        self.strip.as_ref().map(|strip| strip.status())
    }
}

impl Light for RoomLight {
    fn program(&self, body: Value) -> Result<Value, String> {
        match (self.substitute(), &self.strip) {
            (Some(substitute), _) => substitute.program(body),
            (None, Some(strip)) => Light::program(&**strip, body),
            (None, None) => Err("capability_unavailable".into()),
        }
    }

    fn start_program(&self, body: Value) {
        match (self.substitute(), &self.strip) {
            (Some(substitute), _) => substitute.start_program(body),
            (None, Some(strip)) => Light::start_program(&**strip, body),
            (None, None) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guide_light::Link;
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::Instant;

    /// An ESP32 that answers every request and keeps what it was sent.
    struct Esp {
        sent: Arc<Mutex<Vec<Value>>>,
        answer: Option<String>,
    }

    impl Link for Esp {
        fn flush_input(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn write_line(&mut self, line: &str) -> io::Result<()> {
            let request: Value = serde_json::from_str(line).unwrap();
            self.answer = Some(json!({ "id": request["id"], "status": "ok", "body": { "light": "strip" } }).to_string());
            self.sent.lock().unwrap().push(json!({ "op": request["op"], "body": request["body"] }));
            Ok(())
        }

        fn read_line(&mut self, _deadline: Instant) -> io::Result<Option<String>> {
            Ok(self.answer.take())
        }
    }

    fn strip() -> (Arc<GuideLight>, Arc<Mutex<Vec<Value>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = sent.clone();
        let light = GuideLight::with_opener(
            "fake".into(),
            Box::new(move || Ok(Box::new(Esp { sent: log.clone(), answer: None }) as Box<dyn Link>)),
        );
        (light, sent)
    }

    #[derive(Default)]
    struct Dimmer {
        paired: AtomicBool,
        programs: Mutex<Vec<Value>>,
        failure: Mutex<Option<Value>>,
    }

    impl Light for Dimmer {
        fn program(&self, body: Value) -> Result<Value, String> {
            self.programs.lock().unwrap().push(body);
            Ok(json!({ "light": "dimmer" }))
        }

        fn start_program(&self, body: Value) {
            self.programs.lock().unwrap().push(body);
        }
    }

    impl Substitute for Dimmer {
        fn in_place(&self) -> bool {
            self.paired.load(Ordering::Relaxed)
        }

        fn get(&self) -> Result<Value, String> {
            Ok(json!({ "light": "dimmer" }))
        }

        fn failure(&self) -> Option<Value> {
            self.failure.lock().unwrap().clone()
        }
    }

    #[test]
    fn without_a_light_nothing_is_offered() {
        let light = RoomLight::none();
        assert!(!light.available());
        assert_eq!(light.program(json!({ "program": "off" })), Err("capability_unavailable".into()));
        assert_eq!(light.get(), Err("capability_unavailable".into()));
        assert_eq!(light.failure(), None);
        light.start_program(json!({ "program": "off" }));
    }

    #[test]
    fn the_strip_gets_every_program_as_before() {
        let (strip, sent) = strip();
        let light = RoomLight::new(Some(strip)).with_substitute(Arc::new(Dimmer::default()));
        assert!(light.available());

        let dawn = json!({ "program": "dawn", "duration_ms": 60_000 });
        assert_eq!(light.program(dawn.clone()), Ok(json!({ "light": "strip" })));
        light.start_program(json!({ "program": "off" }));
        assert_eq!(light.get(), Ok(json!({ "light": "strip" })));

        assert_eq!(
            *sent.lock().unwrap(),
            vec![
                json!({ "op": "light.program", "body": dawn }),
                json!({ "op": "light.program", "body": { "program": "off" } }),
                json!({ "op": "light.get", "body": {} }),
            ]
        );
    }

    #[test]
    fn a_light_in_place_takes_every_program_from_the_strip() {
        let (strip, sent) = strip();
        let dimmer = Arc::new(Dimmer::default());
        let light = RoomLight::new(Some(strip)).with_substitute(dimmer.clone());

        dimmer.paired.store(true, Ordering::Relaxed);
        let sunset = json!({ "program": "sunset", "duration_ms": 60_000 });
        assert_eq!(light.program(sunset.clone()), Ok(json!({ "light": "dimmer" })));
        light.start_program(json!({ "program": "off" }));
        assert_eq!(light.get(), Ok(json!({ "light": "dimmer" })));
        assert_eq!(*dimmer.programs.lock().unwrap(), vec![sunset, json!({ "program": "off" })]);
        assert!(sent.lock().unwrap().is_empty(), "the strip is no longer driven");

        // Unpaired, the strip is the light again.
        dimmer.paired.store(false, Ordering::Relaxed);
        assert_eq!(light.get(), Ok(json!({ "light": "strip" })));
    }

    #[test]
    fn a_light_in_place_is_enough_without_a_strip() {
        let dimmer = Arc::new(Dimmer::default());
        let light = RoomLight::none().with_substitute(dimmer.clone());
        assert!(!light.available());
        dimmer.paired.store(true, Ordering::Relaxed);
        assert!(light.available());
    }

    #[test]
    fn the_outage_reported_is_the_one_of_the_light_in_place() {
        let dimmer = Arc::new(Dimmer::default());
        let light = RoomLight::none().with_substitute(dimmer.clone());
        *dimmer.failure.lock().unwrap() = Some(json!("unreachable"));
        assert_eq!(light.failure(), None, "not in place: its outage is nobody's");

        dimmer.paired.store(true, Ordering::Relaxed);
        assert_eq!(
            light.failure(),
            Some(Failure { code: "matter_light_failed", source: "matter_light", reason: json!("unreachable") })
        );
    }
}
