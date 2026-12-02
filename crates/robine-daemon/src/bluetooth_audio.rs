//! `RobineWake.BluetoothAudio`: supervises the Bluetooth A2DP sink and
//! arbitrates its access to ALSA.
//!
//! The radio stack (D-Bus, BlueZ, BlueALSA and an auto-accepting pairing
//! agent) runs on the onboard controller and stays up across alarms, so a
//! phone keeps its link. Only `bluealsa-aplay`, the single process that
//! opens the sound card, is stopped by [`BluetoothAudio::suspend`] before
//! wake audio and restarted by [`BluetoothAudio::resume`] afterwards.
//!
//! Any stack daemon exit tears the whole stack down and restarts it after a
//! delay; the player restarts on its own. Failures are reported through
//! [`BluetoothAudio::status`] and never propagate to the alarm path.
//!
//! The night radio window soft-blocks the controller through rfkill (as v1):
//! the stack keeps running, BlueZ powers the adapter down and back up.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::time::Duration;

use serde_json::{json, Value};

use crate::port::{self, Mailbox, Proc, ProcEvent};

pub const CODECS: [&str; 3] = ["aac", "aptx", "aptx-hd"];
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg_attr(not(feature = "matter"), allow(dead_code))]
/// BlueZ is restarted when the Matter pairing window opens or closes.
const WINDOW_TIMEOUT: Duration = Duration::from_secs(20);
/// `MuonTrap.Daemon`'s `delay_to_sigkill`.
const DELAY_TO_SIGKILL: Duration = Duration::from_millis(500);

/// `BluetoothAudio.bluealsa_args/0`.
pub fn bluealsa_args() -> Vec<String> {
    let mut args = vec![
        "--profile=a2dp-sink".to_string(),
        "--loglevel=info".to_string(),
    ];
    args.extend(CODECS.iter().map(|codec| format!("--codec={codec}")));
    args
}

/// `BluetoothAudio.player_args/1`: software volume, the hardware mixer
/// stays the wake audio's.
pub fn player_args(device: &str) -> Vec<String> {
    vec![
        format!("--pcm={device}"),
        "--volume=software".into(),
        "--single-audio".into(),
        "--loglevel=info".into(),
    ]
}

/// `bluetooth_audio_executables`.
#[derive(Clone, Debug)]
pub struct Executables {
    pub dbus_daemon: PathBuf,
    pub dbus_uuidgen: PathBuf,
    pub bluetoothd: PathBuf,
    pub bluealsa: PathBuf,
    pub player: PathBuf,
    pub bluetoothctl: PathBuf,
}

impl Default for Executables {
    fn default() -> Self {
        Self {
            dbus_daemon: "/usr/bin/dbus-daemon".into(),
            dbus_uuidgen: "/usr/bin/dbus-uuidgen".into(),
            bluetoothd: "/usr/libexec/bluetooth/bluetoothd".into(),
            bluealsa: "/usr/bin/bluealsad".into(),
            player: "/usr/bin/bluealsa-aplay".into(),
            bluetoothctl: "/usr/bin/bluetoothctl".into(),
        }
    }
}

impl Executables {
    /// `missing_executable/0`, in the v1 order.
    fn missing(&self) -> Option<&Path> {
        [
            &self.dbus_daemon,
            &self.dbus_uuidgen,
            &self.bluetoothd,
            &self.bluealsa,
            &self.player,
            &self.bluetoothctl,
        ]
        .into_iter()
        .map(PathBuf::as_path)
        .find(|path| !path.exists())
    }
}

/// `config :robine_wake, bluetooth_audio_*`, and the paths v1 hardcodes.
pub struct BluetoothAudioConfig {
    pub enabled: bool,
    pub name: String,
    pub restart_delay: Duration,
    /// Pairing keys (`/var/lib/bluetooth` links there).
    pub storage_path: PathBuf,
    pub executables: Executables,
    pub bus_socket: PathBuf,
    /// Directories D-Bus needs (`/run/dbus`, `/tmp/dbus`).
    pub runtime_dirs: Vec<PathBuf>,
    /// `/sys/class/bluetooth`, where `hciN` appears with the controller.
    pub adapters: PathBuf,
    /// `modprobe`, when found (it loads `hci_uart`).
    pub modprobe: Option<PathBuf>,
    pub bus_poll: Duration,
    pub bus_poll_attempts: u32,
    pub stage_delay: Duration,
    /// BlueZ configuration of the Matter pairing window (ACC-005).
    pub matter_config: PathBuf,
    /// `Alsa.output_device/0`, evaluated at each player start.
    pub output_device: Box<dyn Fn() -> String + Send>,
}

impl BluetoothAudioConfig {
    /// The v1 defaults; `ROBINE_BLUETOOTH_AUDIO_ENABLED` and `_NAME`.
    pub fn from_env(output_device: Box<dyn Fn() -> String + Send>) -> Self {
        Self {
            enabled: port::env_flag("ROBINE_BLUETOOTH_AUDIO_ENABLED"),
            name: std::env::var("ROBINE_BLUETOOTH_AUDIO_NAME")
                .ok()
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "Robine Wake Bedroom".into()),
            restart_delay: Duration::from_millis(2_000),
            storage_path: "/data/bluetooth".into(),
            executables: Executables::default(),
            bus_socket: "/run/dbus/system_bus_socket".into(),
            runtime_dirs: vec!["/run/dbus".into(), "/tmp/dbus".into()],
            adapters: "/sys/class/bluetooth".into(),
            modprobe: port::find_executable("modprobe"),
            bus_poll: Duration::from_millis(100),
            bus_poll_attempts: 50,
            stage_delay: Duration::from_millis(1_000),
            matter_config: "/etc/bluetooth/main-matter.conf".into(),
            output_device,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Daemon {
    Dbus,
    Bluetoothd,
    Bluealsa,
}

impl Daemon {
    fn name(self) -> &'static str {
        match self {
            Daemon::Dbus => "dbus",
            Daemon::Bluetoothd => "bluetoothd",
            Daemon::Bluealsa => "bluealsa",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Idle,
    Starting,
    Running,
}

#[derive(Clone, Copy, Debug)]
enum Next {
    Bluealsa,
    Ready,
    /// bluetoothd is up for the Matter pairing window: nothing else starts.
    Window,
}

enum Msg {
    Suspend(Sender<()>),
    Resume(Sender<()>),
    Status(Sender<Value>),
    #[cfg_attr(not(feature = "matter"), allow(dead_code))]
    /// Opens or closes the Matter pairing window; answers once BlueZ is up.
    Window(bool, Sender<bool>),
    AwaitBus(u64, u32),
    Stage(u64, Next),
    RestartPlayer(u64),
    Restart(u64),
    Proc(ProcEvent),
    Shutdown,
}

/// The running receiver (the `RobineWake.BluetoothAudio` GenServer).
pub struct BluetoothAudio {
    tx: Sender<Msg>,
    name: String,
    enabled: bool,
    adapters: PathBuf,
}

impl BluetoothAudio {
    pub fn start(config: BluetoothAudioConfig) -> Self {
        let mailbox = Mailbox::new();
        let tx = mailbox.sender();
        let (name, enabled, adapters) =
            (config.name.clone(), config.enabled, config.adapters.clone());
        std::thread::Builder::new()
            .name("bluetooth-audio".into())
            .spawn(move || Actor::new(config, mailbox).run())
            .expect("cannot start the Bluetooth audio thread");
        Self {
            tx,
            name,
            enabled,
            adapters,
        }
    }

    fn call<T>(&self, message: impl FnOnce(Sender<T>) -> Msg) -> Option<T> {
        let (reply, answer) = mpsc::channel();
        self.tx.send(message(reply)).ok()?;
        answer.recv_timeout(CALL_TIMEOUT).ok()
    }

    pub fn suspend(&self) {
        if self.call(Msg::Suspend).is_none() {
            eprintln!("bluetooth audio: suspend did not answer");
        }
    }

    pub fn resume(&self) {
        if self.call(Msg::Resume).is_none() {
            eprintln!("bluetooth audio: resume did not answer");
        }
    }

    #[cfg_attr(not(feature = "matter"), allow(dead_code))]
    /// The Matter pairing window (ACC-005): while it is open, the music
    /// receiver gives way to a bare BlueZ with Bluetooth LE, no agent and
    /// nothing discoverable. Opening answers once BlueZ is up, `false` when
    /// it could not start; closing brings the receiver back if it is enabled.
    /// It works with the receiver disabled: BlueZ then only runs for the
    /// window.
    pub fn le_window(&self, open: bool) -> bool {
        let (reply, answer) = mpsc::channel();
        self.tx.send(Msg::Window(open, reply)).is_ok() && answer.recv_timeout(WINDOW_TIMEOUT).unwrap_or(false)
    }

    #[cfg_attr(not(feature = "matter"), allow(dead_code))]
    /// Whether the board has a Bluetooth controller.
    pub fn adapter_present(&self) -> bool {
        adapter_present(&self.adapters)
    }

    /// `BluetoothAudio.status/0`.
    pub fn status(&self) -> Value {
        self.call(Msg::Status).unwrap_or_else(|| {
            let mut status = base_status(
                self.enabled,
                &self.name,
                &self.adapters,
                "unavailable",
                json!("not_started"),
            );
            status["state"] = json!("unhealthy");
            status["component"] = json!("bluetooth_audio");
            status
        })
    }
}

impl Drop for BluetoothAudio {
    /// `terminate/2`: the stack stops with the service.
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Shutdown);
    }
}

impl crate::audio::MusicReceiver for BluetoothAudio {
    fn key(&self) -> &'static str {
        "bluetooth_audio"
    }
    fn suspend(&self) {
        BluetoothAudio::suspend(self)
    }
    fn resume(&self) {
        BluetoothAudio::resume(self)
    }
    fn status(&self) -> Value {
        BluetoothAudio::status(self)
    }
}

/// `adapter/0`.
fn adapter_present(adapters: &Path) -> bool {
    std::fs::read_dir(adapters)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().starts_with("hci"))
}

fn base_status(enabled: bool, name: &str, adapters: &Path, state: &str, reason: Value) -> Value {
    let present = adapter_present(adapters);
    let mut codecs = vec!["sbc"];
    codecs.extend(CODECS);
    let reason = if reason.is_null() && state == "unavailable" && !present {
        json!("adapter_not_found")
    } else {
        reason
    };
    json!({
        "enabled": enabled,
        "state": state,
        "name": name,
        "protocol": "a2dp_sink",
        "codecs": codecs,
        "adapter": if present { "present" } else { "missing" },
        "reason": reason,
    })
}

/// A `MuonTrap.Daemon` exit reason.
fn daemon_exit_reason(status: std::process::ExitStatus) -> Value {
    if status.success() {
        json!("normal")
    } else {
        json!("error_exit_status")
    }
}

struct Actor {
    config: BluetoothAudioConfig,
    mailbox: Mailbox<Msg>,
    suspended: bool,
    stage: Stage,
    generation: u64,
    daemons: HashMap<Daemon, Proc>,
    agent: Option<Proc>,
    player: Option<Proc>,
    restart_timer: Option<u64>,
    next_token: u64,
    reason: Value,
    /// The Matter pairing window is open.
    window: bool,
    /// Who waits for BlueZ to be up in the window.
    window_ready: Option<Sender<bool>>,
}

impl Actor {
    fn new(config: BluetoothAudioConfig, mailbox: Mailbox<Msg>) -> Self {
        Self {
            config,
            mailbox,
            suspended: false,
            stage: Stage::Idle,
            generation: 0,
            daemons: HashMap::new(),
            agent: None,
            player: None,
            restart_timer: None,
            next_token: 0,
            reason: Value::Null,
            window: false,
            window_ready: None,
        }
    }

    fn run(mut self) {
        if self.config.enabled {
            self.start_stack();
        }
        loop {
            match self.mailbox.recv() {
                Msg::Suspend(reply) => {
                    if self.config.enabled {
                        self.stop_player();
                        self.suspended = true;
                    }
                    let _ = reply.send(());
                }
                Msg::Resume(reply) => {
                    if self.config.enabled && self.suspended {
                        self.suspended = false;
                        self.maybe_start_player();
                    }
                    let _ = reply.send(());
                }
                Msg::Status(reply) => {
                    let _ = reply.send(self.status());
                }
                Msg::Window(true, reply) => {
                    if self.window {
                        let _ = reply.send(self.stage == Stage::Running);
                        continue;
                    }
                    eprintln!("bluetooth audio: Matter pairing window opened");
                    self.stop_stack();
                    self.restart_timer = None;
                    self.window = true;
                    self.window_ready = Some(reply);
                    self.start_stack();
                    if self.stage == Stage::Idle {
                        // BlueZ is not there at all: no window.
                        self.close_window();
                    }
                }
                Msg::Window(false, reply) => {
                    if self.window {
                        eprintln!("bluetooth audio: Matter pairing window closed");
                        self.stop_stack();
                        self.close_window();
                    }
                    let _ = reply.send(true);
                }
                Msg::AwaitBus(generation, attempt) if generation == self.generation => {
                    if self.config.bus_socket.exists() {
                        let next = if self.window { Next::Window } else { Next::Bluealsa };
                        self.start_stage(Daemon::Bluetoothd, next);
                    } else if attempt >= self.config.bus_poll_attempts {
                        self.fail_stack(json!("dbus_socket_timeout"));
                    } else {
                        let poll = self.config.bus_poll;
                        self.mailbox
                            .send_after(poll, Msg::AwaitBus(generation, attempt + 1));
                    }
                }
                Msg::Stage(generation, Next::Bluealsa) if generation == self.generation => {
                    self.start_stage(Daemon::Bluealsa, Next::Ready);
                }
                Msg::Stage(generation, Next::Ready) if generation == self.generation => {
                    match self.start_agent() {
                        Ok(()) => {
                            eprintln!(
                                "bluetooth audio: Bluetooth audio receiver {} started",
                                self.config.name
                            );
                            self.stage = Stage::Running;
                            self.reason = Value::Null;
                            self.maybe_start_player();
                        }
                        Err(reason) => self.fail_stack(reason),
                    }
                }
                Msg::Stage(generation, Next::Window) if generation == self.generation => {
                    self.stage = Stage::Running;
                    self.reason = json!("matter_pairing");
                    if let Some(reply) = self.window_ready.take() {
                        let _ = reply.send(true);
                    }
                }
                Msg::RestartPlayer(generation) if generation == self.generation => {
                    self.maybe_start_player()
                }
                Msg::Restart(token) => {
                    if self.restart_timer == Some(token) {
                        self.restart_timer = None;
                        self.start_stack();
                    }
                }
                Msg::Proc(ProcEvent::Line(id, line)) => self.proc_line(id, &line),
                Msg::Proc(ProcEvent::Exit(id)) => self.proc_exit(id),
                Msg::Shutdown => {
                    self.stop_stack();
                    return;
                }
                // A timer of a stack generation that is gone.
                Msg::AwaitBus(..) | Msg::Stage(..) | Msg::RestartPlayer(_) => {}
            }
        }
    }

    fn proc_line(&mut self, id: u64, line: &str) {
        if let Some(agent) = self.agent.as_mut().filter(|agent| agent.id == id) {
            if line.contains("Agent registered") {
                // `configure_agent/1`.
                agent.write(b"default-agent\npairable on\ndiscoverable on\n");
            }
            return;
        }
        if self.player.as_ref().is_some_and(|player| player.id == id) {
            eprintln!("bluetooth player: {line}");
        } else if let Some((daemon, _)) = self.daemons.iter().find(|(_, proc)| proc.id == id) {
            eprintln!("bluetooth {}: {line}", daemon.name());
        }
    }

    fn proc_exit(&mut self, id: u64) {
        if self.agent.as_ref().is_some_and(|agent| agent.id == id) {
            let mut agent = self.agent.take().unwrap();
            let status = port::exit_code(agent.reap());
            self.fail_stack(json!(["agent_exit", status]));
        } else if self.player.as_ref().is_some_and(|player| player.id == id) {
            let mut player = self.player.take().unwrap();
            let reason = daemon_exit_reason(player.reap());
            eprintln!("bluetooth audio: Bluetooth audio player exited with reason {reason}");
            self.reason = json!(["player_exit", reason]);
            if !self.suspended && self.stage == Stage::Running {
                let delay = self.config.restart_delay;
                self.mailbox
                    .send_after(delay, Msg::RestartPlayer(self.generation));
            }
        } else if let Some(daemon) = self
            .daemons
            .iter()
            .find(|(_, proc)| proc.id == id)
            .map(|(daemon, _)| *daemon)
        {
            let mut proc = self.daemons.remove(&daemon).unwrap();
            let reason = daemon_exit_reason(proc.reap());
            eprintln!(
                "bluetooth audio: Bluetooth {} exited with reason {reason}",
                daemon.name()
            );
            self.fail_stack(json!(["daemon_exit", daemon.name(), reason]));
        }
    }

    fn start_stack(&mut self) {
        if !(self.config.enabled || self.window) || self.stage != Stage::Idle {
            return;
        }
        if let Some(path) = self.config.executables.missing().map(Path::to_path_buf) {
            let reason = json!(["executable_not_found", path.to_string_lossy()]);
            if self.reason != reason {
                eprintln!(
                    "bluetooth audio: the receiver is unavailable: {} was not found",
                    path.display()
                );
            }
            self.reason = reason;
            self.schedule_restart();
            return;
        }
        self.prepare_runtime();
        self.stage = Stage::Starting;
        self.generation += 1;
        match self.start_daemon(Daemon::Dbus) {
            Ok(()) => {
                let poll = self.config.bus_poll;
                self.mailbox
                    .send_after(poll, Msg::AwaitBus(self.generation, 0));
            }
            Err(reason) => self.fail_stack(reason),
        }
    }

    fn start_stage(&mut self, daemon: Daemon, next: Next) {
        match self.start_daemon(daemon) {
            Ok(()) => {
                let delay = self.config.stage_delay;
                self.mailbox
                    .send_after(delay, Msg::Stage(self.generation, next));
            }
            Err(reason) => self.fail_stack(reason),
        }
    }

    fn daemon_command(&self, daemon: Daemon) -> (PathBuf, Vec<String>) {
        let executables = &self.config.executables;
        match daemon {
            Daemon::Dbus => (
                executables.dbus_daemon.clone(),
                vec!["--system".into(), "--nofork".into(), "--nopidfile".into()],
            ),
            Daemon::Bluetoothd if self.window => (
                executables.bluetoothd.clone(),
                vec!["--nodetach".into(), "--configfile".into(), self.config.matter_config.to_string_lossy().into_owned()],
            ),
            Daemon::Bluetoothd => (executables.bluetoothd.clone(), vec!["--nodetach".into()]),
            Daemon::Bluealsa => (executables.bluealsa.clone(), bluealsa_args()),
        }
    }

    fn start_daemon(&mut self, daemon: Daemon) -> Result<(), Value> {
        let (executable, args) = self.daemon_command(daemon);
        let proc = Proc::spawn(&executable, &args, false, self.mailbox.sender(), Msg::Proc)
            .map_err(|error| json!(["start_failed", daemon.name(), error.to_string()]))?;
        self.daemons.insert(daemon, proc);
        Ok(())
    }

    /// bluetoothctl keeps the "auto" agent registered for as long as it
    /// runs; it needs an open stdin.
    fn start_agent(&mut self) -> Result<(), Value> {
        let args = ["--agent".to_string(), "auto".to_string()];
        let agent = Proc::spawn(
            &self.config.executables.bluetoothctl,
            &args,
            true,
            self.mailbox.sender(),
            Msg::Proc,
        )
        .map_err(|error| json!(["start_failed", "agent", error.to_string()]))?;
        self.agent = Some(agent);
        Ok(())
    }

    fn maybe_start_player(&mut self) {
        if self.stage != Stage::Running || self.suspended || self.window || self.player.is_some() {
            return;
        }
        let device = (self.config.output_device)();
        match Proc::spawn(
            &self.config.executables.player,
            &player_args(&device),
            false,
            self.mailbox.sender(),
            Msg::Proc,
        ) {
            Ok(player) => self.player = Some(player),
            Err(error) => {
                eprintln!("bluetooth audio: unable to start the Bluetooth audio player: {error}");
                let delay = self.config.restart_delay;
                self.mailbox
                    .send_after(delay, Msg::RestartPlayer(self.generation));
                self.reason = json!(["player_start_failed", error.to_string()]);
            }
        }
    }

    fn fail_stack(&mut self, reason: Value) {
        eprintln!("bluetooth audio: Bluetooth audio receiver stopped: {reason}");
        self.stop_stack();
        self.reason = reason;
        if self.window {
            // The pairing fails with it; the receiver comes back.
            self.close_window();
        } else {
            self.schedule_restart();
        }
    }

    /// The window is over, or never opened: whoever waits is told, and the
    /// music receiver starts again if it is enabled.
    fn close_window(&mut self) {
        self.window = false;
        if let Some(reply) = self.window_ready.take() {
            let _ = reply.send(false);
        }
        self.restart_timer = None;
        if self.reason == json!("matter_pairing") {
            self.reason = Value::Null;
        }
        self.start_stack();
    }

    fn stop_stack(&mut self) {
        self.stop_player();
        if let Some(mut agent) = self.agent.take() {
            agent.write(b"quit\n");
            agent.terminate(DELAY_TO_SIGKILL);
        }
        for daemon in [Daemon::Bluealsa, Daemon::Bluetoothd, Daemon::Dbus] {
            if let Some(mut proc) = self.daemons.remove(&daemon) {
                proc.terminate(DELAY_TO_SIGKILL);
            }
        }
        self.stage = Stage::Idle;
        self.generation += 1;
    }

    fn stop_player(&mut self) {
        if let Some(mut player) = self.player.take() {
            player.terminate(DELAY_TO_SIGKILL);
        }
    }

    /// bluetoothd keeps pairing keys under /var/lib/bluetooth, a symlink to
    /// the persistent data partition; D-Bus needs its socket directory and a
    /// machine id.
    fn prepare_runtime(&self) {
        use std::os::unix::fs::PermissionsExt;
        let storage = &self.config.storage_path;
        if std::fs::create_dir_all(storage).is_ok() {
            let _ = std::fs::set_permissions(storage, std::fs::Permissions::from_mode(0o700));
        }
        for dir in &self.config.runtime_dirs {
            let _ = std::fs::create_dir_all(dir);
        }
        run_quietly(&self.config.executables.dbus_uuidgen, &["--ensure"]);
        if let Some(modprobe) = &self.config.modprobe {
            run_quietly(modprobe, &["hci_uart"]);
        }
    }

    fn schedule_restart(&mut self) {
        if self.restart_timer.is_some() {
            return;
        }
        self.next_token += 1;
        self.restart_timer = Some(self.next_token);
        let delay = self.config.restart_delay;
        self.mailbox
            .send_after(delay, Msg::Restart(self.next_token));
    }

    fn public_state(&self) -> &'static str {
        if !self.config.enabled {
            return "disabled";
        }
        if self.window && self.stage != Stage::Running {
            return "starting";
        }
        match self.stage {
            Stage::Starting => "starting",
            Stage::Idle if self.restart_timer.is_some() => "starting",
            Stage::Idle => "unavailable",
            Stage::Running if !adapter_present(&self.config.adapters) => "unavailable",
            Stage::Running if self.window => "suspended",
            Stage::Running if self.suspended => "suspended",
            Stage::Running if self.player.is_some() => "available",
            Stage::Running => "starting",
        }
    }

    fn status(&self) -> Value {
        base_status(
            self.config.enabled,
            &self.config.name,
            &self.config.adapters,
            self.public_state(),
            self.reason.clone(),
        )
    }
}

fn run_quietly(executable: &Path, args: &[&str]) {
    match std::process::Command::new(executable)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => {}
        Ok(output) => eprintln!(
            "bluetooth audio: {} exited {}: {}",
            executable.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(error) => eprintln!("bluetooth audio: {} failed: {error}", executable.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    fn script(path: &Path, body: &str) {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A fake stack: dbus-daemon creates the bus socket, the daemons and the
    /// player run until stopped and log their arguments, bluetoothctl
    /// registers its agent and records the commands it receives.
    fn fake_stack(dir: &Path) -> BluetoothAudioConfig {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log = dir.join("calls.log");
        let socket = dir.join("system_bus_socket");
        let sleeper = |name: &str| {
            format!(
                "echo \"{name} $*\" >> {}\necho $$ > {}/{name}.pid\nexec sleep 30",
                log.display(),
                dir.display()
            )
        };
        // Logs its start before it creates the bus socket.
        let dbus = sleeper("dbus-daemon").replace(
            "exec sleep",
            &format!("touch {}\nexec sleep", socket.display()),
        );
        script(&bin.join("dbus-daemon"), &dbus);
        script(
            &bin.join("dbus-uuidgen"),
            &format!("echo \"dbus-uuidgen $*\" >> {}", log.display()),
        );
        script(&bin.join("bluetoothd"), &sleeper("bluetoothd"));
        script(&bin.join("bluealsad"), &sleeper("bluealsad"));
        script(&bin.join("bluealsa-aplay"), &sleeper("bluealsa-aplay"));
        script(
            &bin.join("bluetoothctl"),
            &format!(
                "echo \"bluetoothctl $*\" >> {log}\necho 'Agent registered'\nwhile read -r line; do echo \"agent< $line\" >> {log}; done",
                log = log.display()
            ),
        );
        let adapters = dir.join("sys-class-bluetooth");
        std::fs::create_dir_all(adapters.join("hci0")).unwrap();
        BluetoothAudioConfig {
            enabled: true,
            name: "Robine Wake Bedroom".into(),
            restart_delay: Duration::from_millis(20),
            storage_path: dir.join("data-bluetooth"),
            executables: Executables {
                dbus_daemon: bin.join("dbus-daemon"),
                dbus_uuidgen: bin.join("dbus-uuidgen"),
                bluetoothd: bin.join("bluetoothd"),
                bluealsa: bin.join("bluealsad"),
                player: bin.join("bluealsa-aplay"),
                bluetoothctl: bin.join("bluetoothctl"),
            },
            bus_socket: socket,
            runtime_dirs: vec![dir.join("run-dbus")],
            adapters,
            modprobe: None,
            bus_poll: Duration::from_millis(10),
            bus_poll_attempts: 50,
            stage_delay: Duration::from_millis(20),
            matter_config: dir.join("main-matter.conf"),
            output_device: Box::new(|| "plughw:0".to_string()),
        }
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

    fn calls(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("calls.log")).unwrap_or_default()
    }

    fn alive(pid: i32) -> bool {
        // A zombie is reaped by the actor; kill(pid, 0) then fails.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn pid(dir: &Path, name: &str) -> Option<i32> {
        std::fs::read_to_string(dir.join(format!("{name}.pid")))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    fn player_pid(dir: &Path) -> Option<i32> {
        pid(dir, "bluealsa-aplay")
    }

    #[test]
    fn advertises_every_open_codec_as_an_a2dp_sink() {
        assert_eq!(
            bluealsa_args(),
            [
                "--profile=a2dp-sink",
                "--loglevel=info",
                "--codec=aac",
                "--codec=aptx",
                "--codec=aptx-hd"
            ]
        );
        let dir = tempfile::tempdir().unwrap();
        let mut config = fake_stack(dir.path());
        config.enabled = false;
        let bluetooth = BluetoothAudio::start(config);
        assert_eq!(
            bluetooth.status()["codecs"],
            json!(["sbc", "aac", "aptx", "aptx-hd"])
        );
    }

    #[test]
    fn plays_through_software_volume_and_never_drives_the_hardware_mixer() {
        assert_eq!(
            player_args("plughw:0"),
            [
                "--pcm=plughw:0",
                "--volume=software",
                "--single-audio",
                "--loglevel=info"
            ]
        );
    }

    #[test]
    fn is_disabled_off_the_target_and_accepts_arbitration_calls() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = fake_stack(dir.path());
        config.enabled = false;
        let bluetooth = BluetoothAudio::start(config);
        let status = bluetooth.status();
        assert_eq!(status["state"], "disabled");
        assert_eq!(status["protocol"], "a2dp_sink");
        bluetooth.suspend();
        bluetooth.resume();
        assert_eq!(calls(dir.path()), "", "nothing started");
    }

    #[test]
    fn the_matter_window_runs_a_bare_bluez_even_with_the_receiver_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = fake_stack(dir.path());
        config.enabled = false;
        let bluetooth = BluetoothAudio::start(config);
        assert!(bluetooth.adapter_present());

        assert!(bluetooth.le_window(true));
        let log = calls(dir.path());
        assert!(log.contains("dbus-daemon --system"), "{log}");
        assert!(
            log.contains(&format!("bluetoothd --nodetach --configfile {}", dir.path().join("main-matter.conf").display())),
            "{log}"
        );
        assert!(!log.contains("bluealsad") && !log.contains("bluetoothctl"), "no receiver, no agent: {log}");
        let bluetoothd = pid(dir.path(), "bluetoothd").unwrap();
        assert!(alive(bluetoothd));
        assert!(bluetooth.le_window(true), "already open");

        assert!(bluetooth.le_window(false));
        eventually("BlueZ stopped", || !alive(bluetoothd));
        assert_eq!(bluetooth.status()["state"], "disabled");
        assert!(!calls(dir.path()).contains("bluealsad"), "the receiver stays off");
    }

    #[test]
    fn the_matter_window_suspends_the_receiver_and_gives_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let bluetooth = BluetoothAudio::start(fake_stack(dir.path()));
        eventually("available", || bluetooth.status()["state"] == "available");
        let receiver = pid(dir.path(), "bluetoothd").unwrap();

        assert!(bluetooth.le_window(true));
        assert!(!alive(receiver), "the receiver's BlueZ gave way");
        assert!(player_pid(dir.path()).is_none_or(|player| !alive(player)));
        let status = bluetooth.status();
        assert_eq!(status["state"], "suspended");
        assert_eq!(status["reason"], "matter_pairing");
        assert!(calls(dir.path()).contains("--configfile"));

        assert!(bluetooth.le_window(false));
        eventually("available again", || {
            let status = bluetooth.status();
            status["state"] == "available" && status["reason"] == Value::Null
        });
        let last_bluetoothd = calls(dir.path()).lines().rfind(|line| line.starts_with("bluetoothd")).unwrap().to_string();
        assert_eq!(last_bluetoothd, "bluetoothd --nodetach");
    }

    #[test]
    fn the_matter_window_does_not_open_without_bluez() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = fake_stack(dir.path());
        config.enabled = false;
        config.executables.bluetoothd = dir.path().join("no-bluetoothd");
        let bluetooth = BluetoothAudio::start(config);
        assert!(!bluetooth.le_window(true));
        assert!(bluetooth.le_window(false));
        assert_eq!(bluetooth.status()["state"], "disabled");
    }

    #[test]
    fn reports_a_missing_stack_and_keeps_retrying() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = fake_stack(dir.path());
        config.executables.bluetoothd = dir.path().join("no-bluetoothd");
        let bluetooth = BluetoothAudio::start(config);
        eventually("executable_not_found", || {
            let status = bluetooth.status();
            status["state"] == "starting"
                && status["reason"]
                    == json!([
                        "executable_not_found",
                        dir.path().join("no-bluetoothd").to_string_lossy()
                    ])
        });
        bluetooth.suspend();
        bluetooth.resume();
        assert_eq!(bluetooth.status()["state"], "starting");
    }

    #[test]
    fn starts_the_stack_in_order_with_an_auto_accepting_agent() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = fake_stack(dir.path());
        // Each stage has logged its start before the next one (a loaded host).
        config.stage_delay = Duration::from_millis(300);
        let bluetooth = BluetoothAudio::start(config);
        eventually("available", || bluetooth.status()["state"] == "available");
        let status = bluetooth.status();
        assert_eq!(status["adapter"], "present");
        assert_eq!(status["reason"], Value::Null);

        eventually("agent and player started", || {
            let log = calls(dir.path());
            log.contains("bluealsa-aplay") && log.contains("bluetoothctl")
        });
        let log = calls(dir.path());
        let mut order: Vec<&str> = log
            .lines()
            .filter(|line| !line.starts_with("agent<"))
            .map(|line| line.split(' ').next().unwrap())
            .collect();
        // The agent and the player start together, once the stack is up.
        order[4..].sort();
        assert_eq!(
            order,
            [
                "dbus-uuidgen",
                "dbus-daemon",
                "bluetoothd",
                "bluealsad",
                "bluealsa-aplay",
                "bluetoothctl"
            ]
        );
        assert!(log.contains("dbus-daemon --system --nofork --nopidfile"));
        assert!(log.contains("bluetoothd --nodetach"));
        assert!(log.contains("bluealsad --profile=a2dp-sink --loglevel=info --codec=aac --codec=aptx --codec=aptx-hd"));
        assert!(log.contains("bluetoothctl --agent auto"));
        assert!(log.contains(
            "bluealsa-aplay --pcm=plughw:0 --volume=software --single-audio --loglevel=info"
        ));
        eventually("agent configured", || {
            let log = calls(dir.path());
            log.contains("agent< default-agent")
                && log.contains("agent< pairable on")
                && log.contains("agent< discoverable on")
        });
        let storage = std::fs::metadata(dir.path().join("data-bluetooth")).unwrap();
        assert_eq!(storage.permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn suspend_stops_only_the_player_and_resume_restarts_it() {
        let dir = tempfile::tempdir().unwrap();
        let bluetooth = BluetoothAudio::start(fake_stack(dir.path()));
        eventually("available", || bluetooth.status()["state"] == "available");
        eventually("player pid", || player_pid(dir.path()).is_some());
        let first = player_pid(dir.path()).unwrap();

        let started = Instant::now();
        bluetooth.suspend();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the player is gone within a second"
        );
        assert!(!alive(first), "the player released ALSA");
        assert_eq!(bluetooth.status()["state"], "suspended");
        let daemons = calls(dir.path())
            .lines()
            .filter(|line| line.starts_with("bluetoothd"))
            .count();
        assert_eq!(daemons, 1, "the stack stays up");

        std::fs::remove_file(dir.path().join("bluealsa-aplay.pid")).unwrap();
        bluetooth.resume();
        eventually("player restarted", || {
            player_pid(dir.path()).is_some_and(|pid| pid != first)
        });
        assert_eq!(bluetooth.status()["state"], "available");
    }

    #[test]
    fn a_player_that_exits_is_restarted_unless_suspended() {
        let dir = tempfile::tempdir().unwrap();
        let bluetooth = BluetoothAudio::start(fake_stack(dir.path()));
        eventually("player pid", || player_pid(dir.path()).is_some());
        let first = player_pid(dir.path()).unwrap();
        std::fs::remove_file(dir.path().join("bluealsa-aplay.pid")).unwrap();
        unsafe { libc::kill(first, libc::SIGKILL) };
        eventually("player restarted", || {
            player_pid(dir.path()).is_some_and(|pid| pid != first)
        });
        assert_eq!(
            bluetooth.status()["reason"],
            json!(["player_exit", "error_exit_status"])
        );
    }

    #[test]
    fn a_daemon_exit_tears_the_stack_down_and_restarts_it() {
        let dir = tempfile::tempdir().unwrap();
        let bluetooth = BluetoothAudio::start(fake_stack(dir.path()));
        eventually("player pid", || player_pid(dir.path()).is_some());
        let first = player_pid(dir.path()).unwrap();
        // bluealsad dies: everything stops, then the whole stack comes back.
        unsafe { libc::kill(pid(dir.path(), "bluealsad").unwrap(), libc::SIGKILL) };
        eventually("player gone", || !alive(first));
        eventually("stack restarted", || {
            calls(dir.path())
                .lines()
                .filter(|line| line.starts_with("bluetoothd"))
                .count()
                == 2
                && bluetooth.status()["state"] == "available"
        });
    }

    #[test]
    fn an_absent_controller_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let config = fake_stack(dir.path());
        std::fs::remove_dir(config.adapters.join("hci0")).unwrap();
        let bluetooth = BluetoothAudio::start(config);
        eventually("running", || calls(dir.path()).contains("bluealsa-aplay"));
        let status = bluetooth.status();
        assert_eq!(status["state"], "unavailable");
        assert_eq!(status["adapter"], "missing");
        assert_eq!(status["reason"], "adapter_not_found");
    }
}
