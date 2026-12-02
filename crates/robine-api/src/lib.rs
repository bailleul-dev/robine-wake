//! Robine Wake v1 command protocol (API-002), shared by every device build.
//!
//! Port of `RobineWake.Bluetooth.Command` restricted to sleep alarms, naps and
//! the authenticated remote button: the envelopes, operation names, body
//! shapes and error codes are those of the Elixir application, so the mobile
//! app and the remote button firmware talk to it unchanged.
//!
//! The crate is `no_std + alloc` and does no I/O. The caller owns the clock,
//! the network and the storage: it passes a [`Context`] to every call and
//! applies the returned [`Outcome`] (persist the snapshot, publish events).

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

mod breathing;
mod command;
mod dawn;
mod device;
mod dto;
mod light;
mod reading;
mod sunset;
pub mod sounds;

use alloc::vec::Vec;
use chrono::{DateTime, Utc};

pub use breathing::{Breathing, Cadence};
pub use command::{Extension, ExtensionError, NoExtension};
pub use dawn::Dawn;
pub use device::{AudioOutput, Device, SnapshotError};
pub use light::{
    parse_program, Easing, LightFade, LightLevel, LightScene, Rgb, MAX_PROGRAM_MS, MAX_TRANSITION_MS,
    PROGRAM_MAX_BRIGHTNESS,
};
pub use sounds::Sound;
pub use reading::Reading;
pub use sunset::Sunset;

/// Port of the HTTP command endpoint, shared with the Raspberry Pi build.
pub const DEFAULT_HTTP_PORT: u16 = 4000;

/// Server-sent event names understood by the mobile app.
pub const STATE_CHANGED: &str = "state.changed";
pub const SESSION_CHANGED: &str = "session.changed";

/// Static description of the device running the protocol.
#[derive(Clone, Debug)]
pub struct Platform {
    /// Hardware target reported in `state.get` (`esp32`, `rpi3`, …).
    pub target: &'static str,
    pub firmware_version: &'static str,
    pub http_port: u16,
    /// Sounds an alarm may reference, besides `default`.
    pub sounds: &'static [Sound],
    /// Whether a smartphone may stop a real (non-test) alarm. Off in
    /// production: the sleeper has to get up and press the remote button.
    pub remote_dismiss_enabled: bool,
    /// Whether the device can play sound at all.
    pub audio_available: bool,
    /// Name of a light wired to the device, which enables `light.set` and
    /// `light.get`.
    pub light: Option<&'static str>,
    /// Pixels of that light, which `light.get` reports one by one.
    pub light_pixels: usize,
    /// How the remote buttons reach the device, reported by
    /// `remote_button.status`.
    pub remote_button_transport: RemoteButtonTransport,
    /// Sizes bounded by the memory of the board.
    pub limits: Limits,
}

/// Radio link of the remote buttons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteButtonTransport {
    /// Buttons post `remote_button.dismiss` over Wi-Fi (ESP32).
    Wifi,
    /// LoRa gateway (`RobineWake.LoRa`, Raspberry Pi).
    Lora { frequency_hz: u32 },
}

/// Collection sizes. The Elixir firmware on the Raspberry Pi keeps 500
/// sessions and 256 idempotency entries with no alarm limit; the ESP32 has
/// to fit them in a few hundred kilobytes of RAM and flash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Alarms the device accepts (`validation_failed` beyond).
    pub max_alarms: usize,
    /// Wake sessions kept in the history, newest first (`Settings`).
    pub max_history: usize,
    /// Request ids remembered for idempotent replays (`CommandCache`).
    pub command_cache_entries: usize,
    /// Whether replayed read-only requests get their first response back
    /// (`CommandCache` keeps every response) or are executed again.
    pub cache_reads: bool,
}

impl Limits {
    /// The Elixir firmware's: `Enum.take(500)`, `@maximum_entries 256`.
    pub const PI: Limits = Limits {
        max_alarms: usize::MAX,
        max_history: 500,
        command_cache_entries: 256,
        cache_reads: true,
    };
    /// The ESP32's RAM and its persistent snapshot.
    pub const ESP32: Limits = Limits {
        max_alarms: 24,
        max_history: 20,
        command_cache_entries: 32,
        // A cached `state.get` is several kilobytes.
        cache_reads: false,
    };
}

/// Per-call view of the outside world.
#[derive(Clone, Copy, Debug)]
pub struct Context {
    pub now: DateTime<Utc>,
    /// Monotonic milliseconds, immune to clock corrections.
    pub monotonic_ms: u64,
    /// Whether `now` comes from NTP or a manual confirmation.
    pub clock_trusted: bool,
    /// Current IPv4 address, advertised as the HTTP endpoint.
    pub ipv4: Option<[u8; 4]>,
}

/// A guide light program the session asks for (`WakeSession.start_dawn/2`,
/// `light_off/1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LightProgram {
    Dawn { duration_ms: i64 },
    Off,
}

impl LightProgram {
    /// The `light.program` body.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            LightProgram::Dawn { duration_ms } => {
                serde_json::json!({ "program": "dawn", "duration_ms": duration_ms })
            }
            LightProgram::Off => serde_json::json!({ "program": "off" }),
        }
    }
}

/// Side effects the caller must apply after a call.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Guide light programs to start, in order.
    pub light: Vec<LightProgram>,
    /// Operational events of the wake session (`EventLog.emit/2` codes,
    /// `{session_id, alarm_id, correlation_id, payload}`), in order.
    pub log: Vec<(alloc::string::String, serde_json::Value)>,
    /// The persistent snapshot changed and must be saved.
    pub persist: bool,
    /// Events to publish to the server-sent event stream, in order.
    pub events: Vec<&'static str>,
    /// `clock.confirm` asked to trust the current time.
    pub clock_confirmed: bool,
}

impl Outcome {
    fn changed(&mut self, event: &'static str) {
        self.persist = true;
        self.publish(event);
    }

    fn publish(&mut self, event: &'static str) {
        if !self.events.contains(&event) {
            self.events.push(event);
        }
    }

    fn merge(&mut self, other: Outcome) {
        self.persist |= other.persist;
        self.clock_confirmed |= other.clock_confirmed;
        self.light.extend(other.light);
        self.log.extend(other.log);
        for event in other.events {
            self.publish(event);
        }
    }
}
