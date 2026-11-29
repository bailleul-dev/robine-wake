//! `RobineWake.Audio.RainDSP`: stateful, deterministic synthesis of rain
//! falling through a wet leafy canopy.
//!
//! A diffuse, band-limited bed with marked stochastic events. Every float
//! operation follows the Elixir code in the same order, so a seed renders
//! the same samples, bit for bit, as v1.

use std::f64::consts::PI;

pub const SAMPLE_RATE: u32 = 48_000;
const RATE: f64 = SAMPLE_RATE as f64;
const TWO_PI: f64 = 2.0 * PI;
const UINT32_MASK: u64 = 0xFFFF_FFFF;
const DRIP_PANS: [f64; 6] = [-0.82, -0.48, -0.17, 0.22, 0.53, 0.79];

/// The event families and the bed, each rendered on its own stereo pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Component {
    Bed,
    Leaf,
    Splash,
    Direct,
    Drip,
    Wood,
}

/// `RainDSP.components/0`, in its order.
pub const COMPONENTS: [Component; 6] = [
    Component::Bed,
    Component::Leaf,
    Component::Splash,
    Component::Direct,
    Component::Drip,
    Component::Wood,
];

// Layer selection is v1's calibration API (`render/3`), used by the tests.
#[allow(dead_code)]
impl Component {
    pub fn name(self) -> &'static str {
        match self {
            Component::Bed => "rain_bed",
            Component::Leaf => "rain_leaf",
            Component::Splash => "rain_splash",
            Component::Direct => "rain_direct",
            Component::Drip => "rain_drip",
            Component::Wood => "rain_wood",
        }
    }

    pub fn parse(name: &str) -> Option<Component> {
        COMPONENTS.into_iter().find(|component| component.name() == name)
    }
}

/// One stereo frame per component, in [`COMPONENTS`] order.
pub type Frame = [(f64, f64); 6];

#[derive(Clone, Copy, Debug)]
enum Family {
    Leaf,
    Splash,
    Direct,
    Drip,
    Wood,
}

/// The 15-tuple voice of the Elixir code.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Voice {
    amp1: f64,
    phase1: f64,
    step1: f64,
    decay1: f64,
    amp2: f64,
    phase2: f64,
    step2: f64,
    decay2: f64,
    modal_mix: f64,
    pan: f64,
    distance: f64,
    attack: f64,
    attack_decay: f64,
    noise_seed: u64,
    noise_memory: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub index: u64,
    random: u64,
    intensity: f64,
    wetness: f64,
    macro_noise: f64,
    bed_near_left: f64,
    bed_near_right: f64,
    bed_far_left: f64,
    bed_far_right: f64,
    // Voices in the order of the Elixir lists, head first.
    leaf: Vec<Voice>,
    splash: Vec<Voice>,
    direct: Vec<Voice>,
    drip: Vec<Voice>,
    wood: Vec<Voice>,
}

impl State {
    /// `initial_state(seed)`: 3.5 mm/h on a canopy 62 % wet.
    pub fn new(seed: u64) -> State {
        State::with(seed, 3.5, 0.62).expect("default rain environment")
    }

    /// `initial_state(seed, intensity: …, wetness: …)`.
    pub fn with(seed: u64, intensity: f64, wetness: f64) -> Result<State, &'static str> {
        if !(intensity > 0.0 && intensity <= 50.0) {
            return Err("rain intensity must be in ]0, 50] mm/h");
        }
        if !(0.0..=1.0).contains(&wetness) {
            return Err("canopy wetness must be between 0 and 1");
        }
        Ok(State {
            index: 0,
            random: nonzero_seed(seed),
            intensity,
            wetness,
            macro_noise: 0.0,
            bed_near_left: 0.0,
            bed_near_right: 0.0,
            bed_far_left: 0.0,
            bed_far_right: 0.0,
            leaf: Vec::new(),
            splash: Vec::new(),
            direct: Vec::new(),
            drip: Vec::new(),
            wood: Vec::new(),
        })
    }

    /// `frame/1`: one stereo frame per rain component.
    pub fn frame(&mut self) -> Frame {
        let (weather_noise, random) = white_noise(self.random);
        let (bed_noise_left, random) = white_noise(random);
        let (bed_noise_right, random) = white_noise(random);

        let macro_noise = self.macro_noise * 0.9996 + weather_noise * 0.0004;
        let seconds = self.index as f64 / RATE;

        let weather = clamp(
            0.84 + 0.16 * (TWO_PI * seconds / 17.3).sin()
                + 0.08 * (TWO_PI * seconds / 5.7).sin()
                + macro_noise * 2.2,
            0.42,
            1.35,
        );

        let target_wetness = clamp(0.42 + self.intensity / 13.0, 0.0, 1.0);
        let wetness_rate = if target_wetness > self.wetness { 0.000_001_7 } else { 0.000_000_25 };
        let wetness = self.wetness + (target_wetness - self.wetness) * wetness_rate;

        let common_bed_noise = (bed_noise_left + bed_noise_right) * 0.5;
        let bed_input_left = common_bed_noise * 0.82 + bed_noise_left * 0.18;
        let bed_input_right = common_bed_noise * 0.82 + bed_noise_right * 0.18;
        let bed_near_left = self.bed_near_left + 0.095 * (bed_input_left - self.bed_near_left);
        let bed_near_right = self.bed_near_right + 0.095 * (bed_input_right - self.bed_near_right);
        let bed_far_left = self.bed_far_left + 0.021 * (bed_input_left - self.bed_far_left);
        let bed_far_right = self.bed_far_right + 0.021 * (bed_input_right - self.bed_far_right);

        let bed_gain = 0.040 * (self.intensity / 3.5).sqrt() * weather;

        let bed_left = (bed_far_left * 1.05
            + (bed_near_left - bed_far_left) * 0.38
            + (bed_input_left - bed_near_left) * 0.002)
            * bed_gain;
        let bed_right = (bed_far_right * 1.05
            + (bed_near_right - bed_far_right) * 0.38
            + (bed_input_right - bed_near_right) * 0.002)
            * bed_gain;

        let (event_random, random) = uniform(random);
        let family = select_event(event_random, &event_rates(self.intensity, wetness, weather));

        self.random = random;
        if let Some(family) = family {
            self.start_voice(family);
        }

        let leaf = render_voices(&mut self.leaf);
        let splash = render_voices(&mut self.splash);
        let direct = render_voices(&mut self.direct);
        let drip = render_voices(&mut self.drip);
        let wood = render_voices(&mut self.wood);

        self.index += 1;
        self.wetness = wetness;
        self.macro_noise = macro_noise;
        self.bed_near_left = bed_near_left;
        self.bed_near_right = bed_near_right;
        self.bed_far_left = bed_far_left;
        self.bed_far_right = bed_far_right;

        [(bed_left, bed_right), leaf, splash, direct, drip, wood]
    }

    fn start_voice(&mut self, family: Family) {
        let (size_random, random) = uniform(self.random);
        let (tone_random, random) = uniform(random);
        let (pan_random, random) = uniform(random);
        let (distance_random, random) = uniform(random);

        let diameter = diameter(family, size_random);
        let energy = (diameter / 4.5).powf(1.35);
        let profile = voice_profile(family, tone_random, energy);
        let pan = event_pan(family, pan_random);
        let distance = 0.55 + distance_random * 0.45;
        let noise_seed = random;
        let (_unused, random) = uniform(random);
        let voice = make_voice(profile, pan, distance, tone_random, noise_seed);

        self.random = random;
        let voices = match family {
            Family::Leaf => &mut self.leaf,
            Family::Splash => &mut self.splash,
            Family::Direct => &mut self.direct,
            Family::Drip => &mut self.drip,
            Family::Wood => &mut self.wood,
        };
        voices.insert(0, voice);
    }
}

fn event_rates(intensity: f64, wetness: f64, weather: f64) -> [(Family, f64); 5] {
    let scale = (intensity / 3.5).sqrt() * weather;
    [
        (Family::Leaf, 13.5 * scale),
        (Family::Splash, 7.0 * scale * (0.72 + 0.28 * wetness)),
        (Family::Direct, 2.7 * scale),
        (Family::Drip, 0.85 * scale * wetness * wetness),
        (Family::Wood, 0.35 * scale * (0.65 + 0.35 * wetness)),
    ]
}

fn select_event(random: f64, rates: &[(Family, f64)]) -> Option<Family> {
    let scaled = random * RATE;
    let mut cumulative = 0.0;
    for (family, rate) in rates {
        let next = cumulative + rate;
        if scaled < next {
            return Some(*family);
        }
        cumulative = next;
    }
    None
}

fn diameter(family: Family, random: f64) -> f64 {
    match family {
        Family::Drip => 3.2 + 2.5 * random.sqrt(),
        Family::Wood => 1.8 + 2.7 * random,
        Family::Leaf => 0.65 + 2.5 * random.powf(1.8),
        Family::Splash => 0.25 + 1.15 * random,
        Family::Direct => 0.5 + 2.8 * random.powf(1.7),
    }
}

/// `{amplitude, frequency1, decay1, frequency2, decay2, modal_mix, attack_mix, attack_decay}`.
type Profile = (f64, f64, f64, f64, f64, f64, f64, f64);

fn voice_profile(family: Family, random: f64, energy: f64) -> Profile {
    match family {
        Family::Leaf => {
            let base = 1_650.0 + random * 1_450.0;
            (0.019 + 0.025 * energy, base, 0.9940, base * (1.72 + 0.22 * random), 0.9890, 0.10, 3.00, 0.955)
        }
        Family::Splash => {
            let base = 3_400.0 + random * 3_600.0;
            (0.010 + 0.018 * energy, base, 0.9850, base * 1.41, 0.9780, 0.02, 3.20, 0.975)
        }
        Family::Direct => {
            let base = 2_250.0 + random * 2_800.0;
            (0.013 + 0.027 * energy, base, 0.9890, base * 1.83, 0.9820, 0.06, 2.80, 0.940)
        }
        Family::Drip => {
            let base = 520.0 + random * 780.0;
            (0.024 + 0.035 * energy, base, 0.9955, base * (2.15 + 0.45 * random), 0.9915, 0.07, 2.00, 0.965)
        }
        Family::Wood => {
            let base = 310.0 + random * 620.0;
            (0.007 + 0.012 * energy, base, 0.9940, base * (2.0 + 0.35 * random), 0.9880, 0.20, 0.25, 0.900)
        }
    }
}

fn make_voice(profile: Profile, pan: f64, distance: f64, phase: f64, noise_seed: u64) -> Voice {
    let (amplitude, frequency1, decay1, frequency2, decay2, modal_mix, attack_mix, attack_decay) = profile;
    let phase1 = phase * TWO_PI;
    let phase2 = (phase1 * 1.618 + 0.71) % TWO_PI;
    Voice {
        amp1: amplitude,
        phase1,
        step1: TWO_PI * frequency1 / RATE,
        decay1,
        amp2: amplitude * 0.46,
        phase2,
        step2: TWO_PI * frequency2.min(18_000.0) / RATE,
        decay2,
        modal_mix,
        pan,
        distance,
        attack: amplitude * attack_mix,
        attack_decay,
        noise_seed,
        noise_memory: 0.0,
    }
}

/// Sums the voices and keeps the audible ones, reversing the list as the
/// Elixir reduce does (the summing order matters for the last bits).
fn render_voices(voices: &mut Vec<Voice>) -> (f64, f64) {
    let (mut left, mut right) = (0.0, 0.0);
    let mut active = Vec::with_capacity(voices.len());
    for voice in voices.iter() {
        let (sample, next) = render_voice(voice);
        let left_gain = ((1.0 - voice.pan) * 0.5).sqrt() * voice.distance;
        let right_gain = ((1.0 + voice.pan) * 0.5).sqrt() * voice.distance;
        if next.amp1.max(next.amp2).max(next.attack) > 0.000_035 {
            active.push(next);
        }
        left += sample * left_gain;
        right += sample * right_gain;
    }
    active.reverse();
    *voices = active;
    (left, right)
}

fn render_voice(voice: &Voice) -> (f64, Voice) {
    let (noise, next_noise_seed) = white_noise(voice.noise_seed);
    let modal = (voice.phase1.sin() * voice.amp1 + voice.phase2.sin() * voice.amp2) * voice.modal_mix;
    let coloured_noise = noise * 0.10 + voice.noise_memory * 0.90;
    let transient = coloured_noise * voice.attack;
    let sample = modal + transient;
    let next = Voice {
        amp1: voice.amp1 * voice.decay1,
        phase1: (voice.phase1 + voice.step1) % TWO_PI,
        amp2: voice.amp2 * voice.decay2,
        phase2: (voice.phase2 + voice.step2) % TWO_PI,
        attack: voice.attack * voice.attack_decay,
        noise_seed: next_noise_seed,
        noise_memory: coloured_noise,
        ..*voice
    };
    (sample, next)
}

fn event_pan(family: Family, random: f64) -> f64 {
    match family {
        Family::Drip => DRIP_PANS[((random * DRIP_PANS.len() as f64) as usize).min(DRIP_PANS.len() - 1)],
        Family::Wood => -0.75 + (random * 5.0).trunc() * 0.375,
        _ => -0.92 + random * 1.84,
    }
}

fn white_noise(seed: u64) -> (f64, u64) {
    let (uniform, next) = uniform(seed);
    (uniform * 2.0 - 1.0, next)
}

/// Xorshift32, as `uniform/1`: a float in [0, 1] and the next seed.
pub(crate) fn uniform(seed: u64) -> (f64, u64) {
    let x1 = seed ^ ((seed << 13) & UINT32_MASK);
    let x2 = x1 ^ (x1 >> 17);
    let next = (x2 ^ ((x2 << 5) & UINT32_MASK)) & UINT32_MASK;
    (next as f64 / UINT32_MASK as f64, nonzero_seed(next))
}

fn clamp(value: f64, minimum: f64, maximum: f64) -> f64 {
    value.max(minimum).min(maximum)
}

pub(crate) fn nonzero_seed(seed: u64) -> u64 {
    if seed == 0 {
        0xA341_316C
    } else {
        seed & UINT32_MASK
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn render(state: &mut State, count: usize) -> Vec<Frame> {
        (0..count).map(|_| state.frame()).collect()
    }

    #[test]
    fn renders_every_physical_rain_family_deterministically() {
        let mut state = State::with(0x5241_494E, 20.0, 1.0).unwrap();
        let first = render(&mut state, SAMPLE_RATE as usize * 2);
        let mut again = State::with(0x5241_494E, 20.0, 1.0).unwrap();
        assert_eq!(first, render(&mut again, SAMPLE_RATE as usize * 2));
        assert_eq!(state.index, SAMPLE_RATE as u64 * 2);

        for (position, component) in COMPONENTS.iter().enumerate() {
            if *component == Component::Wood {
                continue;
            }
            assert!(
                first.iter().any(|frame| frame[position] != (0.0, 0.0)),
                "{} is silent",
                component.name()
            );
        }

        let mut seen = [false; 6];
        let mut state = State::with(456_789, 50.0, 0.62).unwrap();
        for _ in 0..5 * 48_000 {
            for (position, (left, right)) in state.frame().iter().enumerate() {
                if *left != 0.0 || *right != 0.0 {
                    seen[position] = true;
                }
            }
        }
        assert_eq!(seen, [true; 6]);
    }

    #[test]
    fn matches_v1_bit_for_bit() {
        // `RainDSP.initial_state(0x5241_494E, intensity: 20.0, wetness: 1.0)`,
        // 96 000 frames, each component as little-endian f64 pairs, hashed by
        // the Elixir code.
        let mut state = State::with(0x5241_494E, 20.0, 1.0).unwrap();
        let mut hasher = Sha256::new();
        for _ in 0..96_000 {
            for (left, right) in state.frame() {
                hasher.update(left.to_le_bytes());
                hasher.update(right.to_le_bytes());
            }
        }
        assert_eq!(
            hex::encode(hasher.finalize()),
            "be5132a8a0b7b7dbcc90ec2cd52bfb0302bb392774b033d232b823ead10fe8d9"
        );
    }

    #[test]
    fn exposes_a_48_khz_reference_engine_and_validates_its_environment() {
        assert_eq!(SAMPLE_RATE, 48_000);
        assert!(State::with(1, 0.0, 0.62).is_err());
        assert!(State::with(1, 3.5, 1.1).is_err());
        assert_eq!(COMPONENTS.map(Component::name)[5], "rain_wood");
        assert_eq!(Component::parse("rain_leaf"), Some(Component::Leaf));
    }

    #[test]
    fn keeps_the_bed_diffuse_while_localized_impacts_vary_between_channels() {
        let frames = render(&mut State::new(123_456), SAMPLE_RATE as usize);
        assert!(frames.iter().any(|frame| (frame[1].0 - frame[1].1).abs() > 0.000_1));
        assert!(frames.iter().filter(|frame| frame[0].0 != 0.0 && frame[0].1 != 0.0).count() > 47_000);
    }
}
