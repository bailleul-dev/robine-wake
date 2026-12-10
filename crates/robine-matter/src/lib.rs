//! A minimal Matter controller for one dimmer (ACC-005).
//!
//! The Pi is the only controller of the room's dimmer: it commissions it
//! (over the network, or over Bluetooth LE for a factory-fresh one that must
//! first be given the Wi-Fi), then drives its Level Control cluster.
//!
//! This crate is the only place that names rs-matter's types. The daemon sees
//! a [`Dimmer`]: a handle on a thread of its own, which never blocks its
//! caller and whose failures never reach the alarm.

mod actor;
#[cfg(feature = "ble")]
mod ble;
mod store;

use std::net::SocketAddrV6;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What the dimmer is told (Level Control, endpoint of the pairing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LevelCommand {
    /// `MoveToLevelWithOnOff`: `level` (1 to 254) reached in `transition_ds`
    /// tenths of a second.
    Move { level: u8, transition_ds: u16 },
    /// `Off`.
    Off,
    /// `On`: the dimmer goes to its `OnLevel`, as with its own switch.
    On,
}

/// How the dimmer to commission is reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// The network first, for a dimmer already on it, then Bluetooth LE.
    Auto,
    /// Bluetooth LE: a factory-fresh dimmer, given the Wi-Fi network.
    Ble,
    /// The network only: a dimmer another controller put in pairing mode.
    Ip,
}

/// The Wi-Fi network a dimmer commissioned over Bluetooth LE is given.
#[derive(Clone)]
pub struct Wifi {
    pub ssid: String,
    pub passphrase: String,
}

pub struct PairRequest {
    /// The QR payload (`MT:...`) or the 11 or 21 digit code of the label.
    pub code: String,
    pub transport: Transport,
    pub wifi: Option<Wifi>,
    /// Where the dimmer is, when the caller knows: mDNS is not asked.
    pub address: Option<SocketAddrV6>,
    /// The endpoint of the dimmer that holds Level Control.
    pub endpoint: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Unpaired,
    /// Paired, not reached yet since the start.
    Connecting,
    Up,
    Down,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub node_id: u64,
    pub endpoint: u16,
    pub min_level: Option<u8>,
    pub max_level: Option<u8>,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
}

/// The pairing in progress, or how the last one ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pairing {
    /// `preparing`, `scanning`, `pase`, `commissioning`, `wifi_sending`,
    /// `wifi_joining`, `case`, `done` or `failed`.
    pub stage: &'static str,
    /// Why it failed, as an error code of the API.
    pub error: Option<&'static str>,
    /// What the Matter stack said, for the diagnostics.
    pub detail: Option<String>,
}

/// How long the dimmer stays open to a second controller.
pub const SHARE_SECS: u16 = 600;

/// The dimmer opened to a second controller, which pairs with `code` over the
/// network while this one keeps driving it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Share {
    /// The 11 digit setup code the other controller is given.
    pub code: String,
    /// `opening`, `open` or `failed`. The code works once `open`.
    pub stage: &'static str,
    /// What the Matter stack said, when it failed.
    pub detail: Option<String>,
    /// When the dimmer closes again.
    pub until: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub link: Link,
    pub device: Option<Device>,
    /// Level of the last command the dimmer acknowledged, 0 once off.
    pub level: Option<u8>,
    /// The level it was last read at, as long as nothing was sent since:
    /// where its own switch, or someone else, left it.
    pub found: Option<u8>,
    pub pairing: Option<Pairing>,
    /// The last sharing asked for, while its time lasts.
    pub share: Option<Share>,
    /// Why the dimmer is not reached, while it is not.
    pub last_error: Option<String>,
}

/// What the owner of the dimmer is told as things happen. Called from the
/// Matter thread: it must not block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The status changed.
    Changed,
    Paired,
    Removed,
    PairingFailed(&'static str),
    /// The dimmer no longer answers.
    LinkLost(String),
    LinkBack,
}

pub struct Config {
    /// File of the pairing.
    pub state_path: PathBuf,
    pub notify: Box<dyn Fn(Event) + Send + Sync>,
    /// Brings Bluetooth LE up (`true`) before a dimmer is looked for over
    /// it, and gives it back (`false`) once that pairing ended; `false` from
    /// it means there is no Bluetooth LE to be had. Called from the Matter
    /// thread, which waits for it. `None`: Bluetooth LE is there as it is.
    pub ble_window: Option<Box<dyn Fn(bool) -> bool + Send + Sync>>,
}

/// The setup code is not one of Matter's.
#[derive(Debug, PartialEq, Eq)]
pub struct InvalidSetupCode;

/// Whether `code` is a Matter setup code: a QR payload or a manual pairing
/// code, check digit included.
pub fn check_setup_code(code: &str) -> Result<(), InvalidSetupCode> {
    actor::parse_setup_code(code).map(|_| ()).map_err(|_| InvalidSetupCode)
}

/// Whether this build can commission over Bluetooth LE.
pub const fn ble_supported() -> bool {
    cfg!(feature = "ble")
}

pub(crate) enum Request {
    Pair(PairRequest),
    Unpair,
    /// Open the dimmer to a second controller.
    Share { passcode: u32, discriminator: u16 },
    /// A command waits in the slot.
    Command,
}

pub(crate) struct Shared {
    pub config: Config,
    pub status: Mutex<Status>,
    /// The latest command, not a queue: targets are absolute, an older one
    /// is of no use once a newer one exists.
    pub slot: Mutex<Option<LevelCommand>>,
    pub pairing: AtomicBool,
    pub cancel: AtomicBool,
    /// The `OnLevel` the dimmer must hold, and the one it was last given.
    pub on_level: Mutex<OnLevel>,
}

/// The level the dimmer turns on at, from its own switch or an `On`.
#[derive(Default)]
pub(crate) struct OnLevel {
    pub wanted: Option<u8>,
    pub written: Option<u8>,
}

impl OnLevel {
    /// What the dimmer must still be given.
    pub fn owed(&self) -> Option<u8> {
        self.wanted.filter(|wanted| self.written != Some(*wanted))
    }
}

impl Shared {
    pub fn update(&self, change: impl FnOnce(&mut Status)) {
        let changed = {
            let mut status = self.status.lock().unwrap();
            let before = status.clone();
            change(&mut status);
            *status != before
        };
        if changed {
            (self.config.notify)(Event::Changed);
        }
    }

    pub fn stage(&self, stage: &'static str) {
        self.update(|status| status.pairing = Some(Pairing { stage, error: None, detail: None }));
    }
}

struct Thread {
    requests: async_channel::Sender<Request>,
    started: Instant,
}

/// A passcode nobody can guess, none of those Matter forbids.
fn new_passcode() -> u32 {
    loop {
        let passcode = rand::random_range(1..99_999_999u32);
        if passcode % 11_111_111 != 0 && !matches!(passcode, 12_345_678 | 87_654_321) {
            return passcode;
        }
    }
}

/// The room's dimmer. Its Matter stack runs on a thread of its own, started
/// when there is a pairing to restore or to make.
pub struct Dimmer {
    shared: Arc<Shared>,
    thread: Mutex<Option<Thread>>,
}

/// A Matter thread that died is not restarted more often than this.
const RESTART_AFTER: Duration = Duration::from_secs(5);

impl Dimmer {
    pub fn new(config: Config) -> Dimmer {
        let stored = store::load(&config.state_path);
        let status = Status {
            link: if stored.is_some() { Link::Connecting } else { Link::Unpaired },
            device: stored.as_ref().map(actor::device_of),
            level: None,
            found: None,
            pairing: None,
            share: None,
            last_error: None,
        };
        let paired = stored.is_some();
        let dimmer = Dimmer {
            shared: Arc::new(Shared {
                config,
                status: Mutex::new(status),
                slot: Mutex::new(None),
                pairing: AtomicBool::new(false),
                cancel: AtomicBool::new(false),
                on_level: Mutex::new(OnLevel::default()),
            }),
            thread: Mutex::new(None),
        };
        if paired {
            dimmer.request(Request::Command);
        }
        dimmer
    }

    /// Hands `request` to the Matter thread, starting it (again) if needed.
    fn request(&self, request: Request) -> bool {
        let mut thread = self.thread.lock().unwrap();
        if thread.as_ref().is_some_and(|thread| thread.requests.is_closed()) {
            // It panicked or could not start: its pairing is still on disk.
            if thread.as_ref().is_some_and(|thread| thread.started.elapsed() < RESTART_AFTER) {
                return false;
            }
            *thread = None;
        }
        if thread.is_none() {
            let (requests, inbox) = async_channel::unbounded();
            let shared = self.shared.clone();
            let spawned = std::thread::Builder::new()
                .name("matter".into())
                // rs-matter's futures are large and live on this stack.
                .stack_size(4 * 1024 * 1024)
                .spawn(move || actor::run(shared, inbox));
            if spawned.is_err() {
                return false;
            }
            *thread = Some(Thread { requests, started: Instant::now() });
        }
        thread.as_ref().is_some_and(|thread| thread.requests.try_send(request).is_ok())
    }

    pub fn paired(&self) -> bool {
        self.shared.status.lock().unwrap().link != Link::Unpaired
    }

    /// Whether the dimmer answered its last command or check.
    pub fn link_up(&self) -> bool {
        self.shared.status.lock().unwrap().link == Link::Up
    }

    pub fn status(&self) -> Status {
        let mut status = self.shared.status.lock().unwrap().clone();
        status.share = status.share.filter(|share| Instant::now() < share.until);
        status
    }

    /// Opens the dimmer to a second controller for [`SHARE_SECS`]; the code
    /// and how it goes show in [`Status::share`]. Never blocks.
    pub fn share(&self) -> Result<(), &'static str> {
        if !self.paired() {
            return Err("dimmer_not_paired");
        }
        if !self.link_up() {
            return Err("light_unavailable");
        }
        let (passcode, discriminator) = (new_passcode(), rand::random_range(0..0x1000u16));
        let share = Share {
            code: actor::manual_code(passcode, discriminator),
            stage: "opening",
            detail: None,
            until: Instant::now() + Duration::from_secs(SHARE_SECS.into()),
        };
        self.shared.update(|status| status.share = Some(share));
        if self.request(Request::Share { passcode, discriminator }) {
            Ok(())
        } else {
            self.shared.update(|status| status.share = None);
            Err("light_unavailable")
        }
    }

    pub fn pairing(&self) -> bool {
        self.shared.pairing.load(Ordering::SeqCst)
    }

    /// Starts a pairing; its progress shows in [`Status::pairing`]. Refused
    /// with an error code of the API.
    pub fn pair(&self, mut request: PairRequest) -> Result<(), &'static str> {
        request.code = request.code.trim().to_string();
        check_setup_code(&request.code).map_err(|_| "invalid_setup_code")?;
        if self.paired() {
            return Err("dimmer_already_paired");
        }
        if self.shared.pairing.swap(true, Ordering::SeqCst) {
            return Err("dimmer_pairing_in_progress");
        }
        self.shared.cancel.store(false, Ordering::SeqCst);
        self.shared.stage("preparing");
        if self.request(Request::Pair(request)) {
            Ok(())
        } else {
            self.shared.pairing.store(false, Ordering::SeqCst);
            self.shared.update(|status| {
                status.pairing = Some(Pairing { stage: "failed", error: Some("dimmer_pairing_failed"), detail: None })
            });
            Err("dimmer_pairing_failed")
        }
    }

    /// Gives up the pairing in progress, rolling the dimmer back.
    pub fn cancel_pairing(&self) {
        if self.pairing() {
            self.shared.cancel.store(true, Ordering::SeqCst);
        }
    }

    /// Forgets the dimmer, telling it so if it can be reached.
    pub fn unpair(&self) -> Result<(), &'static str> {
        if !self.paired() {
            return Err("dimmer_not_paired");
        }
        let told = self.request(Request::Unpair);
        // Forgotten from now on for whoever asks; the Matter thread tells the
        // dimmer if it can, removes the file and reports `Removed`.
        self.shared.update(|status| {
            status.link = Link::Unpaired;
            status.device = None;
            status.level = None;
            status.found = None;
            status.share = None;
            status.last_error = None;
        });
        if !told {
            // No Matter thread: forgotten on this side at least.
            store::remove(&self.shared.config.state_path);
            (self.shared.config.notify)(Event::Removed);
        }
        Ok(())
    }

    /// The level the dimmer turns on at from its own switch (1 to 254). It
    /// is written once the dimmer answers, and again after every restart of
    /// this side. Never blocks.
    pub fn set_on_level(&self, level: u8) {
        let level = level.clamp(1, 254);
        let owed = {
            let mut on_level = self.shared.on_level.lock().unwrap();
            on_level.wanted = Some(level);
            on_level.owed().is_some()
        };
        if owed && self.paired() {
            self.request(Request::Command);
        }
    }

    /// The level the dimmer must go to. Never blocks; a command that cannot
    /// be delivered is dropped, the next one is an absolute target too.
    pub fn send(&self, command: LevelCommand) {
        if !self.paired() {
            return;
        }
        *self.shared.slot.lock().unwrap() = Some(command);
        // What was read is of no use from now on. Not through `update`: the
        // owner may call this holding what its `notify` takes.
        self.shared.status.lock().unwrap().found = None;
        self.request(Request::Command);
    }
}
