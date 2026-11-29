//! HTTP surface (`RobineWakeWeb.Router`): same paths, plugs, JSON envelopes
//! and status codes, over the device operations of [`Host`].

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::Router;
use chrono::Utc;
use futures::stream::{self, Stream, StreamExt};
use robine_api::Device;
use robine_core::Alarm;
use serde_json::{json, Value};
use sha2::Digest;
use tokio_stream::wrappers::BroadcastStream;
use tower_http::services::ServeDir;

use crate::host::Host;
use crate::mcp::{self, RateLimiter, Reply};

pub struct App {
    pub host: Arc<Host>,
    pub web_dir: PathBuf,
    /// `RobineWakeWeb.CSRF`: one token per boot.
    pub csrf_token: String,
    pub mcp_limiter: RateLimiter,
    /// `mcp_allowed_origins`.
    pub mcp_allowed_origins: Vec<String>,
}

type Shared = Arc<App>;

const LEGACY_PAGE: &str = include_str!("legacy.html");

pub fn csrf_token() -> String {
    use base64::Engine;
    let mut bytes = [0u8; 32];
    for chunk in bytes.chunks_mut(16) {
        chunk.copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub fn router(app: Shared) -> Router {
    // Plug.Static serves the Expo bundle before the router; anything else
    // the router does not know is a JSON 404.
    let assets = ServeDir::new(&app.web_dir).fallback(axum::routing::any(not_found).with_state(app.clone()));

    Router::new()
        .route("/health", get(health))
        .route("/api/v1/command", post(command))
        .route("/api/v1/events", get(events))
        .route("/mcp", get(mcp_get).post(mcp_post))
        .route("/setup", get(|| async { redirect("/") }))
        .route("/api/setup", post(|| async { json(410, json!({ "state": "local_access", "next": "/" })) }))
        .route("/", get(web_index))
        .route("/matin", get(web_index))
        .route("/soir", get(web_index))
        .route("/alarmes", get(web_index))
        .route("/reveil", get(web_index))
        .route("/legacy", get(legacy))
        .route("/beta", get(|| async { redirect("/") }))
        .route("/api/state", get(state))
        .route("/api/breathing/start", post(|app, bytes| breathing(app, "start", bytes)))
        .route("/api/breathing/volume", post(|app, bytes| breathing(app, "volume", bytes)))
        .route("/api/breathing/stop", post(|app, bytes| breathing(app, "stop", bytes)))
        .route("/api/alarms", get(list_alarms).post(create_alarm))
        .route("/api/sounds", get(list_sounds).post(import_sound))
        .route("/api/export", get(export))
        .route("/api/diagnostics", get(diagnostics))
        .route("/api/alarms/preview", post(preview_alarm))
        .route("/api/alarms/{id}", patch(update_alarm).delete(delete_alarm))
        .route("/api/alarms/{id}/trigger", post(trigger_alarm))
        .route("/api/alarms/{id}/trigger-strong", post(trigger_strong))
        .route("/api/session/snooze", post(snooze))
        .route("/api/session/dismiss", post(dismiss))
        .route("/api/settings/smartphone-dismiss", patch(smartphone_dismiss))
        .route("/api/settings/night-radio", patch(night_radio))
        .route("/api/simulation/observation", post(not_found))
        .route("/api/camera/calibrate", post(not_found))
        .route("/api/time/confirm", post(confirm_time))
        .route("/api/remote-button/pairing", post(begin_pairing))
        .route("/api/remote-button/{id}", delete(remove_button))
        .route("/api/history", delete(erase_history))
        .route("/api/factory-reset", post(factory_reset))
        .fallback_service(assets)
        .layer(middleware::from_fn_with_state(app.clone(), protect_csrf))
        .with_state(app)
}

// ----- Helpers ---------------------------------------------------------------

fn json(status: u16, payload: Value) -> Response {
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        [(header::CONTENT_TYPE, "application/json")],
        payload.to_string(),
    )
        .into_response()
}

fn no_content() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

fn redirect(to: &'static str) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, to)], "").into_response()
}

/// `error_response/1`: the HTTP status and code of a v1 reason.
fn error_response(reason: &str) -> (u16, &str) {
    match reason {
        "not_found" => (404, "not_found"),
        "revision_conflict" | "active_session" | "no_active_session" | "smartphone_dismiss_setting_locked"
        | "snooze_limit" | "snooze_disabled" => (409, reason),
        "smartphone_dismiss_disabled" => (403, reason),
        "rate_limited" => (429, reason),
        "remote_button_not_paired" | "pairing_window_closed" => (404, reason),
        "invalid_pairing_duration" | "invalid_button_id" | "invalid_button_name" | "invalid_remote_button_counter"
        | "invalid_remote_button_signature" | "invalid_remote_button_command" => (422, reason),
        "camera_not_detected" | "rpicam_still_not_found" | "use_submit_frame_on_host" => {
            (503, "capability_unavailable")
        }
        "invalid_sound" | "invalid_sound_id" | "invalid_size_or_digest" | "invalid_wave" | "not_pcm"
        | "unsupported_channels" | "unsupported_sample_rate" | "unsupported_bit_depth" | "invalid_format_sizes"
        | "invalid_file_sizes" => (422, "invalid_sound"),
        _ => (500, "internal_error"),
    }
}

/// `api_error/2` for a reason given as a v1 atom.
fn api_error_code(reason: &str) -> Response {
    let (status, code) = error_response(reason);
    json(status, json!({ "error": { "code": code, "details": reason } }))
}

/// `api_error/2` for a device error `{code, details}`.
fn api_error(error: Value) -> Response {
    let code = error["code"].as_str().unwrap_or("internal_error");
    if code == "validation_failed" {
        return json(422, json!({ "error": { "code": code, "details": error["details"] } }));
    }
    api_error_code(code)
}

async fn not_found() -> Response {
    api_error_code("not_found")
}

/// The JSON body (`Plug.Parsers`): an empty or absent body is `%{}`.
fn body_params(bytes: &Bytes) -> Result<Value, Response> {
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(value @ Value::Object(_)) => Ok(value),
        // Plug wraps a non-object JSON body under `_json`.
        Ok(other) => Ok(json!({ "_json": other })),
        Err(_) => Err((StatusCode::BAD_REQUEST, "Malformed JSON").into_response()),
    }
}

/// Runs a device operation off the async runtime (the guide light answers
/// over the UART).
async fn call(app: &Shared, op: &'static str, body: Value) -> Result<Value, Value> {
    let host = app.host.clone();
    tokio::task::spawn_blocking(move || host.call(op, body))
        .await
        .unwrap_or_else(|_| Err(json!({ "code": "internal_error" })))
}

/// `alarm_json/1`.
pub fn alarm_json(alarm: &Alarm) -> Value {
    let now = Utc::now();
    let occurrences: Vec<Value> = if alarm.enabled {
        alarm
            .next_occurrences(5, now)
            .iter()
            .map(|at| json!(at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)))
            .collect()
    } else {
        Vec::new()
    };
    let mut map = alarm.to_map();
    map.insert("next_occurrences".into(), Value::Array(occurrences));
    Value::Object(map)
}

/// `Settings.list_alarms/0` as `alarm_json/1`.
pub fn alarms_json(device: &Device) -> Vec<Value> {
    device.alarms().iter().map(alarm_json).collect()
}

/// `Alarm.new/1` then `alarm_json/1`, or the validation error.
pub fn preview(attrs: &Value) -> Result<Value, Value> {
    Alarm::new(attrs, Utc::now())
        .map(|alarm| alarm_json(&alarm))
        .map_err(|errors| json!({ "code": "validation_failed", "details": errors }))
}

fn download_json(filename: &str, payload: &Value) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/json".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{filename}\"")),
        ],
        format!("{}\n", serde_json::to_string_pretty(payload).unwrap()),
    )
        .into_response()
}

// ----- Plugs -----------------------------------------------------------------

/// `protect_csrf/2`: writes outside the command API and MCP carry the
/// per-boot token.
async fn protect_csrf(State(app): State<Shared>, request: Request, next: Next) -> Response {
    let exempt = matches!(*request.method(), Method::GET | Method::HEAD | Method::OPTIONS)
        || matches!(request.uri().path(), "/mcp" | "/api/v1/command");
    if !exempt {
        let candidate = request.headers().get_all("x-csrf-token").iter().collect::<Vec<_>>();
        let valid = candidate.len() == 1
            && candidate[0].as_bytes().len() == app.csrf_token.len()
            && constant_time_eq(candidate[0].as_bytes(), app.csrf_token.as_bytes());
        if !valid {
            return json(403, json!({ "error": { "code": "csrf_failed" } }));
        }
    }
    next.run(request).await
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len() && left.iter().zip(right).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

// ----- Routes ----------------------------------------------------------------

async fn health(State(app): State<Shared>) -> Response {
    json(200, app.host.health())
}

async fn command(State(app): State<Shared>, bytes: Bytes) -> Response {
    let host = app.host.clone();
    let response = tokio::task::spawn_blocking(move || host.command(&bytes))
        .await
        .unwrap_or_else(|_| br#"{"v":1,"id":null,"status":"error","error":{"code":"internal_error"}}"#.to_vec());
    (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], response).into_response()
}

async fn events(State(app): State<Shared>, headers: HeaderMap) -> impl IntoResponse {
    let last_event_id = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    let subscription = app.host.events().subscribe(last_event_id);

    let ready = SseEvent::default().id(subscription.sequence.to_string()).event("ready").data(
        json!({ "v": 1, "id": subscription.sequence, "event": "ready", "at": null, "data": null }).to_string(),
    );
    let replay = subscription.replay.into_iter().map(sse_event);
    let live = BroadcastStream::new(subscription.receiver)
        .filter_map(|received| async move { received.ok().map(sse_event) });

    let body: std::pin::Pin<Box<dyn Stream<Item = Result<SseEvent, Infallible>> + Send>> =
        Box::pin(stream::once(async { ready }).chain(stream::iter(replay)).chain(live).map(Ok));

    (
        [
            (header::CACHE_CONTROL, "no-cache, no-transform"),
            (header::CONNECTION, "keep-alive"),
        ],
        Sse::new(body).keep_alive(
            axum::response::sse::KeepAlive::new()
                .interval(std::time::Duration::from_secs(15))
                .text("keep-alive"),
        ),
    )
}

fn sse_event(event: crate::events::Event) -> SseEvent {
    let data = json!({ "v": 1, "id": event.id, "event": event.event, "at": event.at, "data": event.data });
    SseEvent::default().id(event.id.to_string()).event(event.event).data(data.to_string())
}

async fn mcp_get() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")], "").into_response()
}

/// `same_origin?/2`: the scheme (plain HTTP here), the host of the Host
/// header and the port the server listens on.
fn same_origin(headers: &HeaderMap, origin: &str, listen_port: u16) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|value| value.to_str().ok()) else {
        return false;
    };
    let request_host = host.rsplit_once(':').map_or(host, |(name, _)| name);
    let (scheme, rest) = match origin.split_once("://") {
        Some((scheme @ ("http" | "https"), rest)) => (scheme, rest),
        _ => return false,
    };
    if scheme != "http" || rest.is_empty() || rest.contains(['/', '?', '#']) {
        return false;
    }
    let (name, port) = match rest.rsplit_once(':') {
        Some((name, port)) => match port.parse::<u16>() {
            Ok(port) => (name, port),
            Err(_) => return false,
        },
        None => (rest, 80),
    };
    name.eq_ignore_ascii_case(request_host) && port == listen_port
}

async fn mcp_post(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    // validate_mcp_origin/2
    let origins: Vec<_> = headers.get_all(header::ORIGIN).iter().collect();
    match origins.as_slice() {
        [] => {}
        [origin] => {
            let origin = origin.to_str().unwrap_or_default();
            if !same_origin(&headers, origin, app.host.http_port()) && !app.mcp_allowed_origins.iter().any(|allowed| allowed == origin) {
                return json(403, json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32_000, "message": "Origin not allowed" } }));
            }
        }
        _ => return (StatusCode::BAD_REQUEST, "Invalid Origin header").into_response(),
    }
    let message: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    // rate_limit_mcp/2
    if !app.mcp_limiter.allow(peer.ip()) {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let mut response = json(429, json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32_000, "message": "MCP request rate limit exceeded" } }));
        response.headers_mut().insert(header::RETRY_AFTER, "60".parse().unwrap());
        return response;
    }
    let content_type = headers.get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok()).unwrap_or_default();
    if content_type.split(';').next().unwrap_or_default().trim() != "application/json" {
        return (StatusCode::UNSUPPORTED_MEDIA_TYPE, "MCP requests must use application/json").into_response();
    }
    let accepted: Vec<String> = headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|value| value.split(';').next().unwrap_or_default().trim().to_string())
        .collect();
    if !accepted.iter().any(|value| value == "application/json")
        || !accepted.iter().any(|value| value == "text/event-stream")
    {
        return (
            StatusCode::NOT_ACCEPTABLE,
            [(header::ACCEPT, "application/json, text/event-stream")],
            "MCP clients must accept application/json and text/event-stream",
        )
            .into_response();
    }
    if serde_json::from_slice::<Value>(&bytes).is_err() {
        return (StatusCode::BAD_REQUEST, "Malformed JSON").into_response();
    }
    let protocol = headers.get("mcp-protocol-version").and_then(|value| value.to_str().ok()).map(String::from);
    let host = app.host.clone();
    let reply = tokio::task::spawn_blocking(move || mcp::handle(&host, &message, protocol.as_deref()))
        .await
        .unwrap_or(Reply::Response(500, json!({})));
    match reply {
        Reply::Accepted(status) => StatusCode::from_u16(status).unwrap().into_response(),
        Reply::Response(status, payload) => json(status, payload),
    }
}

async fn web_index(State(app): State<Shared>) -> Response {
    match tokio::fs::read(app.web_dir.join("index.html")).await {
        Ok(contents) => (
            [(header::CONTENT_TYPE, "text/html"), (header::CACHE_CONTROL, "no-cache")],
            contents,
        )
            .into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "Expo web bundle is not available").into_response(),
    }
}

async fn legacy(State(app): State<Shared>) -> Response {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        LEGACY_PAGE.replace("{{CSRF_TOKEN}}", &app.csrf_token),
    )
        .into_response()
}

async fn state(State(app): State<Shared>) -> Response {
    let (alarms, sessions, active_session, smartphone, remote_button) = app.host.with_device(|device, _| {
        (
            alarms_json(device),
            device.recent_sessions(20),
            device.active_session(),
            device.smartphone_dismiss(),
            device.remote_button_status(&robine_api::Context {
                now: Utc::now(),
                monotonic_ms: app.host.monotonic_ms(),
                clock_trusted: app.host.clock_trusted(),
                ipv4: None,
            }),
        )
    });
    json(
        200,
        json!({
            "health": app.host.health(),
            "alarms": alarms,
            "sessions": sessions,
            "active_session": active_session,
            "smartphone_dismiss": smartphone,
            "breathing": app.host.breathing_status(),
            "remote_button": remote_button,
            "lora": app.host.lora_status(),
            "night_radio": app.host.night_radio_status(),
        }),
    )
}

async fn list_alarms(State(app): State<Shared>) -> Response {
    json(200, json!({ "data": app.host.with_device(|device, _| alarms_json(device)) }))
}

async fn list_sounds(State(app): State<Shared>) -> Response {
    json(200, json!({ "data": app.host.sounds().list() }))
}

async fn import_sound(State(app): State<Shared>, bytes: Bytes) -> Response {
    let body = match body_params(&bytes) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let text = |key: &str| body.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    match app.host.sounds().import_base64(&text("id"), &text("data_base64"), &text("sha256")) {
        Ok(metadata) => {
            app.host.sounds_changed();
            json(201, json!({ "data": metadata }))
        }
        Err(error) => api_error_code(error.code()),
    }
}

/// `Settings.export_configuration/0`.
fn configuration(app: &Shared) -> Value {
    let (alarms, smartphone) = app.host.with_device(|device, _| {
        let mut alarms: Vec<Alarm> = device.alarms().to_vec();
        alarms.sort_by(|a, b| a.local_time.cmp(&b.local_time).then(a.id.cmp(&b.id)));
        let alarms: Vec<Value> = alarms.iter().map(|alarm| Value::Object(alarm.to_map())).collect();
        (alarms, device.smartphone_dismiss()["enabled"].clone())
    });
    let night_radio = app.host.night_radio_status();
    json!({
        "format": "robine-wake-configuration",
        "format_version": 1,
        "exported_at": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        "alarms": alarms,
        "detection_profile": null,
        "smartphone_dismiss_enabled": smartphone,
        "night_radio": {
            "enabled": night_radio["enabled"],
            "start": night_radio["start"],
            "end": night_radio["end"],
            "timezone": night_radio["timezone"],
        },
    })
}

async fn export(State(app): State<Shared>) -> Response {
    download_json("robine-wake-configuration.json", &configuration(&app))
}

/// `Diagnostics.build/0`.
async fn diagnostics(State(app): State<Shared>) -> Response {
    let sessions = app.host.with_device(|device, _| device.recent_sessions(100));
    let files = json!({
        "configuration.json": configuration(&app),
        "health.json": app.host.health(),
        "metrics.json": app.host.event_log().metrics(),
        "recent_events.json": app.host.event_log().recent(100, Utc::now()),
        "recent_sessions.json": sessions,
    });
    let mut manifest: Vec<Value> = files
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, value)| {
            let encoded = serde_json::to_vec(value).unwrap();
            json!({ "name": name, "bytes": encoded.len(), "sha256": hex::encode(sha2::Sha256::digest(&encoded)) })
        })
        .collect();
    manifest.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    download_json(
        "robine-wake-diagnostics.json",
        &json!({
            "format": "robine-wake-diagnostics",
            "format_version": 1,
            "generated_at": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            "manifest": manifest,
            "files": files,
        }),
    )
}

macro_rules! body {
    ($bytes:expr) => {
        match body_params(&$bytes) {
            Ok(body) => body,
            Err(response) => return response,
        }
    };
}

/// `/api/breathing/*`: `{data: status}`, or the v1 error of the reason.
async fn breathing(State(app): State<Shared>, action: &'static str, bytes: Bytes) -> Response {
    let body = body!(bytes);
    let host = app.host.clone();
    match tokio::task::spawn_blocking(move || host.breathing(action, &body)).await {
        Ok(Ok(status)) => json(200, json!({ "data": status })),
        Ok(Err(reason)) => api_error_code(reason),
        Err(_) => api_error_code("internal_error"),
    }
}

async fn preview_alarm(bytes: Bytes) -> Response {
    let body = body!(bytes);
    match preview(&body) {
        Ok(alarm) => json(200, json!({ "data": alarm })),
        Err(error) => api_error(error),
    }
}

async fn create_alarm(State(app): State<Shared>, bytes: Bytes) -> Response {
    let body = body!(bytes);
    match call(&app, "alarm.create", body).await {
        Ok(alarm) => json(201, json!({ "data": alarm })),
        Err(error) => api_error(error),
    }
}

async fn update_alarm(State(app): State<Shared>, Path(id): Path<String>, bytes: Bytes) -> Response {
    let body = body!(bytes);
    match call(&app, "alarm.update", json!({ "alarm_id": id, "alarm": body })).await {
        Ok(alarm) => json(200, json!({ "data": alarm })),
        Err(error) => api_error(error),
    }
}

async fn delete_alarm(State(app): State<Shared>, Path(id): Path<String>, bytes: Bytes) -> Response {
    let body = body!(bytes);
    match call(&app, "alarm.delete", json!({ "alarm_id": id, "revision": body["revision"] })).await {
        Ok(_) => no_content(),
        // Settings.delete_alarm/2 with a missing revision is a conflict.
        Err(error) if error["code"] == "invalid_body" => api_error_code("revision_conflict"),
        Err(error) => api_error(error),
    }
}

async fn trigger_alarm(State(app): State<Shared>, Path(id): Path<String>) -> Response {
    match call(&app, "alarm.trigger", json!({ "alarm_id": id })).await {
        Ok(_) => json(202, json!({ "state": "starting" })),
        Err(error) => api_error(error),
    }
}

async fn trigger_strong(State(app): State<Shared>, Path(id): Path<String>) -> Response {
    match call(&app, "alarm.trigger_strong", json!({ "alarm_id": id })).await {
        Ok(_) => json(202, json!({ "state": "starting", "phase": "strong" })),
        Err(error) => api_error(error),
    }
}

async fn snooze(State(app): State<Shared>) -> Response {
    match call(&app, "session.snooze", json!({})).await {
        Ok(session) => json(200, json!({ "data": session })),
        Err(error) => api_error(error),
    }
}

async fn dismiss(State(app): State<Shared>) -> Response {
    match call(&app, "session.dismiss", json!({})).await {
        Ok(session) => json(200, json!({ "data": session })),
        Err(error) => api_error(error),
    }
}

async fn smartphone_dismiss(State(app): State<Shared>, bytes: Bytes) -> Response {
    let body = body!(bytes);
    match call(&app, "settings.smartphone_dismiss.set", json!({ "enabled": body["enabled"] })).await {
        Ok(result) => json(200, json!({ "data": { "enabled": result["enabled"], "locked": false } })),
        Err(error) if error["code"] == "invalid_body" => {
            json(422, json!({ "error": { "code": "validation_failed", "details": { "enabled": "must be a boolean" } } }))
        }
        Err(error) => api_error(error),
    }
}

async fn night_radio(State(app): State<Shared>, bytes: Bytes) -> Response {
    let body = body!(bytes);
    match call(&app, "settings.night_radio.set", body).await {
        Ok(_) => json(200, json!({ "data": app.host.night_radio_status() })),
        Err(error) => api_error(error),
    }
}

async fn confirm_time(State(app): State<Shared>) -> Response {
    let _ = call(&app, "clock.confirm", json!({})).await;
    json(200, json!({ "data": app.host.health()["clock"] }))
}

async fn begin_pairing(State(app): State<Shared>, bytes: Bytes) -> Response {
    let body = body!(bytes);
    let duration = match &body["duration_seconds"] {
        Value::Null => json!(120),
        other => other.clone(),
    };
    match call(&app, "remote_button.pairing.begin", json!({ "duration_seconds": duration })).await {
        Ok(status) => json(200, json!({ "data": status })),
        Err(error) => api_error(error),
    }
}

async fn remove_button(State(app): State<Shared>, Path(id): Path<String>) -> Response {
    match call(&app, "remote_button.remove", json!({ "button_id": id })).await {
        Ok(_) => no_content(),
        Err(error) => api_error(error),
    }
}

async fn erase_history(State(app): State<Shared>) -> Response {
    match call(&app, "history.erase", json!({})).await {
        Ok(_) => no_content(),
        Err(error) => api_error(error),
    }
}

async fn factory_reset(State(app): State<Shared>, bytes: Bytes) -> Response {
    let body = body!(bytes);
    if body["confirmation"] != "RESET" {
        return json(422, json!({ "error": { "code": "confirmation_required" } }));
    }
    match call(&app, "device.factory_reset", json!({ "confirmation": "RESET" })).await {
        Ok(_) => json(200, json!({ "state": "factory_reset", "next": "/" })),
        Err(error) => api_error(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_map_to_the_router_statuses() {
        assert_eq!(error_response("not_found"), (404, "not_found"));
        assert_eq!(error_response("snooze_limit"), (409, "snooze_limit"));
        assert_eq!(error_response("smartphone_dismiss_disabled"), (403, "smartphone_dismiss_disabled"));
        assert_eq!(error_response("pairing_window_closed"), (404, "pairing_window_closed"));
        assert_eq!(error_response("not_pcm"), (422, "invalid_sound"));
        assert_eq!(error_response("camera_not_detected"), (503, "capability_unavailable"));
        assert_eq!(error_response("light_timeout"), (500, "internal_error"));
    }

    #[test]
    fn mcp_same_origin_follows_the_host_header() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "Robine-Wake.local:4000".parse().unwrap());
        assert!(same_origin(&headers, "http://robine-wake.local:4000", 4000));
        assert!(!same_origin(&headers, "http://robine-wake.local", 4000), "port 80 is not the server's");
        assert!(!same_origin(&headers, "http://evil.example:4000", 4000));
        assert!(!same_origin(&headers, "https://robine-wake.local:4000", 4000), "the server is plain HTTP");
        assert!(!same_origin(&headers, "http://robine-wake.local:4000/x", 4000));
    }
}
