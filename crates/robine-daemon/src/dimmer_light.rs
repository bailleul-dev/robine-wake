//! The Matter dimmer as the light of the room (ACC-005).
//!
//! Once paired, the dimmer takes the strip's place: the light programs come
//! here, are turned into Level Control commands under the ceiling of each
//! ([`crate::dimmer_program`]) and are sent as their time comes, from a
//! thread of its own. Nothing here waits for the dimmer: a program is
//! accepted at once, and a dimmer that does not answer is caught up with when
//! it comes back.

use std::net::SocketAddrV6;
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use robine_api::{parse_program, LightScene};
use serde_json::{json, Map, Value};

use crate::dimmer_program::{LevelCommand, Range, Runner};
use crate::dimmer_settings::Config;
use crate::room_light::Substitute;
use crate::speaker::Light;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Unpaired,
    /// Paired, not reached yet since the start.
    Connecting,
    Up,
    Down,
}

impl Link {
    fn as_str(self) -> &'static str {
        match self {
            Link::Unpaired => "unpaired",
            Link::Connecting => "connecting",
            Link::Up => "up",
            Link::Down => "down",
        }
    }
}

/// What the Matter stack says of the dimmer.
#[derive(Clone, Debug, PartialEq)]
pub struct DriverStatus {
    pub link: Link,
    /// `MinLevel` and `MaxLevel` of the dimmer, when it gave them.
    pub min_level: Option<u8>,
    pub max_level: Option<u8>,
    /// The dimmer, as the state shows it.
    pub device: Value,
    /// Level of the last command it acknowledged, 0 once off.
    pub level: Option<u8>,
    /// The level it was last read at, as long as nothing was sent since:
    /// where something else than this side left it.
    pub found: Option<u8>,
    /// The pairing in progress or how the last one ended.
    pub pairing: Value,
    pub pairing_active: bool,
    /// The opening to a second controller, while its time lasts.
    pub share: Value,
    pub last_error: Option<String>,
}

pub struct PairRequest {
    pub code: String,
    /// `auto`, `ble` or `ip`.
    pub transport: &'static str,
    /// SSID and passphrase, for a dimmer that is not on the network yet.
    pub wifi: Option<(String, String)>,
    pub address: Option<SocketAddrV6>,
    pub endpoint: u16,
}

/// The Matter controller, as the light needs it.
pub trait Driver: Send + Sync {
    fn status(&self) -> DriverStatus;
    /// Never blocks; the latest command wins.
    fn send(&self, command: LevelCommand);
    /// The level the dimmer turns on at from its own switch. Never blocks;
    /// written once, and again whenever it changes or the link comes back.
    fn set_on_level(&self, level: u8);
    fn pair(&self, request: PairRequest) -> Result<(), &'static str>;
    fn cancel_pairing(&self);
    fn unpair(&self) -> Result<(), &'static str>;
    /// Opens the dimmer to a second controller; the code shows in the
    /// status. Never blocks.
    fn share(&self) -> Result<(), &'static str>;
    /// How a dimmer can be reached for its pairing: `ip`, `ble`.
    fn transports(&self) -> Vec<&'static str>;
}

/// What the host is told of, from the Matter thread or the caller's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DimmerEvent {
    Changed,
    Paired,
    Removed,
    PairingFailed(&'static str),
}

/// How long `light.dimmer.test` holds its level.
const TEST_MS: u64 = 10_000;
/// How long a level tried for the calibration is held: time to look at it.
const CALIBRATION_MS: u64 = 120_000;
/// A lamp told to light up below what it needs is first given that, this long.
const KICK_MS: u64 = 800;
/// A lamp tried from dark stays off this long first.
const DARK_MS: u64 = 2_000;
/// `test_until` of a level set by hand: held until a program replaces it.
const HELD: u64 = u64::MAX;
/// How often the level of the switch is looked at again: the evening starts
/// and ends within this.
const SWITCH_EVERY: Duration = Duration::from_secs(60);

struct State {
    runner: Runner,
    config: Config,
    /// A level is being tried until then, or set by hand ([`HELD`]).
    test_until: Option<u64>,
    /// The share set by hand with `light.dimmer.set`, 0 for off.
    manual_percent: Option<u8>,
    /// The command that follows the one just sent, and when.
    follow: Option<(u64, LevelCommand)>,
    /// Something changed: the thread must look again.
    kicked: bool,
}

pub struct DimmerLight {
    driver: Box<dyn Driver>,
    state: Mutex<State>,
    wake: Condvar,
    started: Instant,
    on_event: OnceLock<Box<dyn Fn(DimmerEvent) + Send + Sync>>,
}

impl DimmerLight {
    /// `driver` is given the function to call as things happen to the dimmer.
    pub fn start(
        config: Config,
        driver: impl FnOnce(Arc<dyn Fn(DimmerEvent) + Send + Sync>) -> Box<dyn Driver>,
    ) -> Arc<DimmerLight> {
        let light = Arc::new_cyclic(|light: &Weak<DimmerLight>| {
            let light = light.clone();
            let notify: Arc<dyn Fn(DimmerEvent) + Send + Sync> = Arc::new(move |event| {
                if let Some(light) = light.upgrade() {
                    light.event(event);
                }
            });
            DimmerLight {
                driver: driver(notify),
                state: Mutex::new(State { runner: Runner::default(), config, test_until: None, manual_percent: None, follow: None, kicked: false }),
                wake: Condvar::new(),
                started: Instant::now(),
                on_event: OnceLock::new(),
            }
        });
        let runner = light.clone();
        std::thread::Builder::new()
            .name("dimmer".into())
            .spawn(move || loop {
                runner.step();
            })
            .expect("cannot start the dimmer thread");
        light
    }

    /// Who is told of pairings and of changes of the status. Called from
    /// other threads, sometimes within a command: it must not block.
    pub fn on_event(&self, listener: Box<dyn Fn(DimmerEvent) + Send + Sync>) {
        let _ = self.on_event.set(listener);
    }

    fn event(&self, event: DimmerEvent) {
        if event == DimmerEvent::Removed {
            self.state.lock().unwrap().runner = Runner::default();
        }
        self.kick();
        if let Some(listener) = self.on_event.get() {
            listener(event);
        }
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn kick(&self) {
        self.state.lock().unwrap().kicked = true;
        self.wake.notify_all();
    }

    /// Sends what is due, then sleeps until the next command is.
    fn step(&self) {
        let status = self.driver.status();
        let mut state = self.state.lock().unwrap();
        let now = self.now_ms();
        if status.link != Link::Unpaired {
            let range = Range::of(status.min_level, status.max_level, &state.config);
            let percent = state.config.switch_percent(chrono::Utc::now());
            self.driver.set_on_level(range.switch_level(percent));
        }
        match state.follow {
            _ if status.link != Link::Up => state.follow = None,
            Some((at, command)) if now >= at => {
                state.follow = None;
                self.driver.send(command);
            }
            _ => {}
        }
        let wake = match (status.link, state.test_until) {
            (Link::Unpaired, _) => {
                state.runner = Runner::default();
                state.test_until = None;
                state.manual_percent = None;
                state.follow = None;
                None
            }
            (_, Some(HELD)) => None,
            (_, Some(until)) if now < until => Some(until),
            (_, Some(_)) => {
                state.test_until = None;
                state.runner.resync();
                Some(now)
            }
            (link, None) => {
                let range = Range::of(status.min_level, status.max_level, &state.config);
                let config = state.config;
                let (command, wake) = state.runner.next(now, link == Link::Up, range, &config);
                if let Some(command) = command {
                    self.drive(&mut state, status.level, range, command);
                }
                wake
            }
        };
        self.light_up_if_left_dark(&mut state);
        let wake = [wake, state.follow.map(|(at, _)| at)].into_iter().flatten().min();
        if !state.kicked {
            let sleep = wake.map_or(Duration::from_secs(3_600), |wake| Duration::from_millis(wake.saturating_sub(now)));
            let sleep = if status.link == Link::Unpaired { sleep } else { sleep.min(SWITCH_EVERY) };
            if !sleep.is_zero() {
                state = self.wake.wait_timeout(state, sleep).unwrap().0;
            }
        }
        state.kicked = false;
    }

    /// The dimmer's own switch, held down, goes below the lowest level that
    /// lights the lamp: on, and dark. A lamp found there is brought up to the
    /// level its switch turns it on at: its faintest light does not show by
    /// day.
    fn light_up_if_left_dark(&self, state: &mut State) {
        // A program, a level being looked at or a command on its way decide.
        if !matches!(state.test_until, None | Some(HELD)) || !state.runner.idle() || state.follow.is_some() {
            return;
        }
        // Only the calibration says which levels are dark.
        if state.config.min_level.is_none() {
            return;
        }
        // Read under the lock, under which everything is sent.
        let status = self.driver.status();
        let range = Range::of(status.min_level, status.max_level, &state.config);
        if status.link == Link::Up && status.found.is_some_and(|level| (1..=range.floor).contains(&level)) {
            state.manual_percent = None;
            let level = range.switch_level(state.config.switch_percent(chrono::Utc::now()));
            self.drive(state, status.level, range, LevelCommand::Move { level, transition_ds: 5 });
        }
    }

    /// Sends `command`, lighting the lamp first when it is dark and told to
    /// go below what it needs to light up. `level` is where it is.
    fn drive(&self, state: &mut State, level: Option<u8>, range: Range, command: LevelCommand) {
        let LevelCommand::Move { level: target, .. } = command else {
            state.follow = None;
            self.driver.send(command);
            return;
        };
        // Still lighting up: only where it goes next changes.
        if let Some((at, LevelCommand::Move { .. })) = state.follow {
            state.follow = Some((at, command));
            return;
        }
        state.follow = None;
        let dark = level.is_none_or(|level| level <= range.floor);
        match range.start {
            Some(start) if dark && target < start => {
                self.driver.send(LevelCommand::Move { level: start, transition_ds: 0 });
                state.follow = Some((self.now_ms() + KICK_MS, command));
            }
            _ => self.driver.send(command),
        }
    }

    pub fn set_config(&self, config: Config) {
        self.state.lock().unwrap().config = config;
        self.kick();
    }

    pub fn paired(&self) -> bool {
        self.driver.status().link != Link::Unpaired
    }

    pub fn pairing(&self) -> bool {
        self.driver.status().pairing_active
    }

    /// Whether the dimmer still has something to be told soon: the radios
    /// must stay up for it.
    pub fn busy(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.test_until.is_some_and(|until| until != HELD) || state.runner.busy(self.now_ms())
    }

    /// `light_dimmer` of the state, `settings` apart.
    pub fn dto(&self) -> Map<String, Value> {
        let status = self.driver.status();
        let mut dto = Map::new();
        dto.insert("paired".into(), json!(status.link != Link::Unpaired));
        dto.insert("link".into(), json!(status.link.as_str()));
        dto.insert("transports".into(), json!(self.driver.transports()));
        dto.insert("pairing".into(), status.pairing);
        dto.insert("share".into(), status.share);
        dto.insert("device".into(), status.device);
        dto.insert("level".into(), json!(status.level));
        let state = self.state.lock().unwrap();
        dto.insert("manual_percent".into(), json!(state.manual_percent));
        // How bright the lamp is, on its own curve. Where it says it is wins
        // over what was asked by hand: it may have been switched at the wall.
        let range = Range::of(status.min_level, status.max_level, &state.config);
        let percent = match (status.level, state.manual_percent) {
            (Some(0), _) => Some(0),
            (Some(level), Some(manual)) if manual > 0 && [range.level(1.0, manual), range.switch_level(manual)].contains(&level) => {
                Some(manual)
            }
            (Some(level), _) => Some(range.percent(level)),
            (None, manual) => manual,
        };
        dto.insert("percent".into(), json!(percent));
        dto.insert("switch_percent".into(), json!(state.config.switch_percent(chrono::Utc::now())));
        drop(state);
        dto
    }

    /// `matter_light` of the health report.
    pub fn health(&self) -> Value {
        let status = self.driver.status();
        json!({
            "state": match status.link {
                Link::Unpaired => "unpaired",
                Link::Connecting => "connecting",
                Link::Up => "available",
                Link::Down => "unreachable",
            },
            "level": status.level,
            "last_error": status.last_error,
        })
    }

    /// `light.dimmer.pair`: answers at once, the pairing shows in the state.
    pub fn pair(&self, body: &Map<String, Value>, wake_active: bool) -> Result<(), &'static str> {
        let code = body.get("code").and_then(Value::as_str).ok_or("invalid_body")?;
        let transport = match body.get("transport").map(|transport| transport.as_str()) {
            None | Some(Some("auto")) => "auto",
            Some(Some("ble")) => "ble",
            Some(Some("ip")) => "ip",
            Some(_) => return Err("invalid_body"),
        };
        let wifi = match body.get("wifi") {
            None | Some(Value::Null) => None,
            Some(wifi) => match (wifi.get("ssid").and_then(Value::as_str), wifi.get("passphrase").and_then(Value::as_str)) {
                (Some(ssid), Some(passphrase)) if !ssid.is_empty() && ssid.len() <= 32 => {
                    Some((ssid.to_string(), passphrase.to_string()))
                }
                _ => return Err("invalid_body"),
            },
        };
        let address = match body.get("address") {
            None | Some(Value::Null) => None,
            Some(address) => Some(address.as_str().and_then(|text| text.parse().ok()).ok_or("invalid_body")?),
        };
        let endpoint = match body.get("endpoint") {
            None | Some(Value::Null) => 1,
            Some(endpoint) => endpoint
                .as_u64()
                .filter(|endpoint| (1..=65_534).contains(endpoint))
                .ok_or("invalid_body")? as u16,
        };
        if wake_active {
            return Err("wake_session_active");
        }
        self.driver.pair(PairRequest { code: code.to_string(), transport, wifi, address, endpoint })
    }

    pub fn cancel_pairing(&self) {
        self.driver.cancel_pairing();
    }

    /// `light.dimmer.remove`: the strip is the light again.
    pub fn remove(&self) -> Result<(), &'static str> {
        self.driver.unpair()
    }

    /// `light.dimmer.share`: another controller may pair with the dimmer.
    pub fn share(&self) -> Result<(), &'static str> {
        self.driver.share()
    }

    /// `light.dimmer.test`: a level to look at for a while. `percent` is a
    /// brightness of the calibrated lamp, whatever the ceilings, held a few
    /// seconds. `level` is a raw level of the dimmer, for the calibration:
    /// from dark with `from_off`, else after `kick` should the lamp be dark.
    pub fn test(&self, body: &Map<String, Value>) -> Result<(), &'static str> {
        if body.contains_key("level") {
            return self.try_level(body);
        }
        let percent = percent(body, 1)?;
        let until = self.now_ms() + TEST_MS;
        self.hold(percent, until, |state| state.manual_percent = None)
    }

    fn try_level(&self, body: &Map<String, Value>) -> Result<(), &'static str> {
        let raw = |value: &Value| value.as_u64().filter(|level| (1..=254).contains(level)).map(|level| level as u8);
        let level = body.get("level").and_then(raw).ok_or("invalid_body")?;
        let kick = match body.get("kick") {
            None | Some(Value::Null) => None,
            Some(kick) => Some(raw(kick).ok_or("invalid_body")?),
        };
        let from_off = match body.get("from_off") {
            None => false,
            Some(from_off) => from_off.as_bool().ok_or("invalid_body")?,
        };
        let status = self.reachable()?;
        // The calibration being replaced plays no part.
        let range = Range { start: kick, floor: 0, curve: None, max: status.max_level.unwrap_or(Range::FULL.max) };
        let mut state = self.state.lock().unwrap();
        let now = self.now_ms();
        state.follow = None;
        if from_off {
            self.driver.send(LevelCommand::Off);
            state.follow = Some((now + DARK_MS, LevelCommand::Move { level, transition_ds: 0 }));
        } else {
            self.drive(&mut state, status.level, range, LevelCommand::Move { level, transition_ds: 3 });
        }
        state.test_until = Some(now + CALIBRATION_MS);
        state.manual_percent = None;
        state.kicked = true;
        self.wake.notify_all();
        Ok(())
    }

    fn reachable(&self) -> Result<DriverStatus, &'static str> {
        let status = self.driver.status();
        match status.link {
            Link::Unpaired => Err("dimmer_not_paired"),
            Link::Up => Ok(status),
            Link::Connecting | Link::Down => Err("light_unavailable"),
        }
    }

    /// `light.dimmer.set`: a level set by hand, as a share of everything the
    /// dimmer can do (0 turns it off). The program in progress stops; the
    /// level stays until the next program.
    pub fn set(&self, body: &Map<String, Value>) -> Result<(), &'static str> {
        if body.get("on") == Some(&Value::Bool(true)) {
            return self.switch_on();
        }
        let percent = percent(body, 0)?;
        self.hold(percent, HELD, |state| {
            state.runner = Runner::default();
            state.manual_percent = Some(percent);
        })
    }

    /// `light.dimmer.set` with `on`: as with the dimmer's own switch, the lamp
    /// turns on at the level of the hour.
    fn switch_on(&self) -> Result<(), &'static str> {
        let status = self.reachable()?;
        let mut state = self.state.lock().unwrap();
        let percent = state.config.switch_percent(chrono::Utc::now());
        let range = Range::of(status.min_level, status.max_level, &state.config);
        let lit = range.switch_level(percent);
        // Written first, should the hour have just turned.
        self.driver.set_on_level(lit);
        // The level, not `On`: that does nothing to a dimmer already on, even
        // at a level where the lamp is dark.
        self.driver.send(LevelCommand::Move { level: lit, transition_ds: 0 });
        // Dimmer than what lights it: down once it is lit.
        let target = range.level(1.0, percent);
        state.follow = (target < lit)
            .then(|| (self.now_ms() + KICK_MS, LevelCommand::Move { level: target, transition_ds: 5 }));
        state.runner = Runner::default();
        state.test_until = Some(HELD);
        state.manual_percent = Some(percent);
        state.kicked = true;
        self.wake.notify_all();
        Ok(())
    }

    fn hold(&self, percent: u8, until: u64, then: impl FnOnce(&mut State)) -> Result<(), &'static str> {
        let status = self.reachable()?;
        let mut state = self.state.lock().unwrap();
        let range = Range::of(status.min_level, status.max_level, &state.config);
        let command = match percent {
            0 => LevelCommand::Off,
            percent => LevelCommand::Move { level: range.level(1.0, percent), transition_ds: 5 },
        };
        // What was to follow belonged to what this replaces.
        state.follow = None;
        self.drive(&mut state, status.level, range, command);
        state.test_until = Some(until);
        then(&mut state);
        state.kicked = true;
        self.wake.notify_all();
        Ok(())
    }

    fn play(&self, body: &Value) -> Result<(), String> {
        let body = body.as_object().ok_or("rejected:invalid_body")?;
        let scene = parse_program(body, self.now_ms()).map_err(|code| format!("rejected:{code}"))?;
        let mut state = self.state.lock().unwrap();
        state.test_until = None;
        state.manual_percent = None;
        state.follow = None;
        state.runner.start(scene);
        state.kicked = true;
        self.wake.notify_all();
        Ok(())
    }
}

fn percent(body: &Map<String, Value>, min: u64) -> Result<u8, &'static str> {
    body.get("percent")
        .and_then(Value::as_u64)
        .filter(|percent| (min..=100).contains(percent))
        .map(|percent| percent as u8)
        .ok_or("invalid_body")
}

impl Light for DimmerLight {
    /// A program asked for by someone who waits for the answer: refused when
    /// the dimmer cannot be reached, as the strip's is.
    fn program(&self, body: Value) -> Result<Value, String> {
        if self.driver.status().link != Link::Up {
            // Still validated: a wrong program is a wrong program.
            let body = body.as_object().ok_or("rejected:invalid_body")?;
            parse_program(body, self.now_ms()).map_err(|code| format!("rejected:{code}"))?;
            return Err("light_unavailable".into());
        }
        self.play(&body)?;
        Substitute::get(self)
    }

    /// The wake session's dawn: always taken, and caught up with if the
    /// dimmer comes back while it lasts.
    fn start_program(&self, body: Value) {
        let _ = self.play(&body);
    }
}

impl Substitute for DimmerLight {
    fn in_place(&self) -> bool {
        self.paired()
    }

    fn get(&self) -> Result<Value, String> {
        let status = self.driver.status();
        let state = self.state.lock().unwrap();
        // The fields of the strip's `light.get` that a dimmer has: the
        // program and where it is, no pixels.
        let scene = state.runner.scene();
        let progress = scene.and_then(|scene| scene.progress(self.now_ms()));
        Ok(json!({
            "name": "dimmer",
            "program": scene.and_then(|scene| scene.program()),
            "cadence": match scene {
                Some(LightScene::Breathing(breathing)) => Some(breathing.cadence.text()),
                _ => None,
            },
            "elapsed_ms": progress.map(|(elapsed, duration)| elapsed.min(duration)),
            "duration_ms": progress.map(|(_, duration)| duration),
            "level": status.level,
            "link": status.link.as_str(),
        }))
    }

    fn failure(&self) -> Option<Value> {
        let status = self.driver.status();
        (status.link == Link::Down).then(|| json!(status.last_error.unwrap_or_else(|| "unreachable".into())))
    }
}

/// `light_dimmer` of the state when this build drives no dimmer.
pub fn absent_dto() -> Map<String, Value> {
    let mut dto = Map::new();
    dto.insert("paired".into(), json!(false));
    dto.insert("link".into(), json!("unpaired"));
    dto.insert("transports".into(), json!([]));
    dto.insert("pairing".into(), Value::Null);
    dto.insert("share".into(), Value::Null);
    dto.insert("device".into(), Value::Null);
    dto.insert("level".into(), Value::Null);
    dto
}

#[cfg(test)]
pub mod fake {
    use super::*;

    /// A dimmer that keeps what it is sent.
    pub struct FakeDriver {
        pub status: Mutex<DriverStatus>,
        pub sent: Mutex<Vec<LevelCommand>>,
        pub on_level: Mutex<Option<u8>>,
        pub pairs: Mutex<Vec<(String, &'static str, Option<(String, String)>)>>,
        pub notify: Arc<dyn Fn(DimmerEvent) + Send + Sync>,
    }

    impl FakeDriver {
        pub fn new(link: Link, notify: Arc<dyn Fn(DimmerEvent) + Send + Sync>) -> Arc<FakeDriver> {
            Arc::new(FakeDriver {
                status: Mutex::new(DriverStatus {
                    link,
                    min_level: None,
                    max_level: None,
                    device: if link == Link::Unpaired { Value::Null } else { json!({ "endpoint": 1 }) },
                    level: None,
                    found: None,
                    pairing: Value::Null,
                    pairing_active: false,
                    share: Value::Null,
                    last_error: None,
                }),
                sent: Mutex::new(Vec::new()),
                on_level: Mutex::new(None),
                pairs: Mutex::new(Vec::new()),
                notify,
            })
        }

        /// The dimmer read where this side did not put it.
        pub fn read_at(&self, level: u8) {
            {
                let mut status = self.status.lock().unwrap();
                status.level = Some(level);
                status.found = Some(level);
            }
            (self.notify)(DimmerEvent::Changed);
        }

        pub fn set_link(&self, link: Link) {
            self.status.lock().unwrap().link = link;
            (self.notify)(DimmerEvent::Changed);
        }
    }

    impl Driver for Arc<FakeDriver> {
        fn status(&self) -> DriverStatus {
            self.status.lock().unwrap().clone()
        }

        fn send(&self, command: LevelCommand) {
            self.sent.lock().unwrap().push(command);
            let mut status = self.status.lock().unwrap();
            status.found = None;
            status.level = match command {
                LevelCommand::Move { level, .. } => Some(level),
                LevelCommand::Off => Some(0),
            };
        }

        fn set_on_level(&self, level: u8) {
            *self.on_level.lock().unwrap() = Some(level);
        }

        fn pair(&self, request: PairRequest) -> Result<(), &'static str> {
            if self.status.lock().unwrap().link != Link::Unpaired {
                return Err("dimmer_already_paired");
            }
            if request.code != "3497-011-2332" {
                return Err("invalid_setup_code");
            }
            self.pairs.lock().unwrap().push((request.code, request.transport, request.wifi));
            {
                let mut status = self.status.lock().unwrap();
                status.link = Link::Up;
                status.device = json!({ "endpoint": request.endpoint });
                status.pairing = json!({ "stage": "done", "error": null });
            }
            (self.notify)(DimmerEvent::Paired);
            Ok(())
        }

        fn cancel_pairing(&self) {}

        fn unpair(&self) -> Result<(), &'static str> {
            {
                let mut status = self.status.lock().unwrap();
                if status.link == Link::Unpaired {
                    return Err("dimmer_not_paired");
                }
                status.link = Link::Unpaired;
                status.device = Value::Null;
                status.level = None;
            }
            (self.notify)(DimmerEvent::Removed);
            Ok(())
        }

        fn share(&self) -> Result<(), &'static str> {
            {
                let mut status = self.status.lock().unwrap();
                if status.link == Link::Unpaired {
                    return Err("dimmer_not_paired");
                }
                status.share = json!({ "code": "3497-011-2332", "stage": "open" });
            }
            (self.notify)(DimmerEvent::Changed);
            Ok(())
        }

        fn transports(&self) -> Vec<&'static str> {
            vec!["ip", "ble"]
        }
    }

    /// A dimmer light over a fake dimmer in the given state.
    pub fn light(link: Link) -> (Arc<DimmerLight>, Arc<FakeDriver>) {
        let mut fake = None;
        let light = DimmerLight::start(crate::dimmer_settings::config(None), |notify| {
            let driver = FakeDriver::new(link, notify);
            fake = Some(driver.clone());
            Box::new(driver)
        });
        (light, fake.unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::fake::light;
    use super::*;

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn body(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn a_program_reaches_the_dimmer_under_its_ceiling() {
        let (light, dimmer) = light(Link::Up);
        let reply = light.program(json!({ "program": "sunset", "duration_ms": 600_000 })).unwrap();
        assert_eq!(reply["program"], "sunset");
        assert_eq!(reply["duration_ms"], 600_000);
        assert_eq!(reply["cadence"], Value::Null);
        wait_for("the first move", || !dimmer.sent.lock().unwrap().is_empty());
        let ceiling = Range::FULL.ceiling(30);
        assert_eq!(dimmer.sent.lock().unwrap()[0], LevelCommand::Move { level: ceiling, transition_ds: 10 });
        assert!(light.busy());

        light.program(json!({ "program": "off" })).unwrap();
        wait_for("off", || dimmer.sent.lock().unwrap().last() == Some(&LevelCommand::Off));
        wait_for("idle", || !light.busy());
    }

    #[test]
    fn a_wrong_program_is_refused_as_the_strip_refuses_it() {
        let (light, _) = light(Link::Up);
        assert_eq!(light.program(json!({ "program": "disco" })), Err("rejected:invalid_program".into()));
        assert_eq!(light.program(json!([])), Err("rejected:invalid_body".into()));
    }

    #[test]
    fn an_unreachable_dimmer_refuses_who_waits_and_catches_up_for_the_alarm() {
        let (light, dimmer) = light(Link::Down);
        assert_eq!(light.failure(), Some(json!("unreachable")));
        assert_eq!(
            light.program(json!({ "program": "sunset", "duration_ms": 600_000 })),
            Err("light_unavailable".into())
        );
        assert_eq!(light.program(json!({ "program": "disco" })), Err("rejected:invalid_program".into()));

        // The wake session does not ask: its dawn is taken.
        light.start_program(json!({ "program": "dawn", "duration_ms": 600_000 }));
        std::thread::sleep(Duration::from_millis(50));
        assert!(dimmer.sent.lock().unwrap().is_empty());

        dimmer.set_link(Link::Up);
        wait_for("the dawn once back", || !dimmer.sent.lock().unwrap().is_empty());
        assert!(matches!(dimmer.sent.lock().unwrap()[0], LevelCommand::Move { transition_ds: 10, .. }));
        assert_eq!(light.failure(), None);
    }

    #[test]
    fn a_level_is_tried_whatever_the_ceilings() {
        let (light, dimmer) = light(Link::Up);
        assert_eq!(light.test(&body(json!({ "percent": 0 }))), Err("invalid_body"));
        light.test(&body(json!({ "percent": 100 }))).unwrap();
        assert_eq!(*dimmer.sent.lock().unwrap(), vec![LevelCommand::Move { level: 254, transition_ds: 5 }]);
        assert!(light.busy());

        dimmer.set_link(Link::Down);
        assert_eq!(light.test(&body(json!({ "percent": 50 }))), Err("light_unavailable"));
    }

    #[test]
    fn the_dimmer_is_given_the_level_of_its_switch_and_turned_on_at_it() {
        let (light, dimmer) = light(Link::Up);
        let expected = |percent| Range::FULL.level(1.0, percent);
        let percent = crate::dimmer_settings::config(None).switch_percent(chrono::Utc::now());
        wait_for("the level of the switch", || *dimmer.on_level.lock().unwrap() == Some(expected(percent)));
        assert_eq!(light.dto()["switch_percent"], json!(percent));

        light.set(&body(json!({ "on": true }))).unwrap();
        assert_eq!(
            dimmer.sent.lock().unwrap().last(),
            Some(&LevelCommand::Move { level: expected(percent), transition_ds: 0 })
        );
        assert_eq!(light.dto()["manual_percent"], json!(percent));
        assert_eq!(dimmer.status().level, Some(expected(percent)));

        dimmer.set_link(Link::Down);
        assert_eq!(light.set(&body(json!({ "on": true }))), Err("light_unavailable"));
    }

    #[test]
    fn turning_on_lights_a_dimmer_left_on_in_the_dark() {
        let (light, dimmer) = light(Link::Up);
        dimmer.status.lock().unwrap().level = Some(1);

        light.set(&body(json!({ "on": true }))).unwrap();
        let percent = light.dto()["manual_percent"].as_u64().unwrap() as u8;
        assert_eq!(dimmer.status().level, Some(Range::FULL.switch_level(percent)));
    }

    fn calibrated(light: &DimmerLight) -> Config {
        let stored = crate::dimmer_settings::update(None, &body(json!({ "min_level": 62, "start_level": 63 }))).unwrap();
        let config = crate::dimmer_settings::config(Some(&stored));
        light.set_config(config);
        config
    }

    /// Whatever the thread had to do about the last change is done.
    fn settle() {
        std::thread::sleep(Duration::from_millis(100));
    }

    #[test]
    fn a_lamp_found_on_in_the_dark_is_brought_up_to_the_level_of_its_switch() {
        let (light, dimmer) = light(Link::Up);
        let config = calibrated(&light);
        let expected = Range::of(None, None, &config).switch_level(config.switch_percent(chrono::Utc::now()));
        // Held down at its own switch, after a level set by hand.
        light.set(&body(json!({ "percent": 60 }))).unwrap();
        dimmer.read_at(1);
        wait_for("the lamp lit", || dimmer.status().level == Some(expected));
        assert_eq!(dimmer.sent.lock().unwrap().last(), Some(&LevelCommand::Move { level: expected, transition_ds: 5 }));
        assert_eq!(light.dto()["manual_percent"], Value::Null);
        settle();
        assert_eq!(dimmer.sent.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_lamp_off_lit_or_not_calibrated_is_left_alone() {
        let (light, dimmer) = light(Link::Up);
        // Not calibrated: nothing says which levels are dark.
        dimmer.read_at(1);
        settle();
        calibrated(&light);
        for level in [0, 63, 254] {
            dimmer.read_at(level);
            settle();
        }
        assert!(dimmer.sent.lock().unwrap().is_empty());
    }

    #[test]
    fn a_dark_level_this_side_asked_for_is_left_alone() {
        let (light, dimmer) = light(Link::Up);
        calibrated(&light);
        // The calibration looks at dark levels.
        light.test(&body(json!({ "level": 2 }))).unwrap();
        settle();
        dimmer.read_at(2);
        settle();
        assert_eq!(dimmer.status().level, Some(2));

        // Off asked while the lamp still reads dim is not undone.
        light.set(&body(json!({ "percent": 0 }))).unwrap();
        settle();
        assert_eq!(dimmer.sent.lock().unwrap().last(), Some(&LevelCommand::Off));
    }

    #[test]
    fn a_level_set_by_hand_stays_until_a_program() {
        let (light, dimmer) = light(Link::Up);
        assert_eq!(light.set(&body(json!({ "percent": 101 }))), Err("invalid_body"));
        light.program(json!({ "program": "sunset", "duration_ms": 600_000 })).unwrap();
        wait_for("the sunset", || !dimmer.sent.lock().unwrap().is_empty());

        light.set(&body(json!({ "percent": 100 }))).unwrap();
        assert_eq!(dimmer.sent.lock().unwrap().last(), Some(&LevelCommand::Move { level: 254, transition_ds: 5 }));
        assert_eq!(light.dto()["manual_percent"], json!(100));
        assert!(!light.busy());
        assert_eq!(light.get().unwrap()["program"], Value::Null);
        // Nothing else is sent: the sunset is over.
        let sent = dimmer.sent.lock().unwrap().len();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(dimmer.sent.lock().unwrap().len(), sent);

        light.set(&body(json!({ "percent": 0 }))).unwrap();
        assert_eq!(dimmer.sent.lock().unwrap().last(), Some(&LevelCommand::Off));

        light.program(json!({ "program": "sunset", "duration_ms": 600_000 })).unwrap();
        assert_eq!(light.dto()["manual_percent"], Value::Null);
        wait_for("the sunset again", || matches!(dimmer.sent.lock().unwrap().last(), Some(LevelCommand::Move { .. })));
    }

    #[test]
    fn a_dim_light_from_dark_is_first_given_what_lights_the_lamp() {
        let (light, dimmer) = light(Link::Up);
        let stored = crate::dimmer_settings::update(None, &body(json!({ "min_level": 76, "start_level": 140 }))).unwrap();
        light.set_config(crate::dimmer_settings::config(Some(&stored)));
        let target = Range::of(None, None, &crate::dimmer_settings::config(Some(&stored))).level(1.0, 10);
        assert!(target < 140);

        light.set(&body(json!({ "percent": 10 }))).unwrap();
        assert_eq!(dimmer.sent.lock().unwrap().last(), Some(&LevelCommand::Move { level: 140, transition_ds: 0 }));
        wait_for("the level asked", || {
            dimmer.sent.lock().unwrap().last() == Some(&LevelCommand::Move { level: target, transition_ds: 5 })
        });
        assert_eq!(light.dto()["percent"], json!(10));

        // Lit already: straight there.
        let sent = dimmer.sent.lock().unwrap().len();
        light.set(&body(json!({ "percent": 5 }))).unwrap();
        assert_eq!(dimmer.sent.lock().unwrap().len(), sent + 1);

        // Off cancels what was to follow.
        light.set(&body(json!({ "percent": 0 }))).unwrap();
        light.set(&body(json!({ "percent": 10 }))).unwrap();
        light.set(&body(json!({ "percent": 0 }))).unwrap();
        std::thread::sleep(Duration::from_millis(KICK_MS + 200));
        assert_eq!(dimmer.sent.lock().unwrap().last(), Some(&LevelCommand::Off));
    }

    #[test]
    fn a_raw_level_is_tried_from_dark_for_the_calibration() {
        let (light, dimmer) = light(Link::Up);
        for wrong in [json!({ "level": 0 }), json!({ "level": 255 }), json!({ "level": 9, "from_off": 1 }), json!({ "level": 9, "kick": 0 })] {
            assert_eq!(light.test(&body(wrong)), Err("invalid_body"));
        }
        light.test(&body(json!({ "level": 90, "from_off": true }))).unwrap();
        assert_eq!(dimmer.sent.lock().unwrap().last(), Some(&LevelCommand::Off));
        wait_for("the level from dark", || {
            dimmer.sent.lock().unwrap().last() == Some(&LevelCommand::Move { level: 90, transition_ds: 0 })
        });
        assert!(light.busy());

        // Dark again: lit by the kick given, then down to the level.
        light.set(&body(json!({ "percent": 0 }))).unwrap();
        light.test(&body(json!({ "level": 60, "kick": 130 }))).unwrap();
        assert_eq!(dimmer.sent.lock().unwrap().last(), Some(&LevelCommand::Move { level: 130, transition_ds: 0 }));
        wait_for("the level after the kick", || {
            dimmer.sent.lock().unwrap().last() == Some(&LevelCommand::Move { level: 60, transition_ds: 3 })
        });
    }

    #[test]
    fn a_lamp_switched_off_at_the_wall_does_not_show_lit() {
        let (light, dimmer) = light(Link::Up);
        light.set(&body(json!({ "percent": 40 }))).unwrap();
        assert_eq!(light.dto()["percent"], json!(40));
        dimmer.status.lock().unwrap().level = Some(0);
        assert_eq!(light.dto()["percent"], json!(0));
    }

    #[test]
    fn pairing_reads_its_request_and_refuses_during_an_alarm() {
        let (light, dimmer) = light(Link::Unpaired);
        assert!(!light.in_place());
        assert_eq!(light.test(&body(json!({ "percent": 50 }))), Err("dimmer_not_paired"));
        assert_eq!(light.pair(&body(json!({})), false), Err("invalid_body"));
        assert_eq!(light.pair(&body(json!({ "code": "3497-011-2332", "transport": "zigbee" })), false), Err("invalid_body"));
        assert_eq!(light.pair(&body(json!({ "code": "3497-011-2332", "wifi": { "ssid": "home" } })), false), Err("invalid_body"));
        assert_eq!(light.pair(&body(json!({ "code": "3497-011-2332" })), true), Err("wake_session_active"));
        assert_eq!(light.pair(&body(json!({ "code": "1234" })), false), Err("invalid_setup_code"));

        light
            .pair(&body(json!({ "code": "3497-011-2332", "wifi": { "ssid": "home", "passphrase": "secret" } })), false)
            .unwrap();
        assert_eq!(
            *dimmer.pairs.lock().unwrap(),
            vec![("3497-011-2332".to_string(), "auto", Some(("home".to_string(), "secret".to_string())))]
        );
        assert!(light.in_place());
        assert_eq!(light.dto()["link"], "up");

        light.remove().unwrap();
        assert!(!light.in_place());
        assert_eq!(light.remove(), Err("dimmer_not_paired"));
    }
}
