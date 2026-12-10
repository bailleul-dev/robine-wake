//! The Matter controller (`robine-matter`) behind the dimmer light.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use robine_matter::{Config, Dimmer, Event, Transport, Wifi};
use serde_json::{json, Value};

use crate::dimmer_light::{DimmerEvent, Driver, DriverStatus, Link, PairRequest};
use crate::dimmer_program::LevelCommand;

/// Bluetooth LE for the time of a pairing: `open(true)` brings BlueZ up,
/// `open(false)` gives the controller back.
pub struct BleWindow {
    pub open: Box<dyn Fn(bool) -> bool + Send + Sync>,
    /// Whether the board has a Bluetooth controller.
    pub available: Box<dyn Fn() -> bool + Send + Sync>,
}

struct MatterDriver {
    dimmer: Dimmer,
    /// Whether a dimmer can be reached over Bluetooth LE.
    ble: Option<Box<dyn Fn() -> bool + Send + Sync>>,
}

/// The controller whose pairing lives in `state_path`.
pub fn start(
    state_path: PathBuf,
    notify: Arc<dyn Fn(DimmerEvent) + Send + Sync>,
    window: Option<BleWindow>,
) -> Box<dyn Driver> {
    let (open, available) = match window.filter(|_| robine_matter::ble_supported()) {
        Some(window) => (Some(window.open), Some(window.available)),
        None => (None, None),
    };
    let ble = available;
    let dimmer = Dimmer::new(Config {
        state_path,
        ble_window: open,
        notify: Box::new(move |event| {
            notify(match event {
                Event::Paired => DimmerEvent::Paired,
                Event::Removed => DimmerEvent::Removed,
                Event::PairingFailed(code) => DimmerEvent::PairingFailed(code),
                // An outage is logged by who follows the light in place.
                Event::Changed | Event::LinkLost(_) | Event::LinkBack => DimmerEvent::Changed,
            })
        }),
    });
    Box::new(MatterDriver { dimmer, ble })
}

impl MatterDriver {
    fn ble(&self) -> bool {
        self.ble.as_ref().is_some_and(|available| available())
    }
}

impl Driver for MatterDriver {
    fn status(&self) -> DriverStatus {
        let status = self.dimmer.status();
        DriverStatus {
            link: match status.link {
                robine_matter::Link::Unpaired => Link::Unpaired,
                robine_matter::Link::Connecting => Link::Connecting,
                robine_matter::Link::Up => Link::Up,
                robine_matter::Link::Down => Link::Down,
            },
            min_level: status.device.as_ref().and_then(|device| device.min_level),
            max_level: status.device.as_ref().and_then(|device| device.max_level),
            device: status.device.as_ref().map_or(Value::Null, |device| {
                json!({
                    "endpoint": device.endpoint,
                    "min_level": device.min_level,
                    "max_level": device.max_level,
                    "vendor_id": device.vendor_id,
                    "product_id": device.product_id,
                })
            }),
            level: status.level,
            found: status.found,
            pairing: status.pairing.as_ref().map_or(Value::Null, |pairing| {
                json!({ "stage": pairing.stage, "error": pairing.error, "detail": pairing.detail })
            }),
            pairing_active: self.dimmer.pairing(),
            share: status.share.as_ref().map_or(Value::Null, |share| {
                json!({
                    "code": share.code,
                    "stage": share.stage,
                    "detail": share.detail,
                    "expires_in_s": share.until.saturating_duration_since(Instant::now()).as_secs(),
                })
            }),
            last_error: status.last_error,
        }
    }

    fn send(&self, command: LevelCommand) {
        self.dimmer.send(match command {
            LevelCommand::Move { level, transition_ds } => robine_matter::LevelCommand::Move { level, transition_ds },
            LevelCommand::Off => robine_matter::LevelCommand::Off,
        });
    }

    fn set_on_level(&self, level: u8) {
        self.dimmer.set_on_level(level);
    }

    fn pair(&self, request: PairRequest) -> Result<(), &'static str> {
        let ble = self.ble();
        let transport = match request.transport {
            "ble" if !ble => return Err("ble_unavailable"),
            "ble" => Transport::Ble,
            "ip" => Transport::Ip,
            _ if ble => Transport::Auto,
            _ => Transport::Ip,
        };
        robine_matter::check_setup_code(&request.code).map_err(|_| "invalid_setup_code")?;
        // A dimmer found over Bluetooth LE is given the network of the Pi,
        // unless the request names another one.
        let wifi = match transport {
            Transport::Ip => None,
            _ => request.wifi.or_else(crate::wifi_credentials::load),
        };
        if wifi.is_none() && transport == Transport::Ble {
            return Err("wifi_credentials_unavailable");
        }
        self.dimmer.pair(robine_matter::PairRequest {
            code: request.code,
            transport,
            wifi: wifi.map(|(ssid, passphrase)| Wifi { ssid, passphrase }),
            address: request.address,
            endpoint: request.endpoint,
        })
    }

    fn cancel_pairing(&self) {
        self.dimmer.cancel_pairing();
    }

    fn unpair(&self) -> Result<(), &'static str> {
        self.dimmer.unpair()
    }

    fn share(&self) -> Result<(), &'static str> {
        self.dimmer.share()
    }

    fn transports(&self) -> Vec<&'static str> {
        if self.ble() {
            vec!["ip", "ble"]
        } else {
            vec!["ip"]
        }
    }
}
