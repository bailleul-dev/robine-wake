//! LoRa receiver for the remote alarm button (port of `RobineWake.LoRa.Protocol`
//! and `RobineWake.LoRa.Server`).
//!
//! Point-to-point LoRa, not LoRaWAN: the Pi listens continuously and answers
//! every packet. A packet is one JSON envelope of at most 255 bytes,
//! `{"v":1,"id":"…","op":"pair"|"dismiss"|"ping","body":{…}}`; the answer
//! is `{"body":…,"id":…,"status":"ok","v":1}` or
//! `{"error":{"code":…},"id":…,"status":"error","v":1}`. Authentication is the
//! remote button's own (HMAC-SHA256 over `rw-remote-v1`, anti-replay counter),
//! checked by the device's `remote_button.*` operations.
//!
//! Answers are cached for five minutes by the SHA-256 of the request, so a
//! button that lost the acknowledgement and retransmits gets the exact same
//! bytes (the same pairing secret, not a second pairing).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, Utc};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::host::Host;
use crate::sx1276::{Options, Sx1276};

const VERSION: u64 = 1;
const MAXIMUM_PACKET_BYTES: usize = 255;
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const ERROR_POLL_INTERVAL: Duration = Duration::from_millis(250);
const RETRY_INTERVAL: Duration = Duration::from_millis(5_000);
const CACHE_TTL_MS: u64 = 300_000;
const MAXIMUM_CACHE_ENTRIES: usize = 32;

/// Signal quality of a received packet.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metadata {
    pub rssi_dbm: i32,
    pub snr_db: f64,
}

/// `RobineWake.LoRa.Driver` once opened.
pub trait Radio: Send {
    /// The next packet, if one arrived since the last call.
    fn receive(&mut self) -> Result<Option<(Vec<u8>, Metadata)>, String>;
    /// Sends one packet then listens again.
    fn transmit(&mut self, payload: &[u8]) -> Result<(), String>;
}

/// Runs one device operation (`Host::call`): its body, or its error object.
pub type Operations<'a> = dyn FnMut(&str, Value) -> Result<Value, Value> + 'a;

// ----- Protocol ---------------------------------------------------------------

/// `Protocol.handle/1`: the encoded answer, or the reason no answer is sent.
pub fn handle(payload: &[u8], ops: &mut Operations<'_>) -> Result<Vec<u8>, &'static str> {
    if payload.len() > MAXIMUM_PACKET_BYTES {
        return error_response(&Value::Null, "lora_packet_too_large");
    }
    // v1 crashes the server on undecodable JSON (`to_string` of a
    // `Jason.DecodeError`); here it is an ordinary invalid request.
    let Ok(request) = serde_json::from_slice::<Value>(payload) else {
        return error_response(&Value::Null, "invalid_lora_request");
    };
    let id = match request.get("id") {
        Some(Value::String(id)) => Value::String(id.clone()),
        _ => Value::Null,
    };
    let result = validate(&request).and_then(|(op, body)| dispatch(op, body, ops));
    match result {
        Ok(body) => encode(json!({ "body": body, "id": id, "status": "ok", "v": VERSION })),
        Err(code) => error_response(&id, &code),
    }
}

/// `Protocol.request_key/1`.
pub fn request_key(payload: &[u8]) -> [u8; 32] {
    Sha256::digest(payload).into()
}

fn validate(request: &Value) -> Result<(&str, &Map<String, Value>), String> {
    let invalid = || "invalid_lora_request".to_string();
    let version = request.get("v").and_then(Value::as_u64);
    let id = request.get("id").and_then(Value::as_str);
    let op = request.get("op").and_then(Value::as_str);
    let body = request.get("body").and_then(Value::as_object);
    match (version, id, op, body) {
        (Some(VERSION), Some(id), Some(op), Some(body)) => {
            if valid_id(id) {
                Ok((op, body))
            } else {
                Err("invalid_lora_request_id".into())
            }
        }
        _ => Err(invalid()),
    }
}

/// `~r/\A[a-zA-Z0-9_-]{1,64}\z/`.
fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn dispatch(
    op: &str,
    body: &Map<String, Value>,
    ops: &mut Operations<'_>,
) -> Result<Value, String> {
    match op {
        "pair" if body.contains_key("button_id") && body.contains_key("name") => {
            let (button_id, name) = (&body["button_id"], &body["name"]);
            if !button_id.is_string() || !name.is_string() {
                return Err(pair_type_error(button_id, ops));
            }
            let paired = ops(
                "remote_button.pair",
                json!({ "button_id": button_id, "name": name }),
            )
            .map_err(code)?;
            Ok(
                json!({ "next_counter": paired["next_counter"], "secret_hex": paired["secret_hex"] }),
            )
        }
        "dismiss" => {
            let result = ops("remote_button.dismiss", Value::Object(body.clone())).map_err(code)?;
            let mut taken = Map::new();
            for key in ["accepted", "button_id", "counter", "duplicate"] {
                if let Some(value) = result.get(key) {
                    taken.insert(key.into(), value.clone());
                }
            }
            Ok(Value::Object(taken))
        }
        "ping" => Ok(json!({ "ready": true })),
        _ => Err("unsupported_lora_operation".into()),
    }
}

/// `RemoteButton.pair/2` checks the pairing window before the fields, which
/// the device's `remote_button.pair` (strings only) cannot be asked to do.
fn pair_type_error(button_id: &Value, ops: &mut Operations<'_>) -> String {
    let window_open = ops("remote_button.status", json!({}))
        .map(|status| status["pairing"]["active"] == true)
        .unwrap_or(false);
    if !window_open {
        "pairing_window_closed".into()
    } else if !button_id.is_string() {
        "invalid_button_id".into()
    } else {
        "invalid_button_name".into()
    }
}

fn code(error: Value) -> String {
    error["code"]
        .as_str()
        .unwrap_or("internal_error")
        .to_string()
}

fn error_response(id: &Value, code: &str) -> Result<Vec<u8>, &'static str> {
    encode(json!({ "error": { "code": code }, "id": id, "status": "error", "v": VERSION }))
}

fn encode(envelope: Value) -> Result<Vec<u8>, &'static str> {
    let encoded = serde_json::to_vec(&envelope).expect("JSON value");
    if encoded.len() <= MAXIMUM_PACKET_BYTES {
        Ok(encoded)
    } else {
        Err("lora_response_too_large")
    }
}

// ----- Server -----------------------------------------------------------------

/// `Server.status/1`.
#[derive(Clone, Debug, Default)]
struct Status {
    state: &'static str,
    last_error: Option<String>,
    packets_received: u64,
    packets_rejected: u64,
    last_packet_at: Option<String>,
    frequency_hz: Option<u64>,
}

/// The receiver's status, shared with health and `state.get`.
#[derive(Clone)]
pub struct Lora(Arc<Mutex<Status>>);

impl Lora {
    /// `Server.safe_status/0` while the server runs.
    pub fn status(&self) -> Value {
        match self.0.lock() {
            Ok(status) => json!({
                "state": status.state,
                "last_error": status.last_error,
                "packets_received": status.packets_received,
                "packets_rejected": status.packets_rejected,
                "last_packet_at": status.last_packet_at,
                "frequency_hz": status.frequency_hz,
            }),
            Err(_) => {
                json!({ "state": "unavailable", "frequency_hz": null, "last_error": "poisoned" })
            }
        }
    }
}

/// `Server.safe_status/0` without a server (`lora_enabled: false`).
pub fn disabled_status() -> Value {
    json!({ "state": "disabled", "frequency_hz": null })
}

pub struct Server {
    status: Lora,
    /// Request key → (expiry in monotonic ms, encoded answer).
    cache: HashMap<[u8; 32], (u64, Vec<u8>)>,
}

impl Server {
    pub fn new(frequency_hz: Option<u64>) -> Self {
        Self {
            status: Lora(Arc::new(Mutex::new(Status {
                state: "starting",
                frequency_hz,
                ..Status::default()
            }))),
            cache: HashMap::new(),
        }
    }

    pub fn status(&self) -> Lora {
        self.status.clone()
    }

    fn update(&self, change: impl FnOnce(&mut Status)) {
        if let Ok(mut status) = self.status.0.lock() {
            change(&mut status);
        }
    }

    /// `handle_info(:open, …)`.
    pub fn opened(&self, result: Result<(), &str>) {
        match result {
            Ok(()) => {
                eprintln!("lora: receiver ready");
                self.update(|status| {
                    status.state = "listening";
                    status.last_error = None;
                });
            }
            Err(error) => {
                eprintln!("lora: unable to start the receiver: {error}");
                self.update(|status| {
                    status.state = "unavailable";
                    status.last_error = Some(error.to_string());
                });
            }
        }
    }

    /// `handle_info(:poll, …)`: returns the delay before the next poll.
    pub fn poll(
        &mut self,
        radio: &mut dyn Radio,
        now_ms: u64,
        ops: &mut Operations<'_>,
    ) -> Duration {
        match radio.receive() {
            Ok(None) => POLL_INTERVAL,
            Ok(Some((payload, metadata))) => {
                self.process_packet(&payload, metadata, radio, now_ms, ops);
                POLL_INTERVAL
            }
            Err(error) => {
                eprintln!("lora: receive error: {error}");
                self.update(|status| {
                    status.state = "degraded";
                    status.last_error = Some(error);
                });
                ERROR_POLL_INTERVAL
            }
        }
    }

    fn process_packet(
        &mut self,
        payload: &[u8],
        metadata: Metadata,
        radio: &mut dyn Radio,
        now_ms: u64,
        ops: &mut Operations<'_>,
    ) {
        self.cache.retain(|_, (expires_at, _)| *expires_at > now_ms);
        let key = request_key(payload);
        let result = match self.cache.get(&key) {
            Some((_, response)) => Ok(response.clone()),
            None => {
                let result = handle(payload, ops);
                if let Ok(response) = &result {
                    self.put_cache(key, now_ms + CACHE_TTL_MS, response.clone());
                }
                result
            }
        };

        match result {
            Ok(response) => match radio.transmit(&response) {
                Ok(()) => {
                    let at = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
                    self.update(|status| {
                        status.state = "listening";
                        status.last_error = None;
                        status.packets_received += 1;
                        status.last_packet_at = Some(at);
                    });
                }
                Err(error) => self.update(|status| {
                    status.state = "degraded";
                    status.last_error = Some(error);
                }),
            },
            Err(reason) => {
                eprintln!(
                    "lora: rejected packet: {reason}; rssi={} dBm snr={} dB",
                    metadata.rssi_dbm, metadata.snr_db
                );
                self.update(|status| status.packets_rejected += 1);
            }
        }
    }

    fn put_cache(&mut self, key: [u8; 32], expires_at: u64, response: Vec<u8>) {
        self.cache.insert(key, (expires_at, response));
        if self.cache.len() > MAXIMUM_CACHE_ENTRIES {
            if let Some(oldest) = self
                .cache
                .iter()
                .min_by_key(|(_, (expiry, _))| *expiry)
                .map(|(key, _)| *key)
            {
                self.cache.remove(&oldest);
            }
        }
    }

    /// Opens the radio (retried every 5 s), then polls it forever.
    pub fn run(
        mut self,
        mut open: impl FnMut() -> Result<Box<dyn Radio>, String>,
        ops: &mut Operations<'_>,
    ) -> ! {
        let mut radio = loop {
            match open() {
                Ok(radio) => {
                    self.opened(Ok(()));
                    break radio;
                }
                Err(error) => {
                    self.opened(Err(&error));
                    std::thread::sleep(RETRY_INTERVAL);
                }
            }
        };
        let started = Instant::now();
        loop {
            let now_ms = started.elapsed().as_millis() as u64;
            let delay = self.poll(radio.as_mut(), now_ms, ops);
            std::thread::sleep(delay);
        }
    }
}

/// Starts the receiver when `ROBINE_LORA_SPI` names the radio's spidev
/// (`/dev/spidev0.0` on the Pi 3); without it LoRa is disabled, as on the
/// targets where v1 sets `lora_enabled: false`.
pub fn start_from_env(host: &Arc<Host>) {
    let bus = match std::env::var("ROBINE_LORA_SPI") {
        Ok(bus) if !bus.is_empty() => bus,
        _ => return,
    };
    let mut options = Options::default();
    if let Some(frequency) = std::env::var("ROBINE_LORA_FREQUENCY_HZ")
        .ok()
        .and_then(|value| value.parse().ok())
    {
        options.frequency_hz = frequency;
    }
    let server = Server::new(Some(options.frequency_hz));
    host.attach_lora(server.status());
    eprintln!("  lora   {bus} {} Hz", options.frequency_hz);
    let host = host.clone();
    std::thread::Builder::new()
        .name("lora".into())
        .spawn(move || {
            let open =
                || Sx1276::open(&bus, &options).map(|radio| Box::new(radio) as Box<dyn Radio>);
            server.run(open, &mut |op, body| host.call(op, body))
        })
        .expect("cannot start the LoRa receiver");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{platform, HostConfig};
    use robine_api::{Context, Device};
    use std::collections::VecDeque;

    struct Pi {
        device: Device,
        monotonic_ms: u64,
    }

    impl Pi {
        fn new() -> Self {
            let config = HostConfig {
                data: "unused".into(),
                http_port: 4000,
                version: "test",
                target: "rpi3",
            };
            Self {
                device: Device::new(platform(&config)),
                monotonic_ms: 1_000_000,
            }
        }

        fn call(&mut self, op: &str, body: Value) -> Result<Value, Value> {
            let ctx = Context {
                now: Utc::now(),
                monotonic_ms: self.monotonic_ms,
                clock_trusted: true,
                ipv4: None,
            };
            let request = json!({ "v": 1, "op": op, "body": body });
            let (response, _) = self.device.handle(request.to_string().as_bytes(), &ctx);
            let response: Value = serde_json::from_slice(&response).unwrap();
            match response["status"].as_str() {
                Some("ok") => Ok(response["body"].clone()),
                _ => Err(response["error"].clone()),
            }
        }

        fn lora(&mut self, request: Value) -> Value {
            let response = handle(request.to_string().as_bytes(), &mut |op, body| {
                self.call(op, body)
            })
            .unwrap();
            assert!(response.len() <= 255);
            serde_json::from_slice(&response).unwrap()
        }
    }

    #[derive(Default)]
    struct FakeRadio {
        packets: VecDeque<Vec<u8>>,
        transmitted: Vec<Vec<u8>>,
        transmit_error: Option<String>,
        receive_error: Option<String>,
    }

    impl Radio for FakeRadio {
        fn receive(&mut self) -> Result<Option<(Vec<u8>, Metadata)>, String> {
            if let Some(error) = self.receive_error.take() {
                return Err(error);
            }
            Ok(self.packets.pop_front().map(|packet| {
                (
                    packet,
                    Metadata {
                        rssi_dbm: -80,
                        snr_db: 7.5,
                    },
                )
            }))
        }

        fn transmit(&mut self, payload: &[u8]) -> Result<(), String> {
            match &self.transmit_error {
                Some(error) => Err(error.clone()),
                None => {
                    self.transmitted.push(payload.to_vec());
                    Ok(())
                }
            }
        }
    }

    fn pair_request(id: &str) -> Value {
        json!({ "v": 1, "id": id, "op": "pair", "body": { "button_id": "bedside", "name": "Bouton chevet" } })
    }

    #[test]
    fn pairs_over_lora_and_returns_a_compact_secret_response() {
        let mut pi = Pi::new();
        pi.call(
            "remote_button.pairing.begin",
            json!({ "duration_seconds": 30 }),
        )
        .unwrap();

        let response = pi.lora(pair_request("pair-1"));
        assert_eq!(response["v"], 1);
        assert_eq!(response["id"], "pair-1");
        assert_eq!(response["status"], "ok");
        assert_eq!(response["body"]["next_counter"], 1);
        assert_eq!(response["body"]["secret_hex"].as_str().unwrap().len(), 64);
        assert_eq!(response["body"].as_object().unwrap().len(), 2);

        let status = pi.call("remote_button.status", json!({})).unwrap();
        assert_eq!(status["buttons"][0]["id"], "bedside");
        assert_eq!(status["buttons"][0]["last_counter"], 0);
    }

    #[test]
    fn authenticates_a_lora_dismissal_with_the_existing_anti_replay_counter() {
        let mut pi = Pi::new();
        pi.call(
            "remote_button.pairing.begin",
            json!({ "duration_seconds": 30 }),
        )
        .unwrap();
        let paired = pi
            .call(
                "remote_button.pair",
                json!({ "button_id": "bedside", "name": "Bouton chevet" }),
            )
            .unwrap();
        let secret = hex::decode(paired["secret_hex"].as_str().unwrap()).unwrap();

        let alarm = pi
            .call(
                "alarm.create",
                json!({ "local_time": "07:00", "days_of_week": [1] }),
            )
            .unwrap();
        pi.call("alarm.trigger", json!({ "alarm_id": alarm["id"] }))
            .unwrap();
        assert!(!pi.call("session.get", json!({})).unwrap()["active_session"].is_null());

        let mac = robine_core::remote_button::compute_dismiss_hmac(&secret, "bedside", 1).unwrap();
        let dismiss = json!({
            "v": 1, "id": "dismiss-1", "op": "dismiss",
            "body": { "button_id": "bedside", "counter": 1, "mac": mac },
        });
        let response = pi.lora(dismiss.clone());
        assert_eq!(
            response["body"],
            json!({ "accepted": true, "button_id": "bedside", "counter": 1, "duplicate": false })
        );
        assert!(pi.call("session.get", json!({})).unwrap()["active_session"].is_null());

        // The same press again is acknowledged as a duplicate.
        let mut retry = dismiss;
        retry["id"] = json!("dismiss-2");
        assert_eq!(pi.lora(retry)["body"]["duplicate"], true);

        let forged = json!({
            "v": 1, "id": "dismiss-3", "op": "dismiss",
            "body": { "button_id": "bedside", "counter": 2, "mac": "00".repeat(32) },
        });
        let response = pi.lora(forged);
        assert_eq!(response["status"], "error");
        assert_eq!(response["error"]["code"], "invalid_remote_button_signature");
    }

    #[test]
    fn retransmits_the_exact_cached_pairing_acknowledgement() {
        let mut pi = Pi::new();
        pi.call(
            "remote_button.pairing.begin",
            json!({ "duration_seconds": 30 }),
        )
        .unwrap();
        let request = pair_request("pair-retry").to_string().into_bytes();
        let mut radio = FakeRadio {
            packets: VecDeque::from([request.clone(), request]),
            ..FakeRadio::default()
        };
        let mut server = Server::new(Some(868_100_000));
        server.opened(Ok(()));
        let mut ops = |op: &str, body: Value| pi.call(op, body);
        assert_eq!(server.poll(&mut radio, 0, &mut ops), POLL_INTERVAL);
        server.poll(&mut radio, 1_000, &mut ops);

        assert_eq!(radio.transmitted.len(), 2);
        assert_eq!(radio.transmitted[0], radio.transmitted[1]);
        let status = server.status().status();
        assert_eq!(status["state"], "listening");
        assert_eq!(status["packets_received"], 2);
        assert_eq!(status["packets_rejected"], 0);
        assert_eq!(status["frequency_hz"], 868_100_000);
        assert!(status["last_packet_at"].as_str().unwrap().ends_with('Z'));
        let buttons = pi.call("remote_button.status", json!({})).unwrap()["buttons"].clone();
        assert_eq!(buttons.as_array().unwrap().len(), 1);
    }

    #[test]
    fn the_cache_expires_after_five_minutes_and_keeps_32_answers() {
        let mut server = Server::new(None);
        let mut radio = FakeRadio::default();
        let mut calls = 0;
        let mut ops = |_: &str, _: Value| -> Result<Value, Value> {
            calls += 1;
            Err(json!({ "code": "pairing_window_closed" }))
        };
        let request = pair_request("pair-1").to_string().into_bytes();
        radio.packets.push_back(request.clone());
        server.poll(&mut radio, 0, &mut ops);
        radio.packets.push_back(request.clone());
        server.poll(&mut radio, CACHE_TTL_MS - 1, &mut ops);
        radio.packets.push_back(request);
        server.poll(&mut radio, CACHE_TTL_MS, &mut ops);
        drop(ops);
        // Errors are answers too, cached like v1.
        assert_eq!(calls, 2);

        for index in 0..40 {
            server.put_cache([index; 32], 1_000 + u64::from(index), Vec::new());
        }
        assert_eq!(server.cache.len(), MAXIMUM_CACHE_ENTRIES);
        assert!(!server.cache.contains_key(&[0; 32]));
        assert!(server.cache.contains_key(&[39; 32]));
    }

    #[test]
    fn envelope_errors_are_answered_with_the_request_id() {
        let mut pi = Pi::new();
        let error = |response: Value| (response["id"].clone(), response["error"]["code"].clone());

        assert_eq!(
            pi.lora(json!({ "v": 1, "id": "p", "op": "ping", "body": {} })),
            json!({ "body": { "ready": true }, "id": "p", "status": "ok", "v": 1 })
        );
        assert_eq!(
            error(pi.lora(json!({ "v": 1, "id": "x", "op": "reboot", "body": {} }))),
            (json!("x"), json!("unsupported_lora_operation"))
        );
        assert_eq!(
            error(
                pi.lora(json!({ "v": 1, "id": "x", "op": "pair", "body": { "button_id": "b" } }))
            ),
            (json!("x"), json!("unsupported_lora_operation"))
        );
        assert_eq!(
            error(pi.lora(json!({ "v": 1, "id": "bad id", "op": "ping", "body": {} }))),
            (json!("bad id"), json!("invalid_lora_request_id"))
        );
        assert_eq!(
            error(pi.lora(json!({ "v": 2, "id": "x", "op": "ping", "body": {} }))),
            (json!("x"), json!("invalid_lora_request"))
        );
        assert_eq!(
            error(pi.lora(json!({ "v": 1, "id": "x", "op": "ping" }))),
            (json!("x"), json!("invalid_lora_request"))
        );
        assert_eq!(
            error(pi.lora(json!([1, 2]))),
            (Value::Null, json!("invalid_lora_request"))
        );
        assert_eq!(
            error(pi.lora(pair_request("closed"))),
            (json!("closed"), json!("pairing_window_closed"))
        );
        let numeric =
            json!({ "v": 1, "id": "n", "op": "pair", "body": { "button_id": 7, "name": "x" } });
        assert_eq!(
            error(pi.lora(numeric.clone())),
            (json!("n"), json!("pairing_window_closed"))
        );
        pi.call(
            "remote_button.pairing.begin",
            json!({ "duration_seconds": 30 }),
        )
        .unwrap();
        assert_eq!(
            error(pi.lora(numeric)),
            (json!("n"), json!("invalid_button_id"))
        );

        let mut ops = |op: &str, body: Value| pi.call(op, body);
        let too_large = handle(&[b' '; 256], &mut ops).unwrap();
        assert_eq!(
            too_large,
            br#"{"error":{"code":"lora_packet_too_large"},"id":null,"status":"error","v":1}"#
        );
        assert_eq!(
            handle(b"{not json", &mut ops).unwrap(),
            br#"{"error":{"code":"invalid_lora_request"},"id":null,"status":"error","v":1}"#
        );
    }

    #[test]
    fn radio_failures_degrade_the_receiver() {
        let mut server = Server::new(Some(868_100_000));
        assert_eq!(server.status().status()["state"], "starting");
        server.opened(Err("{:unexpected_sx1276_version, 0}"));
        let status = server.status().status();
        assert_eq!(status["state"], "unavailable");
        assert_eq!(status["last_error"], "{:unexpected_sx1276_version, 0}");

        server.opened(Ok(()));
        let mut ops = |_: &str, _: Value| -> Result<Value, Value> { Ok(json!({})) };
        let mut radio = FakeRadio {
            receive_error: Some("spi".into()),
            ..FakeRadio::default()
        };
        assert_eq!(server.poll(&mut radio, 0, &mut ops), ERROR_POLL_INTERVAL);
        assert_eq!(server.status().status()["state"], "degraded");

        let ping = json!({ "v": 1, "id": "p", "op": "ping", "body": {} })
            .to_string()
            .into_bytes();
        radio.transmit_error = Some(":lora_transmit_timeout".into());
        radio.packets.push_back(ping.clone());
        server.poll(&mut radio, 0, &mut ops);
        let status = server.status().status();
        assert_eq!(
            (status["state"].clone(), status["packets_received"].clone()),
            (json!("degraded"), json!(0))
        );
        assert_eq!(status["last_error"], ":lora_transmit_timeout");

        radio.transmit_error = None;
        radio.packets.push_back(ping);
        server.poll(&mut radio, 0, &mut ops);
        let status = server.status().status();
        assert_eq!(
            (status["state"].clone(), status["last_error"].clone()),
            (json!("listening"), Value::Null)
        );
    }
}
