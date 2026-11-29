//! Audio port adapter, arbitrator, and mock recording sink (AUD-001, AUD-002, AUD-003, PRD-002).
//!
//! Provides an in-memory testable AudioPort implementation that tracks audio commands,
//! gain changes, verifies session ownership (AUD-001.1), and arbitrates output
//! by preempting external music receivers (AirPlay, Bluetooth) before alarm playback (AUD-001, AUD-002.2, AUD-003.2).

use robine_ports::AudioPort;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

pub const SERVICES_TO_PREEMPT: &[&str] = &["shairport-sync", "bluealsa-aplay"];
pub const PREEMPTION_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug)]
pub struct AudioArbitrator {
    service_dir: PathBuf,
    is_preempted: AtomicBool,
}

impl AudioArbitrator {
    pub fn new(service_dir: impl Into<PathBuf>) -> Self {
        Self {
            service_dir: service_dir.into(),
            is_preempted: AtomicBool::new(false),
        }
    }

    pub fn airplay_available(&self) -> bool {
        self.service_dir.join("shairport-sync").exists()
    }

    pub fn bluetooth_available(&self) -> bool {
        self.service_dir.join("bluealsa-aplay").exists()
    }

    #[allow(dead_code)]
    pub fn is_preempted(&self) -> bool {
        self.is_preempted.load(Ordering::SeqCst)
    }

    /// Suspend external receivers (shairport-sync, bluealsa-aplay) before alarm playback (AUD-001, AUD-002.2, AUD-003.2).
    /// Timeout is capped at 500 ms so that a slow or wedged receiver never delays the alarm (AUD-001.3).
    pub async fn preempt(&self) {
        if self.is_preempted.swap(true, Ordering::SeqCst) {
            return;
        }

        for svc in SERVICES_TO_PREEMPT {
            let svc_path = self.service_dir.join(svc);
            if svc_path.exists() {
                let cmd = tokio::process::Command::new("sv")
                    .arg("-w")
                    .arg("1")
                    .arg("down")
                    .arg(&svc_path)
                    .output();
                match tokio::time::timeout(PREEMPTION_TIMEOUT, cmd).await {
                    Ok(Ok(output)) if !output.status.success() => {
                        eprintln!("warning: sv down {} returned {:?}", svc, output.status);
                    }
                    Ok(Err(e)) => {
                        eprintln!("warning: failed to invoke sv down {}: {}", svc, e);
                    }
                    Err(_) => {
                        eprintln!("warning: sv down {} timed out after 500ms (AUD-001.3)", svc);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Restore external music receivers after the alarm session finishes (AUD-001, AUD-002.2, AUD-003.2).
    pub async fn restore(&self) {
        if !self.is_preempted.swap(false, Ordering::SeqCst) {
            return;
        }

        for svc in SERVICES_TO_PREEMPT {
            let svc_path = self.service_dir.join(svc);
            if svc_path.exists() {
                let _ = tokio::process::Command::new("sv")
                    .arg("up")
                    .arg(&svc_path)
                    .output()
                    .await;
            }
        }
    }
}

/// Selects the stable ALSA `(output_device, mixer_control_name)` from `/proc/asound/cards` content (PLT-002.1, PLT-005).
/// Supports:
/// - InnoMaker HiFi AMP Pro Mini HAT (`sndrpimerusamp` / Infineon MA12070P, mixer `"A.Mstr Vol"`)
/// - JustBoom Amp Zero pHAT (`sndrpijustboomd`, mixer `"Digital"`)
/// - HiFiBerry Amp2 (`sndrpihifiberry`, mixer `"Digital"`)
/// - Fallback (`plughw:CARD=Amp2,DEV=0`, mixer `"Digital"`)
pub fn select_alsa_card_config(asound_cards: &str) -> (&'static str, &'static str) {
    if asound_cards.contains("sndrpimerusamp") {
        ("plughw:CARD=sndrpimerusamp,DEV=0", "A.Mstr Vol")
    } else if asound_cards.contains("sndrpijustboomd") {
        ("plughw:CARD=sndrpijustboomd,DEV=0", "Digital")
    } else if asound_cards.contains("sndrpihifiberry") {
        ("plughw:CARD=sndrpihifiberry,DEV=0", "Digital")
    } else {
        ("plughw:CARD=Amp2,DEV=0", "Digital")
    }
}

/// Returns the `shairport-sync` interpolation mode for a target architecture (AUD-002, PLT-005).
/// Single-core 32-bit ARMv6 (`arm` / Pi Zero 1 W) uses `"basic"` (~15% CPU),
/// while multi-core 64-bit targets (`aarch64` / Pi 3, Pi Zero 2 W) use `"soxr"`.
pub fn select_shairport_interpolation(target_arch: &str) -> &'static str {
    if target_arch == "arm" {
        "basic"
    } else {
        "soxr"
    }
}

/// Generates `/run/shairport-sync.conf` on daemon startup (AUD-002).
pub fn generate_shairport_config(dest: &Path) -> std::io::Result<()> {
    let cards = std::fs::read_to_string("/proc/asound/cards").unwrap_or_default();
    let (output_device, mixer_control_name) = select_alsa_card_config(&cards);
    let interpolation = select_shairport_interpolation(std::env::consts::ARCH);
    let conf = format!(
        r#"// Generated by robine-wake (AUD-002)
general = {{
    name = "Robine Wake Bedroom";
    interpolation = "{interpolation}";
}};

alsa = {{
    output_device = "{output_device}";
    output_format = "S32";
    mixer_control_name = "{mixer_control_name}";
}};
"#
    );
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(dest, conf)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioRecord {
    pub session_id: String,
    pub action: String,
    pub sound_id: Option<String>,
    pub gain: Option<i64>,
}

/// Session bookkeeping (AUD-001.1) and, when an [`AlsaOutput`] is attached,
/// the real speaker. Without one (host, QEMU, tests) commands are only recorded.
pub struct AudioSink {
    arbitrator: AudioArbitrator,
    inner: Mutex<AudioInner>,
    output: Option<AlsaOutput>,
}

struct AudioInner {
    active_session_id: Option<String>,
    current_sound_id: Option<String>,
    current_gain: i64,
    is_playing: bool,
    history: Vec<AudioRecord>,
}

impl AudioSink {
    pub fn new() -> Self {
        let service_dir = std::env::var("ROBINE_RS_SERVICES")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/etc/service"));
        Self::with_service_dir(service_dir)
    }

    pub fn with_service_dir(service_dir: impl Into<PathBuf>) -> Self {
        Self {
            arbitrator: AudioArbitrator::new(service_dir),
            inner: Mutex::new(AudioInner {
                active_session_id: None,
                current_sound_id: None,
                current_gain: 0,
                is_playing: false,
                history: Vec::new(),
            }),
            output: None,
        }
    }

    /// Drives the speaker through `output` from now on.
    pub fn with_output(mut self, output: AlsaOutput) -> Self {
        self.output = Some(output);
        self
    }

    /// The `audio` entry of `/health`: which driver plays and whether it can.
    pub fn output_status(&self) -> serde_json::Value {
        match &self.output {
            Some(output) => output.status(),
            None => serde_json::json!({ "driver": "memory", "state": "unavailable" }),
        }
    }

    #[allow(dead_code)]
    pub fn arbitrator(&self) -> &AudioArbitrator {
        &self.arbitrator
    }

    pub fn airplay_available(&self) -> bool {
        self.arbitrator.airplay_available()
    }

    pub fn bluetooth_available(&self) -> bool {
        self.arbitrator.bluetooth_available()
    }

    #[allow(dead_code)]
    pub fn is_preempted(&self) -> bool {
        self.arbitrator.is_preempted()
    }

    #[allow(dead_code)]
    pub fn is_playing(&self) -> bool {
        self.inner.lock().unwrap().is_playing
    }

    #[allow(dead_code)]
    pub fn current_gain(&self) -> i64 {
        self.inner.lock().unwrap().current_gain
    }

    #[allow(dead_code)]
    pub fn current_sound_id(&self) -> Option<String> {
        self.inner.lock().unwrap().current_sound_id.clone()
    }

    #[allow(dead_code)]
    pub fn history(&self) -> Vec<AudioRecord> {
        self.inner.lock().unwrap().history.clone()
    }
}

impl Default for AudioSink {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioPort for AudioSink {
    async fn play(&self, session_id: &str, sound_id: &str, gain: i64) -> Result<(), String> {
        // Preempt external music receivers before opening output for an alarm (AUD-001, AUD-002, AUD-003)
        self.arbitrator.preempt().await;

        let safe_gain = {
            let mut state = self.inner.lock().unwrap();

            // AUD-001.1: An audio command from an older session does not affect the active session
            if let Some(active) = &state.active_session_id {
                if active != session_id && state.is_playing {
                    return Err(format!(
                    "audio output already owned by session '{active}', rejecting session '{session_id}'"
                ));
                }
            }

            // AUD-001.2: Gain must be clamped to safety ceiling
            let safe_gain = gain.clamp(0, 100);

            state.active_session_id = Some(session_id.to_string());
            state.current_sound_id = Some(sound_id.to_string());
            state.current_gain = safe_gain;
            state.is_playing = true;
            state.history.push(AudioRecord {
                session_id: session_id.to_string(),
                action: "play".to_string(),
                sound_id: Some(sound_id.to_string()),
                gain: Some(safe_gain),
            });
            safe_gain
        };

        match &self.output {
            Some(output) => output.play(sound_id, safe_gain).await,
            None => Ok(()),
        }
    }

    async fn set_gain(&self, session_id: &str, gain: i64) -> Result<(), String> {
        let safe_gain = {
            let mut state = self.inner.lock().unwrap();

            // Ignore gain changes for non-active sessions
            if state.active_session_id.as_deref() != Some(session_id) {
                return Ok(());
            }

            let safe_gain = gain.clamp(0, 100);
            state.current_gain = safe_gain;
            state.history.push(AudioRecord {
                session_id: session_id.to_string(),
                action: "set_gain".to_string(),
                sound_id: None,
                gain: Some(safe_gain),
            });
            safe_gain
        };

        match &self.output {
            Some(output) => output.set_gain(safe_gain).await,
            None => Ok(()),
        }
    }

    async fn stop(&self, session_id: &str) -> Result<(), String> {
        let should_restore = {
            let mut state = self.inner.lock().unwrap();

            // Ignore stop commands for non-active sessions
            if state.active_session_id.as_deref() != Some(session_id) {
                false
            } else {
                state.is_playing = false;
                state.active_session_id = None;
                state.history.push(AudioRecord {
                    session_id: session_id.to_string(),
                    action: "stop".to_string(),
                    sound_id: None,
                    gain: None,
                });
                true
            }
        };

        if should_restore {
            if let Some(output) = &self.output {
                output.stop().await;
            }
            // Restore music receivers after session ends (AUD-001, AUD-002, AUD-003)
            self.arbitrator.restore().await;
        }

        Ok(())
    }
}

/// A player that fails is restarted until the session stops it: a silent
/// alarm is worse than a late one. The last delay repeats (as in v1).
const PLAYER_RETRY_DELAYS_MS: &[u64] = &[250, 500, 1_000, 2_000];
const MINIMUM_AUDIBLE_DB: f64 = -45.0;
const MAXIMUM_SAFE_DB: f64 = 0.0;

/// Where and with what the speaker is driven (PLT-005).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlsaConfig {
    /// Playback device, e.g. `plughw:CARD=sndrpihifiberry,DEV=0`.
    pub device: String,
    /// Control device for `amixer -D`, the `hw:` form of `device`.
    pub mixer_device: String,
    /// Mixer control, `Digital` on a HiFiBerry DAC+.
    pub control: String,
    pub aplay: Option<PathBuf>,
    pub mpg123: Option<PathBuf>,
    pub amixer: Option<PathBuf>,
}

impl AlsaConfig {
    /// `ROBINE_ALSA_DEVICE` (`auto` reads `/proc/asound/cards`),
    /// `ROBINE_ALSA_MIXER_CONTROL`, and the players found on `PATH`
    /// (`ROBINE_APLAY`, `ROBINE_MPG123`, `ROBINE_AMIXER` override them).
    pub fn from_env() -> Self {
        let cards = std::fs::read_to_string("/proc/asound/cards").unwrap_or_default();
        let (detected_device, detected_control) = select_alsa_card_config(&cards);
        let device = match std::env::var("ROBINE_ALSA_DEVICE") {
            Ok(value) if !value.is_empty() && value != "auto" => value,
            _ => detected_device.to_string(),
        };
        let control = match std::env::var("ROBINE_ALSA_MIXER_CONTROL") {
            Ok(value) if !value.is_empty() => value,
            _ => detected_control.to_string(),
        };
        Self {
            mixer_device: mixer_device(&device),
            device,
            control,
            aplay: find_executable("ROBINE_APLAY", "aplay"),
            mpg123: find_executable("ROBINE_MPG123", "mpg123"),
            amixer: find_executable("ROBINE_AMIXER", "amixer"),
        }
    }

    /// The player and its arguments for one sound file.
    pub fn playback_command(&self, path: &Path) -> Result<(PathBuf, Vec<String>), String> {
        let file = path.to_string_lossy().into_owned();
        match path.extension().and_then(|e| e.to_str()) {
            Some("wav") => self
                .aplay
                .clone()
                .map(|exe| {
                    (
                        exe,
                        vec![
                            "--quiet".into(),
                            "--device".into(),
                            self.device.clone(),
                            file,
                        ],
                    )
                })
                .ok_or_else(|| "aplay_not_found".to_string()),
            Some("mp3") => self
                .mpg123
                .clone()
                .map(|exe| {
                    (
                        exe,
                        vec![
                            "--quiet".into(),
                            "--audiodevice".into(),
                            self.device.clone(),
                            file,
                        ],
                    )
                })
                .ok_or_else(|| "mpg123_not_found".to_string()),
            _ => Err("unsupported_audio_format".to_string()),
        }
    }

    /// `amixer -D <hw> -- sset <control> <level>`.
    pub fn amixer_args(&self, gain: i64) -> Vec<String> {
        vec![
            "-D".into(),
            self.mixer_device.clone(),
            "--".into(),
            "sset".into(),
            self.control.clone(),
            amixer_gain(gain),
        ]
    }
}

/// Whether `/proc/asound/cards` lists any card.
pub fn sound_card_present(asound_cards: &str) -> bool {
    asound_cards
        .lines()
        .any(|line| line.trim_start().starts_with(|c: char| c.is_ascii_digit()))
}

/// `plughw:X` controls through `hw:X`; any other name is used as is.
pub fn mixer_device(device: &str) -> String {
    match device.strip_prefix("plughw:") {
        Some(card) => format!("hw:{card}"),
        None => device.to_string(),
    }
}

/// Gain 0..=100 to an `amixer` level, as v1: 0 is mute, 1 is the quietest
/// audible level (-45 dB) and 100 the safe maximum (0 dB), linear in dB.
pub fn amixer_gain(gain: i64) -> String {
    let gain = gain.clamp(0, 100);
    if gain == 0 {
        return "0%".to_string();
    }
    let ratio = (gain - 1) as f64 / 99.0;
    let decibels = MINIMUM_AUDIBLE_DB + ratio * (MAXIMUM_SAFE_DB - MINIMUM_AUDIBLE_DB);
    format!("{decibels:.1}dB")
}

fn find_executable(variable: &str, name: &str) -> Option<PathBuf> {
    if let Ok(value) = std::env::var(variable) {
        if !value.is_empty() {
            return Some(PathBuf::from(value));
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

struct Player {
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

/// The speaker: one looping player process at a time and the mixer level.
pub struct AlsaOutput {
    config: AlsaConfig,
    sounds: std::sync::Arc<crate::sounds::Sounds>,
    player: tokio::sync::Mutex<Option<Player>>,
}

impl AlsaOutput {
    pub fn new(config: AlsaConfig, sounds: std::sync::Arc<crate::sounds::Sounds>) -> Self {
        Self {
            config,
            sounds,
            player: tokio::sync::Mutex::new(None),
        }
    }

    pub fn status(&self) -> serde_json::Value {
        let cards = std::fs::read_to_string("/proc/asound/cards").unwrap_or_default();
        let card = sound_card_present(&cards);
        let player = self.config.mpg123.is_some() || self.config.aplay.is_some();
        serde_json::json!({
            "driver": "alsa",
            "state": if card && player { "available" } else { "unavailable" },
            "card": card,
            "device": self.config.device,
            "mixer_control": self.config.control,
            "aplay": self.config.aplay.is_some(),
            "mpg123": self.config.mpg123.is_some(),
            "amixer": self.config.amixer.is_some(),
            "meditation_ambience": "recorded_stereo_with_procedural_fallback",
        })
    }

    /// The command for `sound_id`, falling back to the default tone when the
    /// sound is missing or its player is not installed.
    fn command_for(&self, sound_id: &str) -> Result<(PathBuf, Vec<String>), String> {
        let primary = self
            .sounds
            .file_for(sound_id)
            .ok_or_else(|| format!("sound_not_found: {sound_id}"))
            .and_then(|path| self.config.playback_command(&path));
        match primary {
            Ok(command) => Ok(command),
            Err(reason) if sound_id != "default" => {
                eprintln!("audio: {reason}; playing the default sound instead");
                self.sounds
                    .file_for("default")
                    .ok_or_else(|| "default_sound_missing".to_string())
                    .and_then(|path| self.config.playback_command(&path))
            }
            Err(reason) => Err(reason),
        }
    }

    pub async fn play(&self, sound_id: &str, gain: i64) -> Result<(), String> {
        // The level first, so the sound never starts at the previous one.
        let gain_result = self.set_gain(gain).await;
        let (executable, args, procedural) = self.player_for(sound_id)?;

        let mut player = self.player.lock().await;
        if let Some(previous) = player.take() {
            stop_player(previous).await;
        }
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let task = if procedural {
            tokio::spawn(crate::meditation_dsp::player(executable, args, meditation_seed(), stopped))
        } else {
            tokio::spawn(player_loop(executable, args, stopped))
        };
        *player = Some(Player { stop, task });
        gain_result
    }

    /// The player of `sound_id`; the breathing ambience is the recorded storm,
    /// or the procedural soundscape on `aplay` when the recording is missing
    /// (`Alsa.play/2`, `recorded_stereo_with_procedural_fallback`).
    fn player_for(&self, sound_id: &str) -> Result<(PathBuf, Vec<String>, bool), String> {
        if sound_id != crate::breathing::SOUND {
            return self.command_for(sound_id).map(|(executable, args)| (executable, args, false));
        }
        let recorded = self
            .sounds
            .file_for(crate::breathing::RECORDING)
            .and_then(|path| self.config.playback_command(&path).ok());
        match recorded {
            Some((executable, args)) => Ok((executable, args, false)),
            None => match &self.config.aplay {
                Some(aplay) => Ok((aplay.clone(), crate::meditation_dsp::aplay_args(&self.config.device), true)),
                None => Err("meditation_audio_unavailable".to_string()),
            },
        }
    }

    pub async fn set_gain(&self, gain: i64) -> Result<(), String> {
        let Some(amixer) = &self.config.amixer else {
            return Err("amixer_not_found".to_string());
        };
        let output = tokio::process::Command::new(amixer)
            .args(self.config.amixer_args(gain))
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .map_err(|e| format!("amixer: {e}"))?;
        if output.status.success() {
            Ok(())
        } else {
            let reason = format!(
                "amixer exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            eprintln!("audio: {reason}");
            Err(reason)
        }
    }

    pub async fn stop(&self) {
        if let Some(player) = self.player.lock().await.take() {
            stop_player(player).await;
        }
    }

    #[cfg(test)]
    async fn is_running(&self) -> bool {
        self.player
            .lock()
            .await
            .as_ref()
            .is_some_and(|p| !p.task.is_finished())
    }
}

/// `:erlang.unique_integer([:positive, :monotonic])` seeds v1's soundscape:
/// any seed will do, each session sounds a little different.
fn meditation_seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(1)
}

async fn stop_player(player: Player) {
    let _ = player.stop.send(true);
    let _ = player.task.await;
}

/// Plays the file over and over until told to stop; a player that fails to
/// start or exits with an error is restarted after a growing delay.
async fn player_loop(
    executable: PathBuf,
    args: Vec<String>,
    mut stopped: tokio::sync::watch::Receiver<bool>,
) {
    let mut failures = 0usize;
    while !*stopped.borrow() {
        let spawned = tokio::process::Command::new(&executable)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn();
        let succeeded = match spawned {
            Ok(mut child) => {
                tokio::select! {
                    status = child.wait() => match status {
                        Ok(status) if status.success() => true,
                        Ok(status) => {
                            eprintln!("audio: {} exited with {status}", executable.display());
                            false
                        }
                        Err(e) => {
                            eprintln!("audio: waiting for {}: {e}", executable.display());
                            false
                        }
                    },
                    _ = stopped.changed() => {
                        let _ = child.kill().await;
                        return;
                    }
                }
            }
            Err(e) => {
                eprintln!("audio: cannot start {}: {e}", executable.display());
                false
            }
        };

        if succeeded {
            failures = 0;
            continue;
        }
        let delay = PLAYER_RETRY_DELAYS_MS[failures.min(PLAYER_RETRY_DELAYS_MS.len() - 1)];
        failures += 1;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
            _ = stopped.changed() => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn plays_and_stops_audio_recording_commands() {
        let sink = AudioSink::new();
        assert!(!sink.is_playing());

        sink.play("sess-1", "jungle_sunrise", 40).await.unwrap();
        assert!(sink.is_playing());
        assert_eq!(sink.current_gain(), 40);
        assert_eq!(sink.current_sound_id().as_deref(), Some("jungle_sunrise"));

        sink.set_gain("sess-1", 60).await.unwrap();
        assert_eq!(sink.current_gain(), 60);

        sink.stop("sess-1").await.unwrap();
        assert!(!sink.is_playing());

        let history = sink.history();
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].action, "play");
        assert_eq!(history[1].action, "set_gain");
        assert_eq!(history[2].action, "stop");
    }

    #[tokio::test]
    async fn ignores_stale_session_commands() {
        let sink = AudioSink::new();
        sink.play("sess-active", "alarm_sound", 50).await.unwrap();

        // Stale session commands are ignored
        sink.set_gain("sess-old", 90).await.unwrap();
        assert_eq!(sink.current_gain(), 50);

        sink.stop("sess-old").await.unwrap();
        assert!(sink.is_playing());
    }

    #[tokio::test]
    async fn arbitrator_preempts_and_restores_receivers() {
        let temp = std::env::temp_dir().join(format!("audio-test-{}", uuid::Uuid::new_v4()));
        let shairport_dir = temp.join("shairport-sync");
        let bluealsa_dir = temp.join("bluealsa-aplay");
        std::fs::create_dir_all(&shairport_dir).unwrap();
        std::fs::create_dir_all(&bluealsa_dir).unwrap();

        let sink = AudioSink::with_service_dir(&temp);
        assert!(sink.airplay_available());
        assert!(sink.bluetooth_available());
        assert!(!sink.is_preempted());

        sink.play("sess-1", "alarm", 50).await.unwrap();
        assert!(sink.is_preempted());

        sink.stop("sess-1").await.unwrap();
        assert!(!sink.is_preempted());
    }

    #[test]
    fn generates_shairport_configuration_file() {
        let temp = std::env::temp_dir().join(format!("shairport-conf-{}", uuid::Uuid::new_v4()));
        let conf_file = temp.join("shairport-sync.conf");
        generate_shairport_config(&conf_file).unwrap();

        let contents = std::fs::read_to_string(&conf_file).unwrap();
        assert!(contents.contains("Robine Wake Bedroom"));
        assert!(contents.contains("plughw:CARD="));
        assert!(contents.contains("Digital"));
    }

    #[test]
    fn selects_innomaker_merus_justboom_and_hifiberry_alsa_cards() {
        let innomaker_merus_proc = " 0 [sndrpimerusamp ]: Merus_Amp - snd_rpi_merus_amp\n                      snd_rpi_merus_amp\n";
        assert_eq!(
            select_alsa_card_config(innomaker_merus_proc),
            ("plughw:CARD=sndrpimerusamp,DEV=0", "A.Mstr Vol")
        );

        let justboom_proc = " 0 [sndrpijustboomd]: JustBoomDac - snd_rpi_justboom_dac\n                      snd_rpi_justboom_dac\n";
        assert_eq!(
            select_alsa_card_config(justboom_proc),
            ("plughw:CARD=sndrpijustboomd,DEV=0", "Digital")
        );

        let hifiberry_proc = " 0 [sndrpihifiberry]: HifiBerryDacPlu - snd_rpi_hifiberry_dacplus\n                      snd_rpi_hifiberry_dacplus\n";
        assert_eq!(
            select_alsa_card_config(hifiberry_proc),
            ("plughw:CARD=sndrpihifiberry,DEV=0", "Digital")
        );

        assert_eq!(
            select_alsa_card_config(""),
            ("plughw:CARD=Amp2,DEV=0", "Digital")
        );

        assert_eq!(select_shairport_interpolation("arm"), "basic");
        assert_eq!(select_shairport_interpolation("aarch64"), "soxr");
    }

    #[test]
    fn detects_a_sound_card() {
        assert!(!sound_card_present(""));
        assert!(!sound_card_present("--- no soundcards ---\n"));
        assert!(sound_card_present(
            " 0 [sndrpihifiberry]: HifiberryDacp - snd_rpi_hifiberry_dacplus\n                      snd_rpi_hifiberry_dacplus\n"
        ));
    }

    #[test]
    fn maps_gain_to_v1_amixer_levels() {
        assert_eq!(amixer_gain(0), "0%");
        assert_eq!(amixer_gain(1), "-45.0dB");
        assert_eq!(amixer_gain(100), "0.0dB");
        assert_eq!(amixer_gain(50), "-22.7dB");
        assert_eq!(amixer_gain(250), "0.0dB");
        assert_eq!(amixer_gain(-3), "0%");
    }

    fn test_config(dir: &Path) -> AlsaConfig {
        AlsaConfig {
            device: "plughw:CARD=sndrpihifiberry,DEV=0".into(),
            mixer_device: mixer_device("plughw:CARD=sndrpihifiberry,DEV=0"),
            control: "Digital".into(),
            aplay: Some(dir.join("aplay")),
            mpg123: Some(dir.join("mpg123")),
            amixer: Some(dir.join("amixer")),
        }
    }

    #[test]
    fn builds_player_and_mixer_commands() {
        let config = test_config(Path::new("/bin"));
        assert_eq!(config.mixer_device, "hw:CARD=sndrpihifiberry,DEV=0");
        assert_eq!(
            config.amixer_args(100),
            [
                "-D",
                "hw:CARD=sndrpihifiberry,DEV=0",
                "--",
                "sset",
                "Digital",
                "0.0dB"
            ]
        );
        let (exe, args) = config.playback_command(Path::new("/s/a.mp3")).unwrap();
        assert_eq!(exe, PathBuf::from("/bin/mpg123"));
        assert_eq!(
            args,
            [
                "--quiet",
                "--audiodevice",
                "plughw:CARD=sndrpihifiberry,DEV=0",
                "/s/a.mp3"
            ]
        );
        let (exe, args) = config.playback_command(Path::new("/s/b.wav")).unwrap();
        assert_eq!(exe, PathBuf::from("/bin/aplay"));
        assert_eq!(
            args[..3],
            ["--quiet", "--device", "plughw:CARD=sndrpihifiberry,DEV=0"]
        );
        assert!(config.playback_command(Path::new("/s/c.ogg")).is_err());

        let missing = AlsaConfig {
            mpg123: None,
            ..config
        };
        assert_eq!(
            missing.playback_command(Path::new("/s/a.mp3")).unwrap_err(),
            "mpg123_not_found"
        );
    }

    /// A fake `aplay` / `amixer` that log their arguments; `aplay` keeps
    /// playing until killed.
    fn fake_tools(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let log = dir.join("calls.log");
        let script = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\necho \"{name} $*\" >> {}\n{body}\n",
                    log.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        script(
            "aplay",
            "echo $$ > \"$(dirname \"$0\")/aplay.pid\"\nexec sleep 30",
        );
        script("amixer", "exit 0");
    }

    fn process_alive(pid: i32) -> bool {
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[tokio::test]
    async fn drives_the_speaker_and_stops_the_player() {
        let dir = std::env::temp_dir().join(format!("alsa-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        fake_tools(&dir);
        let sounds = std::sync::Arc::new(crate::sounds::Sounds::with_custom(
            dir.join("bundled"),
            dir.join("custom"),
        ));
        sounds.ensure_default().unwrap();

        let sink = AudioSink::with_service_dir(dir.join("service"))
            .with_output(AlsaOutput::new(test_config(&dir), sounds));
        // An unknown sound falls back to the default tone.
        sink.play("sess-1", "no_such_sound", 40).await.unwrap();
        sink.set_gain("sess-1", 0).await.unwrap();

        let pid_file = dir.join("aplay.pid");
        let mut pid = None;
        for _ in 0..100 {
            if let Some(p) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
            {
                pid = Some(p);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let pid = pid.expect("aplay was not started");
        assert!(process_alive(pid));
        assert!(sink.output.as_ref().unwrap().is_running().await);

        // A stale session cannot stop it.
        sink.stop("sess-old").await.unwrap();
        assert!(process_alive(pid));

        sink.stop("sess-1").await.unwrap();
        assert!(!sink.output.as_ref().unwrap().is_running().await);
        let mut gone = false;
        for _ in 0..100 {
            // kill(pid, 0) still succeeds on a zombie; the reaped child is gone.
            if !process_alive(pid) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "aplay still running after stop");

        let calls = std::fs::read_to_string(dir.join("calls.log")).unwrap();
        let amixer: Vec<&str> = calls.lines().filter(|l| l.starts_with("amixer")).collect();
        assert_eq!(
            amixer,
            [
                "amixer -D hw:CARD=sndrpihifiberry,DEV=0 -- sset Digital -27.3dB",
                "amixer -D hw:CARD=sndrpihifiberry,DEV=0 -- sset Digital 0%",
            ]
        );
        let aplay: Vec<&str> = calls.lines().filter(|l| l.starts_with("aplay")).collect();
        assert_eq!(aplay.len(), 1);
        assert!(aplay[0].starts_with("aplay --quiet --device plughw:CARD=sndrpihifiberry,DEV=0 "));
        assert!(aplay[0].ends_with("custom/default.wav"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn restarts_a_player_that_ends() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("alsa-loop-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let counter = dir.join("runs");
        let exe = dir.join("player");
        std::fs::write(
            &exe,
            format!("#!/bin/sh\necho x >> {}\n", counter.display()),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (stop, stopped) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(player_loop(exe, vec![], stopped));
        let mut runs = 0;
        for _ in 0..100 {
            runs = std::fs::read_to_string(&counter)
                .map(|s| s.lines().count())
                .unwrap_or(0);
            if runs >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(runs >= 3, "the sound did not loop ({runs} runs)");
        stop.send(true).unwrap();
        task.await.unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }
}
