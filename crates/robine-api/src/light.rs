//! Control of a light wired to the device (the ESP32's LED strip).
//!
//! `light.set` is low level: the Raspberry Pi, master of the audio, owns the
//! 4/6 breathing clock (30-003) and sends one per phase with a transition,
//! like `dynamics.duration` on Hue. The device only interpolates from the
//! color shown when the command arrives.
//!
//! `light.program` starts a program the device renders on its own, pixel by
//! pixel: a dawn, a sunset or a breathing session at a given cadence.

use alloc::string::String;

use serde_json::{json, Map, Value};

use crate::breathing::{Breathing, Cadence};
use crate::dawn::Dawn;
use crate::reading::{Reading, DEFAULT_SUNSET_MS};
use crate::device::{Error, Result};
use crate::sunset::Sunset;
use crate::{Context, Device};

/// Longest transition accepted, in milliseconds.
pub const MAX_TRANSITION_MS: u64 = 60_000;
/// Longest program accepted, in milliseconds: four hours, for a long
/// reading.
pub const MAX_PROGRAM_MS: u64 = 14_400_000;
/// Ceiling of a program's light, in percent: 60 pixels near 2 A on a small
/// 5 V supply.
pub const PROGRAM_MAX_BRIGHTNESS: f32 = 60.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const OFF: Rgb = Rgb { r: 0, g: 0, b: 0 };
}

/// Interpolation curve of a transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Easing {
    Linear,
    /// Same curve as the breathing audio gain of the Pi.
    Smoothstep,
}

impl Easing {
    fn apply(self, progress: f32) -> f32 {
        let x = progress.clamp(0.0, 1.0);
        match self {
            Easing::Linear => x,
            Easing::Smoothstep => x * x * (3.0 - 2.0 * x),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Easing::Linear => "linear",
            Easing::Smoothstep => "smoothstep",
        }
    }
}

/// A color and an intensity in percent: what the light aims at.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LightLevel {
    pub color: Rgb,
    pub brightness: f32,
}

impl LightLevel {
    /// Channel values to send to the LED: the color dimmed by the intensity.
    pub fn output(self) -> Rgb {
        let scale = |value: u8| (f32::from(value) * self.brightness.clamp(0.0, 100.0) / 100.0 + 0.5) as u8;
        Rgb {
            r: scale(self.color.r),
            g: scale(self.color.g),
            b: scale(self.color.b),
        }
    }
}

/// Transition in progress, or finished and held.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LightFade {
    pub from: LightLevel,
    pub to: LightLevel,
    /// Monotonic start of the transition.
    pub started_ms: u64,
    pub duration_ms: u64,
    pub easing: Easing,
}

impl LightFade {
    pub fn level_at(&self, monotonic_ms: u64) -> LightLevel {
        let elapsed = monotonic_ms.saturating_sub(self.started_ms);
        if elapsed >= self.duration_ms {
            return self.to;
        }
        let t = self.easing.apply(elapsed as f32 / self.duration_ms as f32);
        let mix = |from: u8, to: u8| (f32::from(from) + (f32::from(to) - f32::from(from)) * t + 0.5) as u8;
        LightLevel {
            color: Rgb {
                r: mix(self.from.color.r, self.to.color.r),
                g: mix(self.from.color.g, self.to.color.g),
                b: mix(self.from.color.b, self.to.color.b),
            },
            brightness: self.from.brightness + (self.to.brightness - self.from.brightness) * t,
        }
    }
}

/// What the light shows: a `light.set` transition or a program.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LightScene {
    Fade(LightFade),
    Dawn(Dawn),
    Sunset(Sunset),
    Breathing(Breathing),
    Reading(Reading),
}

impl LightScene {
    /// Colour of pixel `index` on a strip of `count` pixels; a transition
    /// shows the same colour on every pixel.
    pub fn pixel_at(&self, monotonic_ms: u64, index: usize, count: usize) -> Rgb {
        match self {
            LightScene::Fade(fade) => fade.level_at(monotonic_ms).output(),
            LightScene::Dawn(dawn) => dawn.pixel_at(monotonic_ms, index, count),
            LightScene::Sunset(sunset) => sunset.pixel_at(monotonic_ms, index, count),
            LightScene::Breathing(breathing) => breathing.pixel_at(monotonic_ms, index, count),
            LightScene::Reading(reading) => reading.pixel_at(monotonic_ms, index, count),
        }
    }

    /// Brightness of the scene as a share of its peak, from 0 (dark) to 1,
    /// for a light without colour nor pixels: a dimmer. The ceiling is the
    /// host's, `max_brightness` plays no part.
    pub fn brightness_at(&self, monotonic_ms: u64) -> f32 {
        match self {
            LightScene::Fade(fade) => (fade.level_at(monotonic_ms).brightness / 100.0).clamp(0.0, 1.0),
            LightScene::Dawn(dawn) => dawn.brightness_at(monotonic_ms),
            LightScene::Sunset(sunset) => sunset.brightness_at(monotonic_ms),
            LightScene::Breathing(breathing) => breathing.brightness_at(monotonic_ms),
            LightScene::Reading(reading) => reading.brightness_at(monotonic_ms),
        }
    }

    /// How far a program is, and how long it lasts; `None` for a
    /// transition. A breathing session lasts its whole breaths.
    pub fn progress(&self, monotonic_ms: u64) -> Option<(u64, u64)> {
        let (started_ms, duration_ms) = match self {
            LightScene::Fade(_) => return None,
            LightScene::Dawn(dawn) => (dawn.started_ms, dawn.duration_ms),
            LightScene::Sunset(sunset) => (sunset.started_ms, sunset.duration_ms),
            LightScene::Breathing(breathing) => (breathing.started_ms, breathing.session_ms()),
            LightScene::Reading(reading) => (reading.started_ms, reading.total_ms()),
        };
        Some((monotonic_ms.saturating_sub(started_ms), duration_ms))
    }

    /// Name of the program, as `light.program` takes it; `None` for a
    /// transition.
    pub fn program(&self) -> Option<&'static str> {
        match self {
            LightScene::Fade(_) => None,
            LightScene::Dawn(_) => Some("dawn"),
            LightScene::Sunset(_) => Some("sunset"),
            LightScene::Breathing(_) => Some("breathing"),
            LightScene::Reading(_) => Some("reading"),
        }
    }
}

impl Device {
    /// What the light shows; `None` until the first `light.set` or
    /// `light.program`, and after `light.program` `off`.
    pub fn light(&self) -> Option<LightScene> {
        self.light
    }

    /// `light.program`: `{"program":"dawn"|"sunset","duration_ms":…}`,
    /// `{"program":"breathing","cadence":"0-4-0-6","duration_ms":…}`,
    /// `{"program":"reading","duration_ms":…,"sunset_ms":…}` (the sunset
    /// after the reading time, 30 minutes when absent, none at 0) or
    /// `{"program":"off"}`.
    /// The program starts now and runs until the next light command.
    pub(crate) fn start_light_program(&mut self, body: &Map<String, Value>, ctx: &Context) -> Result<Value> {
        self.light = parse_program(body, ctx.monotonic_ms).map_err(Error::Code)?;
        Ok(self.light_status(ctx))
    }

    /// `light.set`: `{"color":{"r","g","b"},"brightness":0-100,
    /// "transition_ms":0-60000,"easing":"linear"|"smoothstep"}`. Only
    /// `brightness` is required; the color defaults to the current one.
    pub(crate) fn set_light(&mut self, body: &Map<String, Value>, ctx: &Context) -> Result<Value> {
        let current = self.current_light(ctx);
        let brightness = body
            .get("brightness")
            .and_then(Value::as_f64)
            .filter(|brightness| (0.0..=100.0).contains(brightness))
            .ok_or(Error::Code("invalid_brightness"))? as f32;
        let color = match body.get("color") {
            None | Some(Value::Null) => current.color,
            Some(color) => parse_color(color).ok_or(Error::Code("invalid_color"))?,
        };
        let duration_ms = match body.get("transition_ms") {
            None | Some(Value::Null) => 0,
            Some(value) => value
                .as_u64()
                .filter(|ms| *ms <= MAX_TRANSITION_MS)
                .ok_or(Error::Code("invalid_transition"))?,
        };
        let easing = match body.get("easing").filter(|easing| !easing.is_null()).map(Value::as_str) {
            None | Some(Some("linear")) => Easing::Linear,
            Some(Some("smoothstep")) => Easing::Smoothstep,
            Some(_) => return Err(Error::Code("invalid_easing")),
        };

        self.light = Some(LightScene::Fade(LightFade {
            from: current,
            to: LightLevel { color, brightness },
            started_ms: ctx.monotonic_ms,
            duration_ms,
            easing,
        }));
        Ok(self.light_status(ctx))
    }

    /// `light.get`.
    pub(crate) fn light_status(&self, ctx: &Context) -> Value {
        let current = self.current_light(ctx);
        let fade = self.fade();
        let target = fade.map_or(current, |fade| fade.to);
        let (remaining_ms, easing) = fade.map_or((0, Easing::Linear), |fade| {
            let end = fade.started_ms + fade.duration_ms;
            (end.saturating_sub(ctx.monotonic_ms), fade.easing)
        });
        let progress = self.light.and_then(|scene| scene.progress(ctx.monotonic_ms));
        let cadence = match self.light {
            Some(LightScene::Breathing(breathing)) => Some(breathing.cadence.text()),
            _ => None,
        };
        json!({
            "name": self.platform.light,
            "program": self.light.and_then(|scene| scene.program()),
            "color": color_json(current.color),
            "brightness": current.brightness,
            "target": { "color": color_json(target.color), "brightness": target.brightness },
            "transition_remaining_ms": remaining_ms,
            "easing": easing.as_str(),
            "monotonic_ms": ctx.monotonic_ms,
            "elapsed_ms": progress.map(|(elapsed, _)| elapsed),
            "duration_ms": progress.map(|(_, duration)| duration),
            "cadence": cadence,
            "pixels": self.pixels_hex(ctx.monotonic_ms),
        })
    }

    /// What each pixel shows now, `rrggbb` after `rrggbb`, as the strip
    /// renders it.
    fn pixels_hex(&self, monotonic_ms: u64) -> String {
        let count = self.platform.light_pixels;
        let mut hex = String::with_capacity(count * 6);
        for index in 0..count {
            let color = self.light.map_or(Rgb::OFF, |scene| scene.pixel_at(monotonic_ms, index, count));
            for byte in [color.r, color.g, color.b] {
                hex.push(char::from(HEX[usize::from(byte >> 4)]));
                hex.push(char::from(HEX[usize::from(byte & 0x0f)]));
            }
        }
        hex
    }

    fn fade(&self) -> Option<LightFade> {
        match self.light {
            Some(LightScene::Fade(fade)) => Some(fade),
            _ => None,
        }
    }

    /// Level a transition starts from: a program counts as dark.
    fn current_light(&self, ctx: &Context) -> LightLevel {
        self.fade().map_or_else(LightLevel::default, |fade| fade.level_at(ctx.monotonic_ms))
    }
}

/// Reads a `light.program` body into the program it starts at `started_ms`,
/// `None` for `off`. The error is the code the command answers with:
/// `invalid_program`, `invalid_duration` or `invalid_cadence`.
///
/// A host that drives another light than the strip (a dimmer, through
/// [`LightScene::brightness_at`]) accepts and refuses the same bodies.
pub fn parse_program(
    body: &Map<String, Value>,
    started_ms: u64,
) -> core::result::Result<Option<LightScene>, &'static str> {
    let duration_ms = || {
        body.get("duration_ms")
            .and_then(Value::as_u64)
            .filter(|ms| (1..=MAX_PROGRAM_MS).contains(ms))
            .ok_or("invalid_duration")
    };
    Ok(match body.get("program").and_then(Value::as_str) {
        Some("dawn") => Some(LightScene::Dawn(Dawn {
            started_ms,
            duration_ms: duration_ms()?,
            max_brightness: PROGRAM_MAX_BRIGHTNESS,
        })),
        Some("sunset") => Some(LightScene::Sunset(Sunset {
            started_ms,
            duration_ms: duration_ms()?,
            max_brightness: PROGRAM_MAX_BRIGHTNESS,
        })),
        Some("breathing") => {
            let cadence =
                body.get("cadence").and_then(Value::as_str).and_then(Cadence::parse).ok_or("invalid_cadence")?;
            Some(LightScene::Breathing(Breathing {
                started_ms,
                duration_ms: duration_ms()?,
                cadence,
            }))
        }
        Some("reading") => Some(LightScene::Reading(Reading {
            started_ms,
            duration_ms: duration_ms()?,
            sunset_ms: match body.get("sunset_ms") {
                None | Some(Value::Null) => DEFAULT_SUNSET_MS,
                Some(value) => value.as_u64().filter(|ms| *ms <= MAX_PROGRAM_MS).ok_or("invalid_duration")?,
            },
            max_brightness: PROGRAM_MAX_BRIGHTNESS,
        })),
        Some("off") => None,
        _ => return Err("invalid_program"),
    })
}

fn parse_color(value: &Value) -> Option<Rgb> {
    let channel = |key: &str| value.get(key)?.as_u64().filter(|v| *v <= 255).map(|v| v as u8);
    Some(Rgb {
        r: channel("r")?,
        g: channel("g")?,
        b: channel("b")?,
    })
}

const HEX: &[u8; 16] = b"0123456789abcdef";

fn color_json(color: Rgb) -> Value {
    json!({ "r": color.r, "g": color.g, "b": color.b })
}
