//! `RobineWake.AirPlay`: supervises the AirPlay 2 receiver and arbitrates
//! its access to ALSA.
//!
//! Wake audio has hard priority: [`AirPlay::suspend`] frees the sound card
//! before an alarm opens it, and [`AirPlay::resume`] gives it back afterwards.
//!
//! The receiver is `robine-airplayd`, the project's own, which advertises
//! itself and follows PTP alone. It is driven through its standard input and
//! output (JSON lines, see its README): on suspend it keeps its session and
//! only releases ALSA, and it exits when its standard input closes.

use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::port::{self, Mailbox, Proc, ProcEvent};

/// A receiver that does not free ALSA within this delay is killed: it must
/// never hold up an alarm.
pub const SUSPEND_TIMEOUT: Duration = Duration::from_millis(1_000);
/// `GenServer.call/2`'s default timeout: a wedged actor never blocks the alarm.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// `config :robine_wake, airplay_*`.
#[derive(Clone, Debug)]
pub struct AirPlayConfig {
    pub enabled: bool,
    pub name: String,
    pub executable: PathBuf,
    pub device: String,
    pub data_dir: PathBuf,
    pub restart_delay: Duration,
}

impl AirPlayConfig {
    /// The v1 defaults (`config/config.exs`, `config/target.exs`), with
    /// `ROBINE_AIRPLAY_ENABLED`, `_NAME`, `_EXECUTABLE`, `_DEVICE` and
    /// `_DATA_DIR` overrides. Disabled unless enabled, as off the target.
    pub fn from_env() -> Self {
        let text = |name: &str, default: &str| match std::env::var(name) {
            Ok(value) if !value.is_empty() => value,
            _ => default.to_string(),
        };
        Self {
            enabled: port::env_flag("ROBINE_AIRPLAY_ENABLED"),
            name: text("ROBINE_AIRPLAY_NAME", "Robine Wake Bedroom"),
            executable: text("ROBINE_AIRPLAY_EXECUTABLE", "/usr/bin/robine-airplayd").into(),
            device: text("ROBINE_AIRPLAY_DEVICE", "plughw:0"),
            data_dir: text("ROBINE_AIRPLAY_DATA_DIR", "/data/airplay").into(),
            restart_delay: Duration::from_millis(2_000),
        }
    }
}

/// `Network.status/0` reduced to `network_available?/0`.
pub type NetworkCheck = Box<dyn Fn() -> bool + Send>;

enum Msg {
    Suspend(Sender<()>),
    Resume(Sender<()>),
    Status(Sender<Value>),
    Port(ProcEvent),
    Restart(u64),
    Shutdown,
}

/// The running receiver (the `RobineWake.AirPlay` GenServer).
pub struct AirPlay {
    tx: Sender<Msg>,
    name: String,
    enabled: bool,
}

impl AirPlay {
    pub fn start(config: AirPlayConfig, network: NetworkCheck) -> Self {
        let mailbox = Mailbox::new();
        let tx = mailbox.sender();
        let (name, enabled) = (config.name.clone(), config.enabled);
        std::thread::Builder::new()
            .name("airplay".into())
            .spawn(move || Actor::new(config, network, mailbox).run())
            .expect("cannot start the AirPlay thread");
        Self { tx, name, enabled }
    }

    fn call<T>(&self, message: impl FnOnce(Sender<T>) -> Msg) -> Option<T> {
        let (reply, answer) = mpsc::channel();
        self.tx.send(message(reply)).ok()?;
        answer.recv_timeout(CALL_TIMEOUT).ok()
    }

    pub fn suspend(&self) {
        if self.call(Msg::Suspend).is_none() {
            eprintln!("airplay: suspend did not answer");
        }
    }

    pub fn resume(&self) {
        if self.call(Msg::Resume).is_none() {
            eprintln!("airplay: resume did not answer");
        }
    }

    /// `AirPlay.status/0`.
    pub fn status(&self) -> Value {
        self.call(Msg::Status).unwrap_or_else(|| {
            let mut status = base_status(
                self.enabled,
                &self.name,
                "unavailable",
                json!("not_started"),
            );
            status["state"] = json!("unhealthy");
            status["component"] = json!("airplay");
            status
        })
    }
}

impl Drop for AirPlay {
    /// `terminate/2`: the receiver stops with the service.
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Shutdown);
    }
}

impl crate::audio::MusicReceiver for AirPlay {
    fn key(&self) -> &'static str {
        "airplay"
    }
    fn suspend(&self) {
        AirPlay::suspend(self)
    }
    fn resume(&self) {
        AirPlay::resume(self)
    }
    fn status(&self) -> Value {
        AirPlay::status(self)
    }
}

fn base_status(enabled: bool, name: &str, state: &str, reason: Value) -> Value {
    json!({
        "enabled": enabled,
        "state": state,
        "name": name,
        "protocol": "airplay_2",
        "reason": reason,
    })
}

/// A complete JSON line with an `event` is an event; anything else is a log line.
fn parse_event(line: &str) -> Option<Value> {
    serde_json::from_str::<Value>(line)
        .ok()
        .filter(|value| value.get("event").is_some_and(Value::is_string))
}

struct Actor {
    config: AirPlayConfig,
    network: NetworkCheck,
    mailbox: Mailbox<Msg>,
    suspended: bool,
    port: Option<Proc>,
    session: Value,
    volume_db: Value,
    /// Token of the pending restart timer (`restart_timer`).
    restart_timer: Option<u64>,
    next_token: u64,
    reason: Value,
}

impl Actor {
    fn new(config: AirPlayConfig, network: NetworkCheck, mailbox: Mailbox<Msg>) -> Self {
        Self {
            config,
            network,
            mailbox,
            suspended: false,
            port: None,
            session: Value::Null,
            volume_db: Value::Null,
            restart_timer: None,
            next_token: 0,
            reason: Value::Null,
        }
    }

    fn run(mut self) {
        if self.config.enabled {
            self.start_receiver();
        }
        loop {
            match self.mailbox.recv() {
                Msg::Suspend(reply) => {
                    self.suspend();
                    let _ = reply.send(());
                }
                Msg::Resume(reply) => {
                    self.resume();
                    let _ = reply.send(());
                }
                Msg::Status(reply) => {
                    let _ = reply.send(self.status());
                }
                Msg::Port(ProcEvent::Line(id, line)) => {
                    if self.port_id() == Some(id) {
                        self.receive_line(&line);
                    }
                }
                Msg::Port(ProcEvent::Exit(id)) => {
                    if self.port_id() == Some(id) {
                        self.receiver_exited();
                    }
                }
                Msg::Restart(token) => {
                    if self.restart_timer == Some(token) {
                        self.restart_timer = None;
                        self.start_receiver();
                    }
                }
                Msg::Shutdown => {
                    self.stop_receiver();
                    return;
                }
            }
        }
    }

    fn port_id(&self) -> Option<u64> {
        self.port.as_ref().map(|port| port.id)
    }

    fn suspend(&mut self) {
        if !self.config.enabled {
            return;
        }
        self.cancel_restart();
        if let Some(port) = &mut self.port {
            port.write(b"{\"cmd\":\"suspend\"}\n");
            if !self.await_event("suspended", SUSPEND_TIMEOUT) {
                eprintln!("airplay: robine-airplayd did not release ALSA in time; stopping it");
                self.stop_receiver();
            }
        }
        self.suspended = true;
        self.reason = Value::Null;
    }

    fn resume(&mut self) {
        if !self.config.enabled || !self.suspended {
            return;
        }
        self.suspended = false;
        match &mut self.port {
            Some(port) => port.write(b"{\"cmd\":\"resume\"}\n"),
            None => self.start_receiver(),
        }
    }

    /// Handles the receiver's output until `event` arrives or the timeout
    /// expires; other messages wait their turn. A receiver that exits
    /// meanwhile has released ALSA too.
    fn await_event(&mut self, event: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let Some(id) = self.port_id() else {
            return true;
        };
        while let Some(message) = self.mailbox.recv_until(deadline) {
            match message {
                Msg::Port(ProcEvent::Line(line_id, line)) if line_id == id => {
                    if self.receive_line(&line).as_deref() == Some(event) {
                        return true;
                    }
                }
                Msg::Port(ProcEvent::Exit(exit_id)) if exit_id == id => {
                    self.receiver_exited();
                    return true;
                }
                other => self.mailbox.defer(other),
            }
        }
        false
    }

    /// Returns the event name of an event line.
    fn receive_line(&mut self, line: &str) -> Option<String> {
        let Some(event) = parse_event(line) else {
            eprintln!("robine-airplayd: {line}");
            return None;
        };
        let name = event["event"].as_str().unwrap_or_default().to_string();
        match name.as_str() {
            "session" if event.get("state").is_some() => self.session = event["state"].clone(),
            "volume" if event.get("db").is_some() => self.volume_db = event["db"].clone(),
            "error" => {
                let mut details = event.clone();
                details.as_object_mut().map(|map| map.remove("event"));
                eprintln!("airplay: robine-airplayd: {details}");
            }
            _ => {}
        }
        Some(name)
    }

    fn receiver_exited(&mut self) {
        let Some(mut port) = self.port.take() else {
            return;
        };
        let status = port::exit_code(port.reap());
        self.session = Value::Null;
        self.reason = json!(["receiver_exit", status]);
        if !self.suspended {
            eprintln!("airplay: robine-airplayd exited with status {status}; scheduling restart");
            self.schedule_restart();
        }
    }

    fn start_receiver(&mut self) {
        if !self.config.enabled || self.suspended || self.port.is_some() {
            return;
        }
        if !(self.network)() {
            if self.reason != json!("network_unavailable") {
                eprintln!("airplay: the AirPlay receiver is waiting for the network");
            }
            self.reason = json!("network_unavailable");
            self.schedule_restart();
            return;
        }
        if !self.config.executable.exists() {
            if self.reason != json!("executable_not_found") {
                eprintln!(
                    "airplay: the AirPlay receiver is unavailable: {} was not found",
                    self.config.executable.display()
                );
            }
            self.reason = json!("executable_not_found");
            self.schedule_restart();
            return;
        }
        let args = [
            "--name".to_string(),
            self.config.name.clone(),
            "--device".into(),
            self.config.device.clone(),
            "--data-dir".into(),
            self.config.data_dir.to_string_lossy().into_owned(),
        ];
        match Proc::spawn(
            &self.config.executable,
            &args,
            true,
            self.mailbox.sender(),
            Msg::Port,
        ) {
            Ok(port) => {
                eprintln!("airplay: AirPlay receiver {} started", self.config.name);
                self.port = Some(port);
                self.reason = Value::Null;
            }
            Err(error) => {
                eprintln!("airplay: unable to start robine-airplayd: {error}");
                self.reason = json!(["start_failed", error.to_string()]);
                self.schedule_restart();
            }
        }
    }

    /// Closing stdin makes it exit; the kill covers a hung process. Its
    /// `aplay` child then sees the end of its input and exits.
    fn stop_receiver(&mut self) {
        if let Some(mut port) = self.port.take() {
            port.close_stdin();
            port.kill();
        }
        self.session = Value::Null;
    }

    fn schedule_restart(&mut self) {
        if self.restart_timer.is_some() {
            return;
        }
        self.next_token += 1;
        self.restart_timer = Some(self.next_token);
        self.mailbox
            .send_after(self.config.restart_delay, Msg::Restart(self.next_token));
    }

    fn cancel_restart(&mut self) {
        self.restart_timer = None;
    }

    fn status(&self) -> Value {
        let state = if !self.config.enabled {
            "disabled"
        } else if self.suspended {
            "suspended"
        } else if self.port.is_some() {
            "available"
        } else if self.restart_timer.is_some() {
            "starting"
        } else {
            "unavailable"
        };
        let mut status = base_status(
            self.config.enabled,
            &self.config.name,
            state,
            self.reason.clone(),
        );
        status["session"] = self.session.clone();
        status["volume_db"] = self.volume_db.clone();
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn config(dir: &Path, executable: PathBuf) -> AirPlayConfig {
        AirPlayConfig {
            enabled: true,
            name: "Robine Wake Bedroom".into(),
            executable,
            device: "plughw:0".into(),
            data_dir: dir.join("airplay"),
            restart_delay: Duration::from_millis(10),
        }
    }

    /// Speaks the robine-airplayd line protocol; `on_suspend` is the shell
    /// command run when asked to suspend (as the v1 test's fake receiver).
    fn fake_receiver(dir: &Path, on_suspend: &str) -> PathBuf {
        let path = dir.join("robine-airplayd");
        let commands = dir.join("commands");
        std::fs::write(
            &path,
            format!(
                r#"#!/bin/sh
echo "$@" > "{dir}/args"
echo 'receiver ready (log line)' >&2
echo '{{"event":"ready","name":"Robine Wake Bedroom"}}'
echo '{{"event":"session","state":"playing"}}'
echo '{{"event":"volume","db":-12.5}}'
while read -r line; do
  echo "$line" >> "{commands}"
  case "$line" in
    *suspend*) {on_suspend} ;;
    *resume*) echo '{{"event":"resumed"}}' ;;
  esac
done
"#,
                dir = dir.display(),
                commands = commands.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
        for _ in 0..300 {
            if condition() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("condition was not met before timeout: {what}");
    }

    fn read(path: PathBuf) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    #[test]
    fn is_disabled_off_the_target_and_accepts_arbitration_calls() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config(dir.path(), dir.path().join("missing"));
        config.enabled = false;
        let airplay = AirPlay::start(config, Box::new(|| true));
        airplay.suspend();
        airplay.resume();
        assert_eq!(
            airplay.status(),
            json!({
                "enabled": false, "state": "disabled", "name": "Robine Wake Bedroom",
                "protocol": "airplay_2", "reason": null, "session": null, "volume_db": null,
            })
        );
    }

    #[test]
    fn waits_for_the_network_before_starting_the_receiver() {
        let dir = tempfile::tempdir().unwrap();
        let online = Arc::new(AtomicBool::new(false));
        let check = online.clone();
        let airplay = AirPlay::start(
            config(dir.path(), dir.path().join("missing")),
            Box::new(move || check.load(Ordering::SeqCst)),
        );
        eventually("network_unavailable", || {
            let status = airplay.status();
            status["state"] == "starting" && status["reason"] == "network_unavailable"
        });
        online.store(true, Ordering::SeqCst);
        eventually("executable_not_found", || {
            let status = airplay.status();
            status["state"] == "starting" && status["reason"] == "executable_not_found"
        });
    }

    #[test]
    fn keeps_its_session_on_suspend_and_only_releases_alsa() {
        let dir = tempfile::tempdir().unwrap();
        let executable = fake_receiver(dir.path(), r#"echo '{"event":"suspended"}'"#);
        let airplay = AirPlay::start(config(dir.path(), executable), Box::new(|| true));
        eventually("available and playing", || {
            let status = airplay.status();
            status["state"] == "available"
                && status["session"] == "playing"
                && status["volume_db"] == -12.5
        });
        assert_eq!(
            read(dir.path().join("args")).trim(),
            format!(
                "--name Robine Wake Bedroom --device plughw:0 --data-dir {}",
                dir.path().join("airplay").display()
            )
        );

        let started = Instant::now();
        airplay.suspend();
        assert!(
            started.elapsed() < SUSPEND_TIMEOUT,
            "answered by the suspended event"
        );
        let status = airplay.status();
        assert_eq!(status["state"], "suspended");
        assert_eq!(
            status["session"], "playing",
            "the session survives the suspension"
        );
        assert!(read(dir.path().join("commands")).contains(r#"{"cmd":"suspend"}"#));

        airplay.resume();
        let status = airplay.status();
        assert_eq!(status["state"], "available");
        assert_eq!(status["session"], "playing");
        eventually("resume command", || {
            read(dir.path().join("commands")).contains(r#"{"cmd":"resume"}"#)
        });
    }

    #[test]
    fn stops_a_receiver_that_does_not_release_alsa_in_time() {
        let dir = tempfile::tempdir().unwrap();
        let executable = fake_receiver(dir.path(), ":");
        let airplay = AirPlay::start(config(dir.path(), executable), Box::new(|| true));
        eventually("available", || airplay.status()["state"] == "available");

        let started = Instant::now();
        airplay.suspend();
        let elapsed = started.elapsed();
        assert!(
            elapsed >= SUSPEND_TIMEOUT && elapsed < Duration::from_millis(1_500),
            "{elapsed:?}"
        );
        let status = airplay.status();
        assert_eq!(status["state"], "suspended");
        assert_eq!(status["session"], Value::Null, "killed with its session");
        assert_eq!(status["reason"], Value::Null);

        // Resuming starts a fresh receiver.
        airplay.resume();
        eventually("restarted", || {
            let status = airplay.status();
            status["state"] == "available" && status["session"] == "playing"
        });
    }

    fn counting_receiver(dir: &Path, body: &str) -> (PathBuf, PathBuf) {
        let runs = dir.join("runs");
        let executable = dir.join("robine-airplayd");
        std::fs::write(
            &executable,
            format!("#!/bin/sh\necho x >> {}\n{body}\n", runs.display()),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        (executable, runs)
    }

    #[test]
    fn restarts_a_receiver_that_exits() {
        let dir = tempfile::tempdir().unwrap();
        let (executable, runs) = counting_receiver(dir.path(), "exit 7");
        let airplay = AirPlay::start(config(dir.path(), executable), Box::new(|| true));
        let mut reason = Value::Null;
        eventually("restarted", || {
            let status = airplay.status();
            if !status["reason"].is_null() {
                reason = status["reason"].clone();
            }
            read(runs.clone()).lines().count() >= 3
        });
        assert_eq!(reason, json!(["receiver_exit", 7]));
    }

    #[test]
    fn a_receiver_that_exits_while_suspended_waits_for_resume() {
        let dir = tempfile::tempdir().unwrap();
        // Exits on its first command: the suspend.
        let (executable, runs) = counting_receiver(dir.path(), "read -r line\nexit 0");
        let airplay = AirPlay::start(config(dir.path(), executable), Box::new(|| true));
        eventually("first run", || airplay.status()["state"] == "available");

        let started = Instant::now();
        airplay.suspend();
        assert!(
            started.elapsed() < SUSPEND_TIMEOUT,
            "an exit releases ALSA too"
        );
        assert_eq!(airplay.status()["state"], "suspended");
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            read(runs.clone()).lines().count(),
            1,
            "no restart while suspended"
        );

        airplay.resume();
        eventually("started again", || read(runs.clone()).lines().count() == 2);
    }

    #[test]
    fn log_lines_are_not_events() {
        assert!(parse_event("receiver ready (log line)").is_none());
        assert!(parse_event(r#"{"name":"x"}"#).is_none());
        assert_eq!(
            parse_event(r#"{"event":"suspended"}"#).unwrap()["event"],
            "suspended"
        );
    }
}
