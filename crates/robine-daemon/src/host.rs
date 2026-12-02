//! The Raspberry Pi around [`robine_api::Device`].
//!
//! The device holds the v1 domain (settings, scheduler, wake sessions, naps,
//! remote buttons, command protocol); the host gives it a clock, applies its
//! outcomes (v1 settings file, server-sent events) and drives the hardware:
//! the speaker follows [`Device::audio`], the guide light follows the wake
//! session as `RobineWake.WakeSession` drives it, the radios follow the
//! night radio window.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use robine_api::{Context, Device, Outcome, Platform};
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::audio::AudioSink;
use crate::clock::Clock;
use crate::events::EventStream;
use crate::dimmer_light::{DimmerEvent, DimmerLight};
use crate::dimmer_settings;
use crate::guide_light::GuideLight;
use crate::night_radio::{self, NightRadio, Rfkill};
use crate::pi::{self, Evening, Pi};
use crate::room_light::RoomLight;
use crate::speaker::{Env, Light, SinkSpeaker, Time};
use crate::sounds::Sounds;
use crate::auth::Auth;
use crate::event_log::{Attrs, EventLog};
use crate::v1file::{Extra, V1File};

/// `Scheduler` and `WakeSession` tick period.
pub const TICK: Duration = Duration::from_millis(250);

/// What the speaker must play: `(session id, sound id, gain)`.
pub type AudioTarget = Option<(String, String, i64)>;

pub struct HostConfig {
    pub data: PathBuf,
    pub http_port: u16,
    pub version: &'static str,
    pub target: &'static str,
}

struct Inner {
    device: Device,
    extra: Extra,
    night_radio: NightRadio,
    storage_error: Option<String>,
    /// The guide light was failing at the last tick (logged once per outage).
    light_failing: bool,
}

pub struct Host {
    inner: Mutex<Inner>,
    file: V1File,
    config: HostConfig,
    clock: Arc<Clock>,
    events: EventStream,
    sounds: Arc<Sounds>,
    audio: Arc<AudioSink>,
    light: RoomLight,
    /// The Matter dimmer that takes the strip's place once paired (ACC-005).
    dimmer: Option<Arc<DimmerLight>>,
    audio_target: watch::Sender<AudioTarget>,
    started: Instant,
    event_log: EventLog,
    auth: Auth,
    /// The LoRa receiver, when started (`lora::start_from_env`).
    lora: OnceLock<crate::lora::Lora>,
    /// Breathing and the light ambience, apart from the device so their
    /// fades never hold the wake session back (taken after `inner`).
    evening: Mutex<Evening>,
    speaker: SinkSpeaker,
}

pub fn platform(config: &HostConfig) -> Platform {
    Platform {
        target: config.target,
        firmware_version: config.version,
        http_port: config.http_port,
        sounds: robine_api::sounds::BUNDLED,
        // remote_dismiss_enabled: false in v1 production (config/config.exs):
        // the sleeper gets up and presses the remote button.
        remote_dismiss_enabled: std::env::var("ROBINE_REMOTE_DISMISS_ENABLED").as_deref() == Ok("true"),
        audio_available: true,
        // The guide light is on the ESP32: its operations are the host's.
        light: None,
        light_pixels: 0,
        remote_button_transport: robine_api::RemoteButtonTransport::Lora { frequency_hz: 868_100_000 },
        limits: robine_api::Limits::PI,
    }
}

impl Host {
    pub fn new(
        config: HostConfig,
        clock: Arc<Clock>,
        events: EventStream,
        sounds: Arc<Sounds>,
        audio: Arc<AudioSink>,
        light: Option<Arc<GuideLight>>,
        dimmer: Option<Arc<DimmerLight>>,
    ) -> Arc<Self> {
        let file = V1File::new(&config.data);
        let now = Utc::now();
        let (device, extra, storage_error) = match file.load(now) {
            Ok(Some((snapshot, extra))) => match Device::restore(platform(&config), &snapshot) {
                Ok(device) => (device, extra, None),
                Err(_) => (Device::new(platform(&config)), Extra::default(), Some("snapshot_rejected".into())),
            },
            Ok(None) => (Device::new(platform(&config)), Extra::default(), None),
            Err(error) => {
                eprintln!("host: {} unreadable, starting empty: {}", config.data.display(), error.0);
                (Device::new(platform(&config)), Extra::default(), Some(error.0))
            }
        };
        let (audio_target, _) = watch::channel(None);
        let host = Arc::new(Self {
            inner: Mutex::new(Inner {
                device,
                extra,
                night_radio: NightRadio::new(Rfkill::from_env()),
                storage_error,
                light_failing: false,
            }),
            auth: Auth::new(config.data.with_file_name("robine_wake_auth.json")),
            event_log: EventLog::new(config.data.with_file_name("robine_wake_critical_events.json"), Utc::now()),
            evening: Mutex::new(Evening::default()),
            speaker: SinkSpeaker::new(audio.clone()),
            file,
            config,
            clock,
            events,
            sounds,
            audio,
            light: match &dimmer {
                Some(dimmer) => RoomLight::new(light).with_substitute(dimmer.clone()),
                None => RoomLight::new(light),
            },
            dimmer,
            audio_target,
            started: Instant::now(),
            lora: OnceLock::new(),
        });
        {
            let mut inner = host.inner.lock().unwrap();
            let ctx = host.context();
            inner.device.set_extra_sounds(host.imported_sound_ids());
            inner.device.refresh_schedule(&ctx);
            if let Some(dimmer) = &host.dimmer {
                dimmer.set_config(dimmer_settings::config(inner.extra.settings.get("light_dimmer")));
                let listener = Arc::downgrade(&host);
                dimmer.on_event(Box::new(move |event| {
                    if let Some(host) = listener.upgrade() {
                        host.dimmer_event(event);
                    }
                }));
            }
        }
        host
    }

    /// A pairing ended or the dimmer's status changed. Called from the
    /// Matter thread or from within a command: the device is not touched.
    fn dimmer_event(&self, event: DimmerEvent) {
        let log = |code: &str, severity: &'static str, payload: Value| {
            self.event_log.emit(
                code,
                Attrs { source: Some("matter_light"), severity: Some(severity), payload, ..Attrs::default() },
                Utc::now(),
                self.monotonic_ms(),
            );
        };
        match event {
            DimmerEvent::Changed => {}
            DimmerEvent::Paired => {
                // The dimmer is the light of the room from now on.
                self.light.strip_off();
                log("matter_light_paired", "info", json!({}));
            }
            DimmerEvent::Removed => log("matter_light_removed", "info", json!({})),
            DimmerEvent::PairingFailed(reason) => log("matter_light_failed", "warning", json!({ "reason": reason })),
        }
        self.events.publish(robine_api::STATE_CHANGED, None);
    }

    fn imported_sound_ids(&self) -> Vec<String> {
        self.sounds
            .list()
            .iter()
            .filter_map(|sound| sound.get("id").and_then(Value::as_str).map(String::from))
            .collect()
    }

    pub fn monotonic_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    pub fn clock_trusted(&self) -> bool {
        self.clock.trusted()
    }

    fn context(&self) -> Context {
        Context {
            now: Utc::now(),
            monotonic_ms: self.monotonic_ms(),
            clock_trusted: self.clock_trusted(),
            ipv4: ipv4_addresses().first().copied(),
        }
    }

    /// One `POST /api/v1/command` body. Blocking: the guide light answers
    /// over the UART within seconds; call it off the async runtime.
    pub fn command(&self, request: &[u8]) -> Vec<u8> {
        let status = self.status();
        let mut inner = self.inner.lock().unwrap();
        let ctx = self.context();
        let (response, outcome, events) = {
            let mut evening = self.evening.lock().unwrap();
            let Inner { device, extra, night_radio, .. } = &mut *inner;
            let mut ext = Pi {
                extra,
                night_radio,
                light: &self.light,
                dimmer: self.dimmer.as_deref(),
                status: &status,
                clock_trusted: ctx.clock_trusted,
                monotonic_ms: ctx.monotonic_ms,
                event_log: &self.event_log,
                auth: &self.auth,
                evening: &mut evening,
                env: self.evening_env(),
            };
            let (response, outcome) = device.handle_with(request, &ctx, &mut ext);
            (response, outcome, std::mem::take(&mut ext.env.events))
        };
        self.publish_all(events);
        self.apply(&mut inner, outcome, &ctx);
        response
    }

    /// What the evening sessions reach (`Audio`, `GuideLight`, `EventLog`).
    fn evening_env(&self) -> Env<'_> {
        Env {
            speaker: &self.speaker,
            light: &self.light,
            log: &self.event_log,
            time: self,
            fade_step: crate::speaker::FADE_STEP,
            events: Vec::new(),
        }
    }

    fn publish_all(&self, events: Vec<&'static str>) {
        let mut published: Vec<&str> = Vec::new();
        for event in events {
            if !published.contains(&event) {
                published.push(event);
                self.events.publish(event, None);
            }
        }
    }

    /// The timers of the breathing session and the light ambience.
    pub fn evening_tick(&self) {
        let mut env = self.evening_env();
        self.evening.lock().unwrap().tick(&mut env);
        self.publish_all(env.events);
    }

    /// `/api/breathing/start|volume|stop`, which call `Breathing` directly:
    /// unlike `breathing.start`, the start leaves the light ambience alone.
    pub fn breathing(&self, action: &str, body: &Value) -> Result<Value, &'static str> {
        let wake_active = self.inner.lock().unwrap().device.active_session_id().is_some();
        let integer = |key: &str| body.get(key).filter(|v| v.is_i64() || v.is_u64()).map(|v| v.as_i64().unwrap_or(i64::MAX));
        let mut env = self.evening_env();
        let result = {
            let mut evening = self.evening.lock().unwrap();
            match action {
                "start" => match (body.get("cadence").and_then(Value::as_str), integer("duration_minutes"), integer("volume_percent")) {
                    (Some(cadence), Some(minutes), Some(volume)) => {
                        evening.breathing.start(&mut env, cadence, minutes, Some(volume), wake_active)
                    }
                    _ => Err("invalid_body"),
                },
                "volume" => evening.breathing.set_volume(&mut env, integer("volume_percent")),
                _ => Ok(evening.breathing.stop(&mut env)),
            }
        };
        self.publish_all(env.events);
        result
    }

    /// `Breathing.status/0`, for `/api/state`.
    pub fn breathing_status(&self) -> Value {
        self.evening.lock().unwrap().breathing.status(self)
    }

    /// Runs one command and returns its decoded `body` or error, for the
    /// REST routes and MCP tools that share the operations.
    pub fn call(&self, op: &str, body: Value) -> Result<Value, Value> {
        let request = json!({ "v": 1, "op": op, "body": body });
        let response: Value =
            serde_json::from_slice(&self.command(&serde_json::to_vec(&request).unwrap())).unwrap_or(Value::Null);
        match response["status"].as_str() {
            Some("ok") => Ok(response["body"].clone()),
            _ => Err(response["error"].clone()),
        }
    }

    /// Advances the scheduler, the session and the night radio.
    pub fn tick(&self) {
        let mut inner = self.inner.lock().unwrap();
        let ctx = self.context();
        let mut outcome = inner.device.tick(&ctx);
        let config = night_radio::config(inner.extra.settings.get("night_radio"));
        let session_active = inner.device.active_session_id().is_some();
        let hold = self.radio_hold(&inner, &config, &ctx);
        inner.night_radio.set_hold(hold);
        if inner
            .night_radio
            .tick(ctx.monotonic_ms, &config, ctx.now, ctx.clock_trusted, session_active)
        {
            outcome.events.push(robine_api::STATE_CHANGED);
        }
        self.follow_light_link(&mut inner, &ctx);
        self.apply(&mut inner, outcome, &ctx);
    }

    /// Why the radios must stay on through the quiet window: the dimmer is
    /// being paired, plays a program, or is about to play an alarm's dawn.
    fn radio_hold(&self, inner: &Inner, config: &night_radio::Config, ctx: &Context) -> Option<&'static str> {
        /// The Wi-Fi is back and the dimmer reached again within this long.
        const BEFORE_ALARM_MS: i64 = 180_000;
        let dimmer = self.dimmer.as_ref().filter(|_| config.enabled)?;
        if dimmer.pairing() {
            return Some("dimmer_pairing");
        }
        if !dimmer.paired() {
            return None;
        }
        if dimmer.busy() {
            return Some("light_program");
        }
        let scheduler = inner.device.scheduler_status(ctx);
        let soon = scheduler["next"].as_object().is_some_and(|next| {
            next.values()
                .filter_map(|at| chrono::DateTime::parse_from_rfc3339(at.as_str()?).ok())
                .any(|at| (0..=BEFORE_ALARM_MS).contains(&(at.with_timezone(&Utc) - ctx.now).num_milliseconds()))
        });
        soon.then_some("alarm_soon")
    }

    /// `GuideLight.failed/3`: one `guide_light_failed` per outage of the
    /// light in place.
    fn follow_light_link(&self, inner: &mut Inner, ctx: &Context) {
        let failure = self.light.failure();
        let failing = failure.is_some();
        if let Some(failure) = failure.filter(|_| !inner.light_failing) {
            self.event_log.emit(
                failure.code,
                Attrs {
                    source: Some(failure.source),
                    severity: Some("warning"),
                    payload: json!({ "reason": failure.reason }),
                    ..Attrs::default()
                },
                ctx.now,
                ctx.monotonic_ms,
            );
        }
        inner.light_failing = failing;
    }

    pub fn http_port(&self) -> u16 {
        self.config.http_port
    }

    pub fn event_log(&self) -> &EventLog {
        &self.event_log
    }

    /// The clock became trusted or jumped (NTP, `clock.confirm`).
    pub fn clock_changed(&self) {
        let mut inner = self.inner.lock().unwrap();
        let ctx = self.context();
        inner.device.refresh_schedule(&ctx);
    }

    /// A sound was imported: alarms may reference it.
    pub fn sounds_changed(&self) {
        let ids = self.imported_sound_ids();
        self.inner.lock().unwrap().device.set_extra_sounds(ids);
        self.events.publish(robine_api::STATE_CHANGED, None);
    }

    fn apply(&self, inner: &mut Inner, outcome: Outcome, ctx: &Context) {
        if outcome.clock_confirmed {
            self.clock.confirm();
            inner.device.refresh_schedule(&self.context());
        }
        if outcome.persist {
            match self.file.save(&inner.device.snapshot(), &inner.extra, ctx.now) {
                Ok(()) => inner.storage_error = None,
                Err(error) => {
                    eprintln!("host: cannot save {}: {error}", self.file.path().display());
                    inner.storage_error = Some(error.to_string());
                }
            }
        }
        for event in &outcome.events {
            self.events.publish(event, None);
        }
        for (code, data) in &outcome.log {
            self.event_log.session_event(code, data, ctx.now, ctx.monotonic_ms);
        }
        // WakeSession.begin_ringing/1: the breathing and the ambience give
        // the strip and the speaker to the alarm.
        if inner.device.active_session_id().is_some() {
            // An alarm is not the time to pair a dimmer.
            if let Some(dimmer) = &self.dimmer {
                dimmer.cancel_pairing();
            }
            let mut env = self.evening_env();
            self.evening.lock().unwrap().wake_started(&mut env);
            self.publish_all(env.events);
        }
        self.follow_audio(inner);
        // WakeSession.start_dawn/2 and light_off/1.
        for program in &outcome.light {
            self.light.start_program(program.to_json());
        }
    }

    /// `WakeSession.audio_failed/1`, once the driver gave up on a sound.
    pub fn audio_failed(&self, session_id: &str, reason: &str) {
        let mut inner = self.inner.lock().unwrap();
        if inner.device.active_session_id() != Some(session_id) {
            return;
        }
        let ctx = self.context();
        let outcome = inner.device.audio_failed(reason, &ctx);
        self.apply(&mut inner, outcome, &ctx);
    }

    fn follow_audio(&self, inner: &Inner) {
        let target = inner.device.audio().and_then(|output| {
            let session = inner.device.active_session_id()?;
            Some((session.to_string(), output.sound_id.to_string(), output.gain))
        });
        self.audio_target.send_if_modified(|current| {
            if *current != target {
                *current = target;
                true
            } else {
                false
            }
        });
    }

    pub fn audio_target(&self) -> watch::Receiver<AudioTarget> {
        self.audio_target.subscribe()
    }

    pub fn audio(&self) -> &Arc<AudioSink> {
        &self.audio
    }

    pub fn shutdown(&self) {
        self.inner.lock().unwrap().night_radio.shutdown();
    }

    /// Payload inputs of the Pi extension.
    fn status(&self) -> pi::Status {
        pi::Status {
            health: self.health_without_session(),
            sounds: self.sounds.list(),
            lora: self.lora_status(),
            http_port: self.config.http_port,
        }
    }

    fn health_without_session(&self) -> Value {
        let ctx = self.context();
        let inner = self.inner.lock();
        let (storage_error, night_radio, active_session, scheduler) = match &inner {
            Ok(inner) => {
                let config = night_radio::config(inner.extra.settings.get("night_radio"));
                (
                    inner.storage_error.clone(),
                    inner.night_radio.status(&config),
                    inner.device.active_session(),
                    inner.device.scheduler_status(&ctx),
                )
            }
            Err(_) => (Some("poisoned".into()), Value::Null, Value::Null, json!({ "state": "unhealthy" })),
        };
        let next_occurrences = scheduler["next"]
            .as_object()
            .map(|next| next.values().map(|at| at.as_str().unwrap_or_default().to_string()).collect())
            .unwrap_or_default();
        drop(inner);
        crate::health::snapshot(crate::health::Inputs {
            version: self.config.version,
            target: self.config.target,
            uptime_ms: self.monotonic_ms(),
            clock_trusted: self.clock_trusted(),
            clock: self.clock.status(),
            next_occurrences,
            scheduler,
            audio: self.audio.output_status(),
            interfaces: interface_addresses(),
            night_radio,
            storage_error,
            active_session,
            guide_light: self.light.strip_status(),
            matter_light: self.dimmer.as_ref().map(|dimmer| dimmer.health()),
            metrics: self.event_log.metrics(),
            authentication: self.auth.status(),
            airplay: self.audio.receiver_status("airplay"),
            bluetooth_audio: self.audio.receiver_status("bluetooth_audio"),
        })
    }

    pub fn attach_lora(&self, lora: crate::lora::Lora) {
        let _ = self.lora.set(lora);
    }

    /// `LoRaServer.safe_status/0`.
    pub fn lora_status(&self) -> Value {
        self.lora.get().map_or_else(crate::lora::disabled_status, crate::lora::Lora::status)
    }

    /// `Health.snapshot/0`.
    pub fn health(&self) -> Value {
        self.health_without_session()
    }

    /// Read access for the REST routes, MCP and diagnostics.
    pub fn with_device<T>(&self, read: impl FnOnce(&Device, &Extra) -> T) -> T {
        let inner = self.inner.lock().unwrap();
        read(&inner.device, &inner.extra)
    }

    pub fn night_radio_status(&self) -> Value {
        let inner = self.inner.lock().unwrap();
        let config = night_radio::config(inner.extra.settings.get("night_radio"));
        inner.night_radio.status(&config)
    }

    pub fn events(&self) -> &EventStream {
        &self.events
    }

    pub fn sounds(&self) -> &Arc<Sounds> {
        &self.sounds
    }
}

impl Time for Host {
    fn monotonic_ms(&self) -> u64 {
        Host::monotonic_ms(self)
    }

    fn now(&self) -> chrono::DateTime<Utc> {
        Utc::now()
    }
}

/// Plays what the device asks for (`Audio.play/2`, `set_gain/2`, `stop/1`).
pub async fn run_audio(host: Arc<Host>) {
    use robine_ports::AudioPort;
    let mut target = host.audio_target();
    let mut playing: AudioTarget = None;
    loop {
        let wanted = target.borrow_and_update().clone();
        match (&playing, &wanted) {
            (Some((session, sound, gain)), Some((next_session, next_sound, next_gain)))
                if session == next_session && sound == next_sound =>
            {
                if gain != next_gain {
                    let _ = host.audio().set_gain(next_session, *next_gain).await;
                }
            }
            (current, Some((session, sound, _))) => {
                if let Some((previous, _, _)) = current {
                    let _ = host.audio().stop(previous).await;
                }
                if let Err(error) = play_with_retries(&host, &target, session, sound).await {
                    eprintln!("audio: cannot play {sound}: {error}");
                    let host = host.clone();
                    let (session, error) = (session.clone(), error.to_string());
                    tokio::task::spawn_blocking(move || host.audio_failed(&session, &error));
                }
            }
            (Some((session, _, _)), None) => {
                let _ = host.audio().stop(session).await;
            }
            (None, None) => {}
        }
        playing = wanted;
        if target.changed().await.is_err() {
            return;
        }
    }
}

/// The driver's retries (`AUDIO_RETRY_DELAYS_MS`), abandoned as soon as the
/// session no longer wants this sound.
async fn play_with_retries(
    host: &Arc<Host>,
    target: &watch::Receiver<AudioTarget>,
    session: &str,
    sound: &str,
) -> Result<(), String> {
    use robine_ports::AudioPort;
    let mut last = String::new();
    for delay in robine_core::session::AUDIO_RETRY_DELAYS_MS {
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        let wanted = target.borrow().clone();
        let gain = match wanted {
            Some((s, w, g)) if s == session && w == sound => g,
            _ => return Ok(()),
        };
        match host.audio().play(session, sound, gain).await {
            Ok(()) => return Ok(()),
            Err(error) => last = error.to_string(),
        }
    }
    Err(last)
}

/// The ticker: `Scheduler` and `WakeSession` timers, the night radio.
pub fn start_ticker(host: Arc<Host>) {
    let evening = host.clone();
    std::thread::Builder::new()
        .name("ticker".into())
        .spawn(move || {
            let mut trusted = host.clock_trusted();
            loop {
                std::thread::sleep(TICK);
                host.clock.poll_ntp();
                let now_trusted = host.clock_trusted();
                if now_trusted != trusted {
                    trusted = now_trusted;
                    host.clock_changed();
                }
                host.tick();
            }
        })
        .expect("cannot start the ticker");
    // Breathing and the light ambience on their own thread: a fade-out
    // there never delays an alarm.
    std::thread::Builder::new()
        .name("evening".into())
        .spawn(move || loop {
            std::thread::sleep(TICK);
            evening.evening_tick();
        })
        .expect("cannot start the evening ticker");
}

/// The IPv4 address of each interface, loopback excluded (`:inet.getifaddrs/0`).
pub fn interface_addresses() -> Vec<(String, [u8; 4])> {
    let mut addresses = Vec::new();
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return addresses;
        }
        let mut cursor = list;
        while !cursor.is_null() {
            let entry = &*cursor;
            cursor = entry.ifa_next;
            if entry.ifa_addr.is_null() || (*entry.ifa_addr).sa_family as i32 != libc::AF_INET {
                continue;
            }
            let address = &*(entry.ifa_addr as *const libc::sockaddr_in);
            let octets = u32::from_be(address.sin_addr.s_addr).to_be_bytes();
            if octets[0] == 127 {
                continue;
            }
            let name = std::ffi::CStr::from_ptr(entry.ifa_name).to_string_lossy().into_owned();
            addresses.push((name, octets));
        }
        libc::freeifaddrs(list);
    }
    addresses
}

/// `ipv4_addresses/1` of the system network driver: link-local excluded.
pub fn ipv4_addresses() -> Vec<[u8; 4]> {
    let mut addresses: Vec<[u8; 4]> = interface_addresses()
        .into_iter()
        .map(|(_, address)| address)
        .filter(|address| address[..2] != [169, 254])
        .collect();
    addresses.sort();
    addresses.dedup();
    addresses
}
