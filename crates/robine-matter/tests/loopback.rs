//! The controller against a real Matter device on the loopback: rs-matter's
//! `dimmable_light` example.
//!
//! Skipped unless `ROBINE_MATTER_LOOPBACK` is the path of that binary:
//!
//! ```text
//! git clone https://github.com/project-chip/rs-matter && cd rs-matter
//! cargo build -p rs-matter-examples --bin dimmable_light
//! ROBINE_MATTER_LOOPBACK=$PWD/target/debug/dimmable_light cargo test -p robine-matter --test loopback
//! ```

use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use robine_matter::{Config, Dimmer, Event, LevelCommand, Link, PairRequest, Transport};

struct Device(Child);

impl Drop for Device {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn pairs_drives_restarts_and_forgets_a_dimmer() {
    let Ok(binary) = std::env::var("ROBINE_MATTER_LOOPBACK") else {
        eprintln!("skipped: ROBINE_MATTER_LOOPBACK is not set");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let _device = Device(
        Command::new(binary)
            .env("TMPDIR", dir.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the dimmable_light example starts"),
    );
    std::thread::sleep(Duration::from_secs(2));

    let state_path = dir.path().join("controller").join("matter.json");
    let controller = |events: mpsc::Sender<Event>| {
        Dimmer::new(Config {
            state_path: state_path.clone(),
            notify: Box::new(move |event| {
                let _ = events.send(event);
            }),
            ble_window: None,
        })
    };

    let (events, seen) = mpsc::channel();
    let dimmer = controller(events);
    assert!(!dimmer.paired());
    assert_eq!(
        dimmer
            .pair(PairRequest {
                code: "0000-000-0000".into(),
                transport: Transport::Ip,
                wifi: None,
                address: None,
                endpoint: 1,
            })
            .unwrap_err(),
        "invalid_setup_code"
    );

    // The test device of the Matter SDKs: passcode 20202021.
    dimmer
        .pair(PairRequest {
            code: "3497-011-2332".into(),
            transport: Transport::Ip,
            wifi: None,
            address: Some("[::1]:5540".parse().unwrap()),
            endpoint: 1,
        })
        .unwrap();
    assert!(dimmer.pairing());
    wait_for("the pairing", 90, || !dimmer.pairing());
    let status = dimmer.status();
    assert_eq!(status.pairing.as_ref().map(|pairing| pairing.stage), Some("done"), "{status:?}");
    assert_eq!(status.link, Link::Up);
    assert!(seen.try_iter().any(|event| event == Event::Paired));
    assert!(state_path.exists());

    dimmer.send(LevelCommand::Move { level: 64, transition_ds: 0 });
    wait_for("the first command", 15, || dimmer.status().level == Some(64));
    // The latest command wins.
    dimmer.send(LevelCommand::Move { level: 10, transition_ds: 0 });
    dimmer.send(LevelCommand::Move { level: 200, transition_ds: 0 });
    wait_for("the last command", 15, || dimmer.status().level == Some(200));
    dimmer.send(LevelCommand::Off);
    wait_for("off", 15, || dimmer.status().level == Some(0));

    // Its own switch turns it on at the OnLevel it was given; the check that
    // follows the next OnLevel reads where it went.
    dimmer.set_on_level(77);
    std::thread::sleep(Duration::from_secs(1));
    dimmer.send(LevelCommand::On);
    wait_for("on", 15, || dimmer.status().level.is_none());
    dimmer.set_on_level(90);
    wait_for("the OnLevel reached", 15, || dimmer.status().level == Some(77));
    assert_eq!(dimmer.status().found, Some(77));
    dimmer.send(LevelCommand::Off);
    assert_eq!(dimmer.status().found, None);
    wait_for("off again", 15, || dimmer.status().level == Some(0));
    dimmer.send(LevelCommand::On);
    wait_for("on again", 15, || dimmer.status().level.is_none());
    dimmer.set_on_level(91);
    wait_for("the new OnLevel reached", 15, || dimmer.status().level == Some(90));
    assert_eq!(
        dimmer
            .pair(PairRequest {
                code: "3497-011-2332".into(),
                transport: Transport::Ip,
                wifi: None,
                address: None,
                endpoint: 1,
            })
            .unwrap_err(),
        "dimmer_already_paired"
    );

    // The daemon restarts: the pairing is read back and CASE runs again.
    drop(dimmer);
    let (events, seen) = mpsc::channel();
    let dimmer = controller(events);
    assert!(dimmer.paired());
    assert_eq!(dimmer.status().device.map(|device| device.endpoint), Some(1));
    wait_for("the link after a restart", 30, || dimmer.link_up());
    dimmer.send(LevelCommand::Move { level: 120, transition_ds: 0 });
    wait_for("a command after a restart", 15, || dimmer.status().level == Some(120));

    // A second controller joins with the code, and both drive the dimmer.
    // Asked twice: the second sharing replaces the first.
    dimmer.share().unwrap();
    wait_for("the first sharing", 20, || dimmer.status().share.is_some_and(|share| share.stage != "opening"));
    dimmer.share().unwrap();
    wait_for("the sharing", 20, || dimmer.status().share.is_some_and(|share| share.stage != "opening"));
    let share = dimmer.status().share.unwrap();
    assert_eq!(share.stage, "open", "{share:?}");
    let other_path = dir.path().join("other").join("matter.json");
    let other = Dimmer::new(Config { state_path: other_path, notify: Box::new(|_| {}), ble_window: None });
    assert_eq!(other.share().unwrap_err(), "dimmer_not_paired");
    other
        .pair(PairRequest {
            code: share.code,
            transport: Transport::Ip,
            wifi: None,
            address: Some("[::1]:5540".parse().unwrap()),
            endpoint: 1,
        })
        .unwrap();
    wait_for("the second pairing", 90, || !other.pairing());
    let status = other.status();
    assert_eq!(status.pairing.as_ref().map(|pairing| pairing.stage), Some("done"), "{status:?}");
    other.send(LevelCommand::Move { level: 33, transition_ds: 0 });
    wait_for("a command of the second controller", 15, || other.status().level == Some(33));
    dimmer.send(LevelCommand::Move { level: 150, transition_ds: 0 });
    wait_for("a command of the first one still", 15, || dimmer.status().level == Some(150));
    other.unpair().unwrap();
    drop(other);

    // Forgotten at once for who asks, then the dimmer is told and the file
    // removed.
    dimmer.unpair().unwrap();
    assert!(!dimmer.paired());
    wait_for("the removal", 20, || seen.try_iter().any(|event| event == Event::Removed));
    assert!(!state_path.exists());
    assert_eq!(dimmer.unpair().unwrap_err(), "dimmer_not_paired");
}
