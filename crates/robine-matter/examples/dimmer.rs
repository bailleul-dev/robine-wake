//! The Matter controller alone, without the daemon: for the trials of ACC-005
//! on a real dimmer, from a PC or from the Pi.
//!
//! ```text
//! dimmer pair <code> [auto|ble|ip]   commission the dimmer
//! dimmer status                      what is paired, and whether it answers
//! dimmer level <1-254> [tenths]      MoveToLevelWithOnOff
//! dimmer off                         Off
//! dimmer sweep                       a few levels from the lowest up, 3 s each
//! dimmer ramp <from> <to> <secs>     one transition, as long as that
//! dimmer breathe <level> <secs>      0-4-0-6 breaths under that level
//! dimmer unpair                      forget the dimmer, telling it so
//! ```
//!
//! The pairing is kept in `ROBINE_MATTER_STATE` (default
//! `./robine_matter_trial.json`). Over Bluetooth LE the Wi-Fi network given to
//! the dimmer is `ROBINE_WIFI_SSID` / `ROBINE_WIFI_PASSPHRASE`, as in the
//! repository's `.env` (`scripts/with-env`). BlueZ is used as it is: it must
//! be running with LE enabled. `ROBINE_MATTER_LOG=debug` shows the stack.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use robine_matter::{Config, Dimmer, Event, LevelCommand, PairRequest, Transport, Wifi};

struct Stderr;

impl log::Log for Stderr {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        eprintln!("[{} {}] {}", record.level(), record.target(), record.args());
    }

    fn flush(&self) {}
}

fn usage() -> ExitCode {
    eprintln!("usage: dimmer pair <code> [auto|ble|ip] | status | level <1-254> [tenths] | off | sweep | ramp <from> <to> <secs> | breathe <level> <secs> | unpair");
    ExitCode::from(2)
}

fn wait(what: &str, secs: u64, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done() {
        if Instant::now() >= deadline {
            eprintln!("timed out: {what}");
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Sends `command` and waits for the dimmer to acknowledge it.
fn tell(dimmer: &Dimmer, command: LevelCommand) -> bool {
    let expected = match command {
        LevelCommand::Move { level, .. } => level,
        LevelCommand::Off => 0,
        LevelCommand::On => return { dimmer.send(command); true },
    };
    let sent = Instant::now();
    dimmer.send(command);
    let ok = wait("the dimmer acknowledges", 20, || dimmer.status().level == Some(expected) && dimmer.link_up());
    if ok {
        println!("{command:?} acknowledged in {} ms", sent.elapsed().as_millis());
    }
    ok
}

fn level(text: &str) -> Option<u8> {
    text.parse().ok().filter(|level| (1..=254).contains(level))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    if let Ok(filter) = std::env::var("ROBINE_MATTER_LOG") {
        let _ = log::set_logger(&Stderr);
        log::set_max_level(filter.parse().unwrap_or(log::LevelFilter::Info));
    }

    let state_path =
        PathBuf::from(std::env::var("ROBINE_MATTER_STATE").unwrap_or_else(|_| "robine_matter_trial.json".into()));
    let (events, seen) = mpsc::channel();
    let dimmer = Dimmer::new(Config {
        state_path,
        notify: Box::new(move |event| {
            let _ = events.send(event);
        }),
        ble_window: None,
    });

    if let ["pair", code, rest @ ..] = args.as_slice() {
        let transport = match rest {
            [] | ["auto"] => Transport::Auto,
            ["ble"] => Transport::Ble,
            ["ip"] => Transport::Ip,
            _ => return usage(),
        };
        let wifi = match (std::env::var("ROBINE_WIFI_SSID"), std::env::var("ROBINE_WIFI_PASSPHRASE")) {
            (Ok(ssid), Ok(passphrase)) => Some(Wifi { ssid, passphrase }),
            _ => None,
        };
        if wifi.is_none() && transport != Transport::Ip {
            eprintln!("no ROBINE_WIFI_SSID / ROBINE_WIFI_PASSPHRASE: Bluetooth LE cannot hand a network over");
        }
        let started = Instant::now();
        let request = PairRequest { code: code.to_string(), transport, wifi, address: None, endpoint: 1 };
        if let Err(code) = dimmer.pair(request) {
            eprintln!("refused: {code}");
            return ExitCode::FAILURE;
        }
        let mut stage = "";
        loop {
            match seen.recv_timeout(Duration::from_secs(300)) {
                Ok(Event::Paired) => break,
                Ok(Event::PairingFailed(code)) => {
                    let detail = dimmer.status().pairing.and_then(|pairing| pairing.detail).unwrap_or_default();
                    eprintln!("failed after {} s: {code} {detail}", started.elapsed().as_secs());
                    return ExitCode::FAILURE;
                }
                Ok(_) => {
                    let now = dimmer.status().pairing.map_or("", |pairing| pairing.stage);
                    if now != stage {
                        stage = now;
                        println!("{:>4} s  {stage}", started.elapsed().as_secs());
                    }
                }
                Err(_) => {
                    eprintln!("no news of the pairing for 300 s");
                    return ExitCode::FAILURE;
                }
            }
        }
        println!("paired in {} s: {:?}", started.elapsed().as_secs(), dimmer.status().device);
        return ExitCode::SUCCESS;
    }

    if !dimmer.paired() {
        eprintln!("no dimmer is paired: dimmer pair <code>");
        return ExitCode::FAILURE;
    }
    let started = Instant::now();
    let reached = wait("the dimmer answers", 45, || dimmer.link_up());
    if reached {
        println!("reached in {} ms", started.elapsed().as_millis());
    }

    let ok = match args.as_slice() {
        ["status"] => {
            println!("{:#?}", dimmer.status());
            reached
        }
        ["unpair"] => {
            let _ = dimmer.unpair();
            let removed = seen.iter().any(|event| event == Event::Removed);
            println!("forgotten");
            removed
        }
        _ if !reached => {
            eprintln!("{:?}", dimmer.status().last_error);
            false
        }
        ["off"] => tell(&dimmer, LevelCommand::Off),
        ["level", target] | ["level", target, _] => {
            let transition_ds = args.get(2).and_then(|tenths| tenths.parse().ok()).unwrap_or(0);
            match level(target) {
                Some(level) => tell(&dimmer, LevelCommand::Move { level, transition_ds }),
                None => return usage(),
            }
        }
        ["sweep"] => {
            let device = dimmer.status().device;
            println!("the dimmer says MinLevel {:?}, MaxLevel {:?}", device.as_ref().and_then(|d| d.min_level), device.and_then(|d| d.max_level));
            [1u8, 2, 3, 5, 8, 13, 25, 50, 100, 150, 200, 254].iter().all(|&level| {
                let ok = tell(&dimmer, LevelCommand::Move { level, transition_ds: 0 });
                std::thread::sleep(Duration::from_secs(3));
                ok
            }) && tell(&dimmer, LevelCommand::Off)
        }
        ["ramp", from, to, secs] => match (level(from), level(to), secs.parse::<u16>()) {
            (Some(from), Some(to), Ok(secs)) if secs <= 6000 => {
                let ok = tell(&dimmer, LevelCommand::Move { level: from, transition_ds: 0 });
                std::thread::sleep(Duration::from_secs(2));
                let ok = ok && tell(&dimmer, LevelCommand::Move { level: to, transition_ds: secs * 10 });
                std::thread::sleep(Duration::from_secs(u64::from(secs) + 2));
                ok
            }
            _ => return usage(),
        },
        ["breathe", top, secs] => match (level(top), secs.parse::<u64>()) {
            (Some(top), Ok(secs)) => {
                let until = Instant::now() + Duration::from_secs(secs);
                let (mut sent, mut lost) = (0u32, 0u32);
                while Instant::now() < until {
                    // In for 4 s, out for 6 s: the cadence of the evening.
                    for (level, phase_secs) in [(top, 4u64), (1, 6)] {
                        let phase = Instant::now();
                        sent += 1;
                        dimmer.send(LevelCommand::Move { level, transition_ds: (phase_secs * 10) as u16 });
                        std::thread::sleep(Duration::from_secs(phase_secs).saturating_sub(phase.elapsed()));
                        if dimmer.status().level != Some(level) {
                            lost += 1;
                        }
                    }
                }
                println!("{sent} commands, {lost} not acknowledged within their phase");
                tell(&dimmer, LevelCommand::Off) && lost * 50 <= sent
            }
            _ => return usage(),
        },
        _ => return usage(),
    };
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
