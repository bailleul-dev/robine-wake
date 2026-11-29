//! `RobineWake.Audio.MeditationDSP`: the procedural stereo soundscape of the
//! breathing session, played when the recorded storm is missing.
//!
//! Signed 16-bit little-endian stereo at 48 kHz, the same samples as v1 for
//! the same seed. [`player`] streams it to `aplay --file-type raw`, as the
//! v1 ALSA driver's `meditation_player/2`.

use std::f64::consts::PI;
use std::path::PathBuf;

use crate::rain_dsp::{self, nonzero_seed, Component, COMPONENTS};

pub const SAMPLE_RATE: u32 = rain_dsp::SAMPLE_RATE;
const RATE: f64 = SAMPLE_RATE as f64;
const TWO_PI: f64 = 2.0 * PI;
const PCM_SCALE: f64 = 28_000.0;
const UINT32_MASK: u64 = 0xFFFF_FFFF;
/// `initial_state/0`.
pub const DEFAULT_SEED: u64 = 0x4D45_4449;
/// Frames rendered per write to the player, as v1.
const CHUNK_FRAMES: usize = 1_024;

/// A soundscape layer: the wind, the open D/A pad, the whole rain or one of
/// its components.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    Air,
    Pad,
    Rain,
    Component(Component),
}

// Layer selection is v1's calibration API (`render/3`), used by the tests.
#[allow(dead_code)]
impl Layer {
    /// `@layers`: `air`, `pad`, `rain` and the rain components.
    pub fn parse(name: &str) -> Option<Layer> {
        match name {
            "air" => Some(Layer::Air),
            "pad" => Some(Layer::Pad),
            "rain" => Some(Layer::Rain),
            other => Component::parse(other).map(Layer::Component),
        }
    }
}

/// `@production_layers`.
pub const PRODUCTION_LAYERS: [Layer; 2] = [Layer::Pad, Layer::Rain];

type Pink = [f64; 7];

#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub index: u64,
    random_left: u64,
    random_right: u64,
    pink_left: Pink,
    pink_right: Pink,
    wind_left: f64,
    wind_right: f64,
    rain: rain_dsp::State,
}

impl State {
    /// `initial_state(seed)`.
    pub fn new(seed: u64) -> State {
        let left = nonzero_seed(seed);
        let right = nonzero_seed(left ^ 0x9E37_79B9);
        State {
            index: 0,
            random_left: left,
            random_right: right,
            pink_left: [0.0; 7],
            pink_right: [0.0; 7],
            wind_left: 0.0,
            wind_right: 0.0,
            rain: rain_dsp::State::new(left ^ 0x5241_494E),
        }
    }

    /// `render/2`: the production mix.
    pub fn render(&mut self, frames: usize) -> Vec<u8> {
        self.render_with(frames, &PRODUCTION_LAYERS)
    }

    #[allow(dead_code)]
    /// `render/3` with layer names; an empty or unknown selection is refused
    /// (`ArgumentError` in v1).
    pub fn render_layers(&mut self, frames: usize, names: &[&str]) -> Result<Vec<u8>, String> {
        let layers: Option<Vec<Layer>> = names.iter().map(|name| Layer::parse(name)).collect();
        match layers {
            Some(layers) if !layers.is_empty() => Ok(self.render_with(frames, &layers)),
            _ => Err("layers must contain one or more of: air, pad, rain, rain_bed, rain_leaf, rain_splash, \
                      rain_direct, rain_drip, rain_wood"
                .into()),
        }
    }

    fn render_with(&mut self, frames: usize, layers: &[Layer]) -> Vec<u8> {
        let has = |layer: Layer| layers.contains(&layer);
        let air = has(Layer::Air);
        let pad = has(Layer::Pad);
        let mut rain = [false; 6];
        for (position, component) in COMPONENTS.iter().enumerate() {
            rain[position] = has(Layer::Rain) || has(Layer::Component(*component));
        }
        let mut pcm = Vec::with_capacity(frames * 4);
        for _ in 0..frames {
            let (left, right) = self.frame(air, pad, &rain);
            pcm.extend_from_slice(&left.to_le_bytes());
            pcm.extend_from_slice(&right.to_le_bytes());
        }
        pcm
    }

    fn frame(&mut self, air: bool, pad: bool, rain: &[bool; 6]) -> (i16, i16) {
        let (white_left, random_left) = white_noise(self.random_left);
        let (white_right, random_right) = white_noise(self.random_right);
        let pink_left = pink_noise(white_left, &mut self.pink_left);
        let pink_right = pink_noise(white_right, &mut self.pink_right);

        let wind_left = self.wind_left * 0.986 + pink_left * 0.014;
        let wind_right = self.wind_right * 0.983 + pink_right * 0.017;
        let seconds = self.index as f64 / RATE;

        let cycle_position = seconds % 10.0;
        let breathing_progress = if cycle_position < 4.0 {
            cycle_position / 4.0
        } else {
            1.0 - (cycle_position - 4.0) / 6.0
        };
        let breathing_curve = breathing_progress * breathing_progress * (3.0 - 2.0 * breathing_progress);

        let wind_tide = 0.72 + 0.20 * (TWO_PI * seconds / 31.0).sin();
        let stereo_tide = 0.06 * (TWO_PI * seconds / 47.0).sin();
        let air_breath = 0.44 + 0.56 * breathing_curve;
        let air_left = (pink_left * 0.30 + wind_left * 0.70) * (wind_tide + stereo_tide) * air_breath;
        let air_right = (pink_right * 0.30 + wind_right * 0.70) * (wind_tide - stereo_tide) * air_breath;

        let rain_breath = 0.82 + 0.18 * breathing_curve;
        let components = self.rain.frame();
        let (mut rain_left, mut rain_right) = (0.0, 0.0);
        for (position, (left, right)) in components.iter().enumerate() {
            if rain[position] {
                rain_left += left;
                rain_right += right;
            }
        }

        let pad_tide = 0.72 + 0.18 * (TWO_PI * seconds / 73.0).sin();
        let d3 = (TWO_PI * 146.832 * seconds).sin();
        let a3 = (TWO_PI * 220.000 * seconds + 0.31).sin();
        let d4 = (TWO_PI * 293.665 * seconds + 1.07).sin();
        let slow_halo = (TWO_PI * 440.000 * seconds + 0.4).sin() * (0.5 + 0.5 * (TWO_PI * seconds / 59.0).sin());
        let pad_left = pad_tide * (d3 * 0.16 + a3 * 0.085 + d4 * 0.035) + slow_halo * 0.018;
        let pad_right = pad_tide * (d3 * 0.145 + a3 * 0.10 - d4 * 0.03) - slow_halo * 0.018;

        let layer = |enabled: bool, value: f64| if enabled { value } else { 0.0 };
        let left = to_pcm(layer(air, air_left * 0.78) + layer(pad, pad_left) + rain_left * rain_breath * 7.0);
        let right = to_pcm(layer(air, air_right * 0.78) + layer(pad, pad_right) + rain_right * rain_breath * 7.0);

        self.index += 1;
        self.random_left = random_left;
        self.random_right = random_right;
        self.wind_left = wind_left;
        self.wind_right = wind_right;
        (left, right)
    }
}

impl Default for State {
    fn default() -> Self {
        State::new(DEFAULT_SEED)
    }
}

fn pink_noise(white: f64, state: &mut Pink) -> f64 {
    let [old0, old1, old2, old3, old4, old5, old6] = *state;
    let b0 = 0.99886 * old0 + white * 0.0555179;
    let b1 = 0.99332 * old1 + white * 0.0750759;
    let b2 = 0.96900 * old2 + white * 0.1538520;
    let b3 = 0.86650 * old3 + white * 0.3104856;
    let b4 = 0.55000 * old4 + white * 0.5329522;
    let b5 = -0.7616 * old5 - white * 0.0168980;
    let pink = (b0 + b1 + b2 + b3 + b4 + b5 + old6 + white * 0.5362) * 0.11;
    let b6 = white * 0.115926;
    *state = [b0, b1, b2, b3, b4, b5, b6];
    pink
}

fn white_noise(seed: u64) -> (f64, u64) {
    let x1 = seed ^ ((seed << 13) & UINT32_MASK);
    let x2 = x1 ^ (x1 >> 17);
    let next = (x2 ^ ((x2 << 5) & UINT32_MASK)) & UINT32_MASK;
    (next as f64 / UINT32_MASK as f64 * 2.0 - 1.0, nonzero_seed(next))
}

fn to_pcm(value: f64) -> i16 {
    (value * PCM_SCALE).round().clamp(-32_768.0, 32_767.0) as i16
}

/// `meditation_args/1`.
pub fn aplay_args(device: &str) -> Vec<String> {
    [
        "--quiet",
        "--device",
        device,
        "--format",
        "S16_LE",
        "--channels",
        "2",
        "--rate",
        &SAMPLE_RATE.to_string(),
        "--file-type",
        "raw",
    ]
    .iter()
    .map(|arg| arg.to_string())
    .collect()
}

/// `meditation_player/2`: renders the soundscape into `aplay`'s stdin
/// until told to stop or until the player exits (it is not restarted, as
/// in v1). The pipe paces the rendering at the sound card's rate.
pub async fn player(executable: PathBuf, args: Vec<String>, seed: u64, mut stopped: tokio::sync::watch::Receiver<bool>) {
    use tokio::io::AsyncWriteExt;

    if *stopped.borrow() {
        return;
    }
    let spawned = tokio::process::Command::new(&executable)
        .args(&args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            eprintln!("audio: cannot start {}: {error}", executable.display());
            return;
        }
    };
    let Some(mut stdin) = child.stdin.take() else { return };
    let mut state = State::new(seed);
    loop {
        let pcm = state.render(CHUNK_FRAMES);
        tokio::select! {
            written = stdin.write_all(&pcm) => if written.is_err() { break },
            _ = stopped.changed() => {
                let _ = child.kill().await;
                return;
            }
        }
    }
    let _ = child.kill().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn frames(pcm: &[u8]) -> Vec<(i16, i16)> {
        pcm.chunks_exact(4)
            .map(|frame| {
                (
                    i16::from_le_bytes([frame[0], frame[1]]),
                    i16::from_le_bytes([frame[2], frame[3]]),
                )
            })
            .collect()
    }

    fn sha256(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    #[test]
    fn renders_bounded_evolving_stereo_pcm_deterministically() {
        let mut state = State::new(12_345);
        let first = state.render(2_048);
        let second = state.render(2_048);
        let repeat = State::new(12_345).render(2_048);

        assert_eq!(first.len(), 2_048 * 2 * 2);
        assert_eq!(first, repeat);
        assert_ne!(first, second);

        let frames = frames(&first);
        assert!(frames.iter().any(|(left, right)| *left != 0 || *right != 0));
        assert!(frames.iter().any(|(left, right)| left != right));
    }

    #[test]
    fn isolates_each_soundscape_layer_without_changing_the_production_mix() {
        let state = State::new(12_345);
        let production = state.clone().render(2_048);
        let full = state.clone().render_layers(2_048, &["pad", "rain"]).unwrap();
        let rain = state.clone().render_layers(2_048, &["rain"]).unwrap();
        let air = state.clone().render_layers(2_048, &["air"]).unwrap();
        let pad = state.clone().render_layers(2_048, &["pad"]).unwrap();
        let leaf = state.clone().render_layers(48_000, &["rain_leaf"]).unwrap();

        assert_eq!(production, full);
        assert_ne!(rain, production);
        assert_ne!(rain, air);
        assert_ne!(rain, pad);
        assert!(rain.iter().any(|byte| *byte != 0));
        assert!(leaf.iter().any(|byte| *byte != 0));
    }

    #[test]
    fn rejects_an_empty_or_unknown_layer_selection() {
        let mut state = State::new(12_345);
        assert!(state.render_layers(100, &[]).is_err());
        assert!(state.render_layers(100, &["ocean"]).is_err());
    }

    /// Hashes of the PCM the Elixir code renders (`MeditationDSP.render/2,3`
    /// on OTP, digests computed with `:crypto.hash(:sha256, pcm)`).
    #[test]
    fn matches_v1_sample_for_sample() {
        let mut state = State::new(12_345);
        let first = state.render(48_000);
        assert_eq!(frames(&first)[1_000], (462, -1_538));
        assert_eq!(sha256(&first), "ae591adbc6ae22b530edb5e9a696f848dade1c47e00b9c558c4a1147bfa24e1c");
        assert_eq!(
            sha256(&state.render(48_000)),
            "c405b6b3f71c38a210a595f3682b75f4e542a862e044b24842009653846b84db"
        );
        assert_eq!(
            sha256(&State::default().render(48_000)),
            "658057600f4bdf7ece00c0c1d95c1071995bb7260aeac36153a880258e88a4ab"
        );

        let cases: [(&[&str], &str); 5] = [
            (&["air"], "2e4ab67e90ed02248e812a54eb6633cd331157fbca8a51463b10416e1a345a44"),
            (&["pad"], "f81c40d7651c5da03c5a165f93909f7b392657e14a0f67a8ce39f214cdcee682"),
            (&["rain"], "b4fcf2386d70052a22ee04053a3f4677de31709935d0e5f28dcf89df94c93917"),
            (&["rain_leaf"], "e73501ca9311634e00b3c6fb307801150b33fc22fad3256c093fceee5d3e6af9"),
            (&["air", "pad", "rain"], "f1490e640feb31dddf4f63f7440710a51e92d4e6be3104edda5baa8434c51aa5"),
        ];
        for (layers, digest) in cases {
            let pcm = State::new(12_345).render_layers(48_000, layers).unwrap();
            assert_eq!(sha256(&pcm), digest, "{layers:?}");
        }
    }

    #[test]
    fn streams_to_the_player_until_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("pcm");
        let script = dir.path().join("aplay");
        std::fs::write(&script, format!("#!/bin/sh\nexec cat > {}\n", out.display())).unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let (stop, stopped) = tokio::sync::watch::channel(false);
            let task = tokio::spawn(player(script.clone(), aplay_args("default"), 12_345, stopped));
            for _ in 0..200 {
                if std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0) >= 8_192 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            stop.send(true).unwrap();
            task.await.unwrap();
        });
        let written = std::fs::read(&out).unwrap();
        assert!(written.len() >= 8_192);
        assert_eq!(written[..4_096], State::new(12_345).render(1_024)[..]);
    }
}
