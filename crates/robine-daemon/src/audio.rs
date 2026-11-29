//! Audio port adapter, arbitrator, and mock recording sink (AUD-001, AUD-002, AUD-003, PRD-002).
//!
//! Provides an in-memory testable AudioPort implementation that tracks audio commands,
//! gain changes, verifies session ownership (AUD-001.1), and arbitrates output
//! by suspending the music receivers (AirPlay, Bluetooth) before alarm playback
//! and resuming them afterwards, as `RobineWake.Audio` does (AUD-001, AUD-002.2, AUD-003.2).

use robine_ports::AudioPort;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A music receiver (`RobineWake.AirPlay`, `RobineWake.BluetoothAudio`):
/// it releases ALSA on `suspend` before wake audio opens it, within a second
/// (a receiver that does not is killed), and takes it back on `resume`.
pub trait MusicReceiver: Send + Sync {
    /// Its `Health.snapshot/0` entry (`airplay`, `bluetooth_audio`).
    fn key(&self) -> &'static str;
    fn suspend(&self);
    fn resume(&self);
    fn status(&self) -> serde_json::Value;
}

/// `Audio.suspend_music_receivers/0` and `resume_music_receivers/1`.
pub struct AudioArbitrator {
    receivers: Vec<Arc<dyn MusicReceiver>>,
    is_preempted: AtomicBool,
}

impl AudioArbitrator {
    pub fn new(receivers: Vec<Arc<dyn MusicReceiver>>) -> Self {
        Self { receivers, is_preempted: AtomicBool::new(false) }
    }

    #[allow(dead_code)]
    pub fn is_preempted(&self) -> bool {
        self.is_preempted.load(Ordering::SeqCst)
    }

    /// Each receiver releases ALSA in turn (AirPlay, then Bluetooth). A
    /// failing receiver is logged and skipped: it must never stop the alarm.
    pub async fn preempt(&self) {
        if self.is_preempted.swap(true, Ordering::SeqCst) {
            return;
        }
        for receiver in &self.receivers {
            let receiver = receiver.clone();
            let key = receiver.key();
            if let Err(error) = tokio::task::spawn_blocking(move || receiver.suspend()).await {
                eprintln!("audio: {key} suspend failed: {error}");
            }
        }
    }

    /// The receivers take the speaker back once the wake session released it.
    pub async fn restore(&self) {
        if !self.is_preempted.swap(false, Ordering::SeqCst) {
            return;
        }
        for receiver in &self.receivers {
            let receiver = receiver.clone();
            let key = receiver.key();
            if let Err(error) = tokio::task::spawn_blocking(move || receiver.resume()).await {
                eprintln!("audio: {key} resume failed: {error}");
            }
        }
    }

    pub fn receiver_status(&self, key: &str) -> Option<serde_json::Value> {
        self.receivers.iter().find(|receiver| receiver.key() == key).map(|receiver| receiver.status())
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
        Self {
            arbitrator: AudioArbitrator::new(Vec::new()),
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

    /// The music receivers that yield the speaker to wake audio.
    pub fn with_receivers(mut self, receivers: Vec<Arc<dyn MusicReceiver>>) -> Self {
        self.arbitrator = AudioArbitrator::new(receivers);
        self
    }

    /// A receiver's `Health.snapshot/0` entry, if attached.
    pub fn receiver_status(&self, key: &str) -> Option<serde_json::Value> {
        self.arbitrator.receiver_status(key)
    }

    /// `restore_music_level/1` at boot: the sound card may still be probing,
    /// so the music level is retried every second until the mixer accepts
    /// it. Wake audio owns the mixer while it plays and supersedes it.
    pub async fn restore_music_level_at_boot(self: Arc<Self>) {
        let Some(output) = &self.output else { return };
        for _ in 0..MUSIC_LEVEL_ATTEMPTS {
            if self.inner.lock().unwrap().is_playing {
                return;
            }
            if output.set_music_level(music_mixer_db()).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        eprintln!("audio: music level still not applied after {MUSIC_LEVEL_ATTEMPTS} attempts");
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

        // The music receivers release ALSA before an alarm opens it (AUD-001, AUD-002, AUD-003).
        self.arbitrator.preempt().await;

        match &self.output {
            Some(output) => output.play(sound_id, safe_gain).await,
            None => Ok(()),
        }
    }

    async fn set_gain(&self, session_id: &str, gain: i64) -> Result<(), String> {
        let safe_gain = {
            let mut state = self.inner.lock().unwrap();

            // Audio.set_gain/2: only the active session, with a gain in 0..100
            // (audio_safety_ceiling 100); anything else is a stale session.
            if state.active_session_id.as_deref() != Some(session_id) || !(0..=100).contains(&gain) {
                return Err("stale_session".to_string());
            }

            let safe_gain = gain;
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
                // Between alarms the mixer stays at the music level; the
                // receivers attenuate in software.
                if let Err(error) = output.set_music_level(music_mixer_db()).await {
                    eprintln!("audio: music level not applied: {error}");
                }
            }
            // Resume the music receivers after the session ends (AUD-001, AUD-002, AUD-003).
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
/// Music receivers attenuate in software below this hardware level; it is
/// separate from the wake-audio ceiling above.
const MAXIMUM_MUSIC_DB: f64 = 0.0;
const MUSIC_LEVEL_ATTEMPTS: u32 = 120;
/// Stopping a receiver returns before its process has closed the card.
const OUTPUT_RELEASE_TIMEOUT: Duration = Duration::from_millis(3_000);
const RELEASE_POLL: Duration = Duration::from_millis(50);

/// `music_mixer_db` (`ROBINE_MUSIC_MIXER_DB`, 0 dB as v1).
fn music_mixer_db() -> f64 {
    std::env::var("ROBINE_MUSIC_MIXER_DB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0.0)
}

/// `Alsa.music_level_args/1`'s level.
pub fn music_level(decibels: f64) -> String {
    format!("{:.1}dB", decibels.min(MAXIMUM_MUSIC_DB))
}

/// `Alsa.pcm_status_glob/1`: the playback substreams of the output's card,
/// or of every card when the device does not name one by number.
fn pcm_status_paths(device: &str, asound: &Path) -> Vec<PathBuf> {
    let card = device
        .strip_prefix("plug")
        .unwrap_or(device)
        .strip_prefix("hw:")
        .map(|rest| rest.strip_prefix("CARD=").unwrap_or(rest))
        .map(|rest| rest.chars().take_while(char::is_ascii_digit).collect::<String>())
        .filter(|digits| !digits.is_empty());
    let entries = |dir: &Path, keep: &dyn Fn(&str) -> bool| -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| keep(&entry.file_name().to_string_lossy()))
            .map(|entry| entry.path())
            .collect();
        paths.sort();
        paths
    };
    let cards = match card {
        Some(card) => vec![asound.join(format!("card{card}"))],
        None => entries(asound, &|name| name.starts_with("card")),
    };
    cards
        .iter()
        .flat_map(|card| entries(card, &|name| name.starts_with("pcm") && name.ends_with('p')))
        .flat_map(|pcm| entries(&pcm, &|name| name.starts_with("sub")))
        .map(|sub| sub.join("status"))
        .collect()
}

/// `Alsa.output_released?/1`: every substream reads `closed`.
fn output_released(paths: &[PathBuf]) -> bool {
    paths.iter().all(|path| match std::fs::read_to_string(path) {
        Ok(status) => status.trim() == "closed",
        Err(_) => true,
    })
}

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
/// The control device of a playback device, as v1's `mixer_device/0`
/// (`plughw:0` → `hw:0`). A control has no PCM device: the `DEV=` of the
/// named form (`plughw:CARD=x,DEV=0`) is dropped, ALSA refuses it.
pub fn mixer_device(device: &str) -> String {
    let card = match device.strip_prefix("plughw:") {
        Some(card) => format!("hw:{card}"),
        None => device.to_string(),
    };
    match card.split_once(",DEV=") {
        Some((control, _)) if control.starts_with("hw:") => control.to_string(),
        _ => card,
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
        self.await_output_released(OUTPUT_RELEASE_TIMEOUT).await;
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

    /// `Alsa.set_music_level/1`: the hardware level the receivers play under.
    pub async fn set_music_level(&self, decibels: f64) -> Result<(), String> {
        let Some(amixer) = &self.config.amixer else {
            return Err("amixer_not_found".to_string());
        };
        let args = [
            "-D".to_string(),
            self.config.mixer_device.clone(),
            "--".into(),
            "sset".into(),
            self.config.control.clone(),
            music_level(decibels),
        ];
        let output = tokio::process::Command::new(amixer)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .map_err(|e| format!("amixer: {e}"))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!("amixer exited with {}", output.status))
        }
    }

    /// `Alsa.await_output_released/1`: a receiver may still be closing the
    /// card. A card still busy after the timeout is logged only: the player
    /// retries.
    async fn await_output_released(&self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        let paths = pcm_status_paths(&self.config.device, Path::new("/proc/asound"));
        while !output_released(&paths) {
            if tokio::time::Instant::now() >= deadline {
                eprintln!("audio: wake audio starts on a busy output");
                return;
            }
            tokio::time::sleep(RELEASE_POLL).await;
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

        // Stale session commands are refused (Audio.set_gain/2) and change nothing.
        assert_eq!(sink.set_gain("sess-old", 90).await.unwrap_err(), "stale_session");
        assert_eq!(sink.set_gain("sess-active", 101).await.unwrap_err(), "stale_session");
        assert_eq!(sink.current_gain(), 50);

        sink.stop("sess-old").await.unwrap();
        assert!(sink.is_playing());
    }

    /// Records the arbitration calls in a shared journal.
    struct FakeReceiver {
        key: &'static str,
        journal: Arc<Mutex<Vec<String>>>,
    }

    impl MusicReceiver for FakeReceiver {
        fn key(&self) -> &'static str {
            self.key
        }
        fn suspend(&self) {
            self.journal.lock().unwrap().push(format!("{} suspend", self.key));
        }
        fn resume(&self) {
            self.journal.lock().unwrap().push(format!("{} resume", self.key));
        }
        fn status(&self) -> serde_json::Value {
            serde_json::json!({ "state": "available" })
        }
    }

    fn fake_receivers(journal: &Arc<Mutex<Vec<String>>>) -> Vec<Arc<dyn MusicReceiver>> {
        ["airplay", "bluetooth_audio"]
            .into_iter()
            .map(|key| Arc::new(FakeReceiver { key, journal: journal.clone() }) as Arc<dyn MusicReceiver>)
            .collect()
    }

    #[tokio::test]
    async fn wake_audio_suspends_the_receivers_once_and_resumes_them_on_stop() {
        let journal = Arc::new(Mutex::new(Vec::new()));
        let sink = AudioSink::new().with_receivers(fake_receivers(&journal));
        assert!(!sink.is_preempted());
        assert_eq!(sink.receiver_status("airplay").unwrap()["state"], "available");
        assert!(sink.receiver_status("lora").is_none());

        sink.play("sess-1", "alarm", 50).await.unwrap();
        assert!(sink.is_preempted());
        // A retry or a new sound of the same alarm keeps them suspended.
        sink.play("sess-1", "other", 50).await.unwrap();
        // A stale session neither suspends nor resumes them.
        assert!(sink.play("sess-old", "alarm", 50).await.is_err());
        sink.stop("sess-old").await.unwrap();
        assert_eq!(*journal.lock().unwrap(), ["airplay suspend", "bluetooth_audio suspend"]);

        sink.stop("sess-1").await.unwrap();
        assert!(!sink.is_preempted());
        assert_eq!(
            *journal.lock().unwrap(),
            ["airplay suspend", "bluetooth_audio suspend", "airplay resume", "bluetooth_audio resume"]
        );
    }

    /// End to end with the real receivers: a hung AirPlay receiver is killed
    /// within a second, so the alarm starts at most then.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_receiver_that_hangs_never_holds_up_the_alarm() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("robine-airplayd");
        // Ignores every command, as a wedged receiver would.
        std::fs::write(&executable, "#!/bin/sh\necho '{\"event\":\"ready\"}'\nwhile read -r line; do :; done\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let airplay = Arc::new(crate::air_play::AirPlay::start(
            crate::air_play::AirPlayConfig {
                enabled: true,
                name: "Robine Wake Bedroom".into(),
                executable,
                device: "plughw:0".into(),
                data_dir: dir.path().join("airplay"),
                restart_delay: Duration::from_millis(10),
            },
            Box::new(|| true),
        ));
        for _ in 0..300 {
            if airplay.status()["state"] == "available" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let sink = AudioSink::new().with_receivers(vec![airplay.clone()]);
        let started = std::time::Instant::now();
        sink.play("sess-1", "alarm", 50).await.unwrap();
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_millis(1_500), "{elapsed:?}");
        assert_eq!(sink.receiver_status("airplay").unwrap()["state"], "suspended");
        sink.stop("sess-1").await.unwrap();
        assert_eq!(airplay.status()["state"], "available", "a fresh receiver after the alarm");
    }

    #[test]
    fn waits_for_the_playback_substreams_of_the_output_card() {
        let asound = tempfile::tempdir().unwrap();
        let substream = |card: &str, pcm: &str, status: &str| {
            let dir = asound.path().join(card).join(pcm).join("sub0");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("status"), status).unwrap();
            dir.join("status")
        };
        let playback = substream("card0", "pcm0p", "state: RUNNING\n");
        substream("card0", "pcm0c", "state: RUNNING\n");
        let other = substream("card1", "pcm0p", "closed\n");

        assert_eq!(pcm_status_paths("plughw:0", asound.path()), vec![playback.clone()]);
        assert_eq!(pcm_status_paths("hw:CARD=1,DEV=0", asound.path()), vec![other.clone()]);
        assert_eq!(pcm_status_paths("plughw:CARD=sndrpihifiberry,DEV=0", asound.path()), [playback.clone(), other.clone()]);
        assert!(!output_released(&[playback.clone(), other.clone()]));
        std::fs::write(&playback, "closed\n").unwrap();
        assert!(output_released(&[playback, other]));
        assert!(output_released(&[asound.path().join("gone")]));
        assert_eq!(music_level(0.0), "0.0dB");
        assert_eq!(music_level(3.0), "0.0dB", "never above the music ceiling");
        assert_eq!(music_level(-6.0), "-6.0dB");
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
        assert_eq!(config.mixer_device, "hw:CARD=sndrpihifiberry");
        assert_eq!(
            config.amixer_args(100),
            [
                "-D",
                "hw:CARD=sndrpihifiberry",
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

        let sink = AudioSink::new()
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
                "amixer -D hw:CARD=sndrpihifiberry -- sset Digital -27.3dB",
                "amixer -D hw:CARD=sndrpihifiberry -- sset Digital 0%",
                // Back to the music level for the receivers (v1 restore_music_level/1).
                "amixer -D hw:CARD=sndrpihifiberry -- sset Digital 0.0dB",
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

    #[test]
    fn the_mixer_is_the_card_control_without_a_pcm_device() {
        assert_eq!(mixer_device("plughw:0"), "hw:0");
        assert_eq!(mixer_device("plughw:CARD=sndrpihifiberry,DEV=0"), "hw:CARD=sndrpihifiberry");
        assert_eq!(mixer_device("hw:CARD=Amp2,DEV=0"), "hw:CARD=Amp2");
        assert_eq!(mixer_device("default"), "default");
    }
}
