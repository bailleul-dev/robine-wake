//! The Matter controller (`robine-matter`) behind the dimmer light.

use std::path::PathBuf;
use std::sync::Arc;

use robine_matter::{Config, Dimmer, Event, Transport, Wifi};
use serde_json::{json, Value};

use crate::dimmer_light::{DimmerEvent, Driver, DriverStatus, Link, PairRequest};
use crate::dimmer_program::LevelCommand;

struct MatterDriver {
    dimmer: Dimmer,
}

/// The controller whose pairing lives in `state_path`.
pub fn start(state_path: PathBuf, notify: Arc<dyn Fn(DimmerEvent) + Send + Sync>) -> Box<dyn Driver> {
    let dimmer = Dimmer::new(Config {
        state_path,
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
    Box::new(MatterDriver { dimmer })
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
            pairing: status.pairing.as_ref().map_or(Value::Null, |pairing| {
                json!({ "stage": pairing.stage, "error": pairing.error, "detail": pairing.detail })
            }),
            pairing_active: self.dimmer.pairing(),
            last_error: status.last_error,
        }
    }

    fn send(&self, command: LevelCommand) {
        self.dimmer.send(match command {
            LevelCommand::Move { level, transition_ds } => robine_matter::LevelCommand::Move { level, transition_ds },
            LevelCommand::Off => robine_matter::LevelCommand::Off,
        });
    }

    fn pair(&self, request: PairRequest) -> Result<(), &'static str> {
        let transport = match request.transport {
            "ble" if !robine_matter::ble_supported() => return Err("ble_unavailable"),
            "ble" => Transport::Ble,
            "ip" => Transport::Ip,
            _ if robine_matter::ble_supported() => Transport::Auto,
            _ => Transport::Ip,
        };
        self.dimmer.pair(robine_matter::PairRequest {
            code: request.code,
            transport,
            wifi: request.wifi.map(|(ssid, passphrase)| Wifi { ssid, passphrase }),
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

    fn transports(&self) -> Vec<&'static str> {
        if robine_matter::ble_supported() {
            vec!["ip", "ble"]
        } else {
            vec!["ip"]
        }
    }
}
