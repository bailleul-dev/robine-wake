//! A light program played on a dimmer (ACC-005): the brightness curves of
//! `robine-api`, under the ceiling of the program, turned into a few Level
//! Control commands.
//!
//! The strip renders 50 frames a second; a mains dimmer is told where to be
//! and how long to take. A dawn or a sunset is cut into segments of 15 s to
//! 2 min, each one command with its transition; a breath is two commands, the
//! inhale and the exhale.
//!
//! Every command is an absolute target computed from the clock, so a lost one
//! is made up for by the next, and nothing is replayed late. The only move
//! used is `MoveToLevelWithOnOff`: it turns the lamp on from dark, and off
//! when it reaches the bottom.
//!
//! [`Runner`] is a state machine without a clock nor a link of its own: its
//! owner calls [`Runner::next`] when the time it asked for has come.

use robine_api::LightScene;

use crate::dimmer_settings::{BreathingStyle, Config};

/// What the dimmer is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LevelCommand {
    /// `MoveToLevelWithOnOff`: `level` reached in `transition_ds` tenths of a
    /// second.
    Move { level: u8, transition_ds: u16 },
    /// `Off`.
    Off,
}

/// The levels the lamp is driven between, and what a percentage means on it:
/// the dimmer's `MinLevel` and `MaxLevel`, under the calibration of the lamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub floor: u8,
    pub max: u8,
    /// Level the lamp needs to light up from dark.
    pub start: Option<u8>,
    /// Levels at 25, 50 and 75 %; `None`: in proportion.
    pub curve: Option<[u8; 3]>,
}

impl Range {
    /// What Level Control allows when the dimmer says nothing.
    pub const FULL: Range = Range { floor: 1, max: 254, start: None, curve: None };

    /// The range of a dimmer, `min_level` of the settings first. Whatever
    /// the device and the file say, a lit level fits above the floor, and the
    /// curve stays within it.
    pub fn of(device_min: Option<u8>, device_max: Option<u8>, config: &Config) -> Range {
        let max = device_max.unwrap_or(Self::FULL.max).clamp(2, Self::FULL.max);
        let floor = config.min_level.or(device_min).unwrap_or(Self::FULL.floor).clamp(1, max - 1);
        let within = |level: u8| level.clamp(floor + 1, max);
        Range { floor, max, start: config.start_level.map(within), curve: config.curve.map(|curve| curve.map(within)) }
    }

    /// The dimmest lit level: reaching the floor itself leaves the lamp dark.
    pub fn lowest(self) -> u8 {
        self.floor + 1
    }

    /// The level of a position from the dimmest light (0) to the brightest
    /// (1): straight lines between the measured points.
    fn at(self, position: f32) -> u8 {
        let position = position.clamp(0.0, 1.0);
        let (from, to, along) = match self.curve {
            None => (self.lowest(), self.max, position),
            Some([quarter, half, three_quarters]) => {
                let points = [self.lowest(), quarter, half, three_quarters, self.max];
                let segment = ((position * 4.0) as usize).min(3);
                (points[segment], points[segment + 1], position * 4.0 - segment as f32)
            }
        };
        from + (f32::from(to.saturating_sub(from)) * along + 0.5) as u8
    }

    /// The level of a ceiling of `cap_percent`: no command goes above it.
    pub fn ceiling(self, cap_percent: u8) -> u8 {
        self.at(f32::from(cap_percent.clamp(1, 100)) / 100.0)
    }

    /// The level of `share` (0 to 1) of the ceiling; a lit level even for a
    /// faint share, dark is asked for apart.
    pub fn level(self, share: f32, cap_percent: u8) -> u8 {
        let cap = f32::from(cap_percent.clamp(1, 100)) / 100.0;
        self.at(share.clamp(0.0, 1.0) * cap).min(self.ceiling(cap_percent))
    }

    /// The percentage whose level is the closest to `level`, 0 for off.
    pub fn percent(self, level: u8) -> u8 {
        if level == 0 {
            return 0;
        }
        (1..=100).min_by_key(|percent| self.ceiling(*percent).abs_diff(level)).unwrap_or(100)
    }

    /// What the lamp turns on at from dark for `percent`: never below what it
    /// needs to light up.
    pub fn switch_level(self, percent: u8) -> u8 {
        self.level(1.0, percent).max(self.start.unwrap_or(0))
    }
}

/// First move of a program, from wherever the lamp is.
const JUMP_MS: u64 = 1_000;
/// Shortest and longest segment of a curve.
const MIN_SEGMENT_MS: u64 = 15_000;
const MAX_SEGMENT_MS: u64 = 120_000;
/// How long to wait before looking at the link again while it is down.
const RETRY_MS: u64 = 1_000;
/// A held light (the dawn once risen) is told again this often: the lamp
/// may have been switched at the wall.
const HOLD_MS: u64 = 60_000;
/// A steady breathing light comes up this fast.
const STEADY_IN_MS: u64 = 3_000;

struct Playing {
    scene: LightScene,
    /// Level of the last command, `None` when the next one must be sent
    /// whatever it is: at the start, and after the link came back.
    last: Option<u8>,
    /// The first move was sent.
    started: bool,
    /// Nothing to do before this time.
    next_at: u64,
}

/// The program in progress on the dimmer, if any.
#[derive(Default)]
pub struct Runner {
    playing: Option<Playing>,
    /// `Off` is owed to the dimmer: a program ended dark, or was replaced by
    /// `off`.
    off_owed: bool,
}

/// Tenths of a second of a transition, as Level Control takes them.
fn tenths(ms: u64) -> u16 {
    ms.div_ceil(100).min(65_534) as u16
}

fn cap_of(scene: &LightScene, config: &Config) -> u8 {
    match scene {
        LightScene::Dawn(_) => config.dawn_percent,
        LightScene::Breathing(_) => config.breathing_percent,
        LightScene::Sunset(_) | LightScene::Reading(_) | LightScene::Fade(_) => config.sunset_percent,
    }
}

/// Start and length of a scene.
fn span(scene: &LightScene) -> (u64, u64) {
    match scene {
        LightScene::Fade(fade) => (fade.started_ms, fade.duration_ms),
        LightScene::Dawn(dawn) => (dawn.started_ms, dawn.duration_ms),
        LightScene::Sunset(sunset) => (sunset.started_ms, sunset.duration_ms),
        LightScene::Breathing(breathing) => (breathing.started_ms, breathing.session_ms()),
        LightScene::Reading(reading) => (reading.started_ms, reading.total_ms()),
    }
}

impl Runner {
    /// Replaces whatever plays: `None` turns the light off.
    pub fn start(&mut self, scene: Option<LightScene>) {
        self.off_owed = scene.is_none();
        self.playing = scene.map(|scene| Playing { scene, last: None, started: false, next_at: 0 });
    }

    /// The dimmer was moved behind the program's back (a test of a level):
    /// it is told again where it should be, or to turn off.
    pub fn resync(&mut self) {
        match &mut self.playing {
            Some(playing) => {
                playing.last = None;
                playing.started = false;
            }
            None => self.off_owed = true,
        }
    }

    /// No program, and no `Off` owed.
    pub fn idle(&self) -> bool {
        self.playing.is_none() && !self.off_owed
    }

    /// The program in progress, held ones included.
    pub fn scene(&self) -> Option<&LightScene> {
        self.playing.as_ref().map(|playing| &playing.scene)
    }

    /// Whether the dimmer still has something to be told soon: a program
    /// that moves, or an `Off` not sent yet. A dawn held at its top is not.
    pub fn busy(&self, now_ms: u64) -> bool {
        self.off_owed
            || self.playing.as_ref().is_some_and(|playing| {
                let (started, length) = span(&playing.scene);
                now_ms < started + length || !playing.started
            })
    }

    /// The command to send now, if any, and when to call again (`None`: not
    /// before something changes). While the link is down nothing is sent and
    /// nothing is forgotten: the program keeps its clock.
    pub fn next(
        &mut self,
        now_ms: u64,
        link_up: bool,
        range: Range,
        config: &Config,
    ) -> (Option<LevelCommand>, Option<u64>) {
        if !link_up {
            if let Some(playing) = &mut self.playing {
                playing.last = None;
                playing.started = false;
            }
            let waiting = self.off_owed || self.playing.is_some();
            return (None, waiting.then_some(now_ms + RETRY_MS));
        }
        if self.off_owed {
            self.off_owed = false;
            return (Some(LevelCommand::Off), self.playing.as_ref().map(|_| now_ms));
        }
        let Some(playing) = &mut self.playing else {
            return (None, None);
        };
        if playing.started && now_ms < playing.next_at {
            return (None, Some(playing.next_at));
        }

        let (started, length) = span(&playing.scene);
        let end = started + length;
        let cap = cap_of(&playing.scene, config);

        if now_ms >= end {
            let share = playing.scene.brightness_at(now_ms);
            if share <= 0.0 {
                // The program ended dark.
                self.playing = None;
                return (Some(LevelCommand::Off), None);
            }
            // The program ended lit and is held: the dawn, until the alarm
            // turns it off.
            let level = range.level(share, cap);
            let command = (playing.last != Some(level))
                .then_some(LevelCommand::Move { level, transition_ds: tenths(JUMP_MS) });
            playing.last = Some(level);
            playing.started = true;
            playing.next_at = now_ms + HOLD_MS;
            // Told again at each check, in case the lamp was switched.
            let command = command.or(Some(LevelCommand::Move { level, transition_ds: tenths(JUMP_MS) }));
            return (command, Some(playing.next_at));
        }

        let (command, next_at) = match &playing.scene {
            LightScene::Breathing(breathing) => match config.breathing_style {
                BreathingStyle::Pulse => {
                    let elapsed = now_ms - started.min(now_ms);
                    let cadence = breathing.cadence;
                    let into = elapsed % cadence.breath_ms().max(1);
                    let inhale_from = cadence.hold_empty_ms;
                    let full_from = inhale_from + cadence.inhale_ms;
                    let exhale_from = full_from + cadence.hold_full_ms;
                    let high = range.ceiling(cap);
                    let low = range.lowest();
                    // Target of the phase, its end, and whether the light moves.
                    let (level, phase_end, moving) = if into < inhale_from {
                        (low, inhale_from, false)
                    } else if into < full_from {
                        (high, full_from, true)
                    } else if into < exhale_from {
                        (high, exhale_from, false)
                    } else {
                        (low, cadence.breath_ms(), true)
                    };
                    let left = phase_end - into;
                    let transition = if moving { left } else { left.min(JUMP_MS) };
                    let command = (moving || playing.last != Some(level))
                        .then_some(LevelCommand::Move { level, transition_ds: tenths(transition) });
                    playing.last = Some(level);
                    (command, (now_ms + left).min(end))
                }
                BreathingStyle::Steady => {
                    // A glow for the session, down over its last breath.
                    let out_from = end - breathing.cadence.breath_ms().min(length / 2);
                    let (level, transition, next_at) = if now_ms < out_from {
                        (range.ceiling(cap), STEADY_IN_MS.min(out_from - now_ms), out_from)
                    } else {
                        (range.lowest(), end - now_ms, end)
                    };
                    let command = (playing.last != Some(level))
                        .then_some(LevelCommand::Move { level, transition_ds: tenths(transition) });
                    playing.last = Some(level);
                    (command, next_at)
                }
            },
            scene => {
                let share_now = scene.brightness_at(now_ms);
                if !playing.started && share_now > 0.0 {
                    // Where the program is now, from wherever the lamp is.
                    let level = range.level(share_now, cap);
                    playing.last = Some(level);
                    (Some(LevelCommand::Move { level, transition_ds: tenths(JUMP_MS) }), (now_ms + JUMP_MS).min(end))
                } else {
                    let segment = (length / 20).clamp(MIN_SEGMENT_MS, MAX_SEGMENT_MS);
                    let until = (now_ms + segment).min(end);
                    let share = scene.brightness_at(until);
                    // Dark at the end of the segment: down to the floor,
                    // where the dimmer turns the lamp off by itself.
                    let level = if share <= 0.0 { range.floor } else { range.level(share, cap) };
                    // A level that does not change is not sent again: the
                    // next segment that moves takes its own time to do so.
                    let command = (playing.last != Some(level))
                        .then_some(LevelCommand::Move { level, transition_ds: tenths(until - now_ms) });
                    playing.last = Some(level);
                    (command, until)
                }
            }
        };
        playing.started = true;
        playing.next_at = next_at;
        (command, Some(next_at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robine_api::parse_program;
    use serde_json::{json, Value};

    const START: u64 = 10_000;

    fn scene(body: Value) -> Option<LightScene> {
        parse_program(body.as_object().unwrap(), START).unwrap()
    }

    fn config() -> Config {
        crate::dimmer_settings::config(None)
    }

    fn config_with(body: Value) -> Config {
        let stored = crate::dimmer_settings::update(None, body.as_object().unwrap()).unwrap();
        crate::dimmer_settings::config(Some(&stored))
    }

    /// Plays the runner from `from` to `to`, waking it when it asks to (and
    /// at least every `RETRY_MS`), with the link up.
    fn play(runner: &mut Runner, from: u64, to: u64, config: &Config) -> Vec<(u64, LevelCommand)> {
        let mut sent = Vec::new();
        let mut now = from;
        while now <= to {
            let (command, wake) = runner.next(now, true, Range::FULL, config);
            if let Some(command) = command {
                sent.push((now - START, command));
            }
            match wake {
                Some(wake) if wake > now => now = wake,
                Some(_) => now += 1,
                None => break,
            }
        }
        sent
    }

    fn levels(sent: &[(u64, LevelCommand)]) -> Vec<u8> {
        sent.iter()
            .filter_map(|(_, command)| match command {
                LevelCommand::Move { level, .. } => Some(*level),
                LevelCommand::Off => None,
            })
            .collect()
    }

    #[test]
    fn a_ceiling_maps_to_a_level_above_the_floor() {
        let range = Range::FULL;
        assert_eq!(range.ceiling(100), 254);
        assert_eq!(range.ceiling(50), 128);
        assert_eq!(range.ceiling(1), 5);
        assert_eq!(range.level(1.0, 30), range.ceiling(30));
        assert_eq!(range.level(0.0, 30), 2, "lit even when faint: dark is the floor");
        assert_eq!(range.level(7.0, 30), range.ceiling(30), "never above the ceiling");
    }

    #[test]
    fn the_floor_of_the_settings_wins_over_the_dimmer() {
        let config = config_with(json!({ "min_level": 40 }));
        assert_eq!(Range::of(Some(1), Some(254), &config), Range { floor: 40, ..Range::FULL });
        assert_eq!(Range::of(Some(10), None, &self::config()), Range { floor: 10, ..Range::FULL });
        assert_eq!(Range::of(None, None, &self::config()), Range::FULL);
        // A dimmer that says nonsense still leaves room for a lit level.
        assert_eq!(Range::of(Some(254), Some(3), &self::config()), Range { floor: 2, max: 3, ..Range::FULL });
    }

    #[test]
    fn a_calibrated_lamp_is_driven_where_it_shows() {
        let config = config_with(json!({ "min_level": 76, "start_level": 120, "curve": [90, 110, 160] }));
        let range = Range::of(Some(1), Some(254), &config);
        assert_eq!(range.lowest(), 77);
        for (percent, level) in [(25, 90), (50, 110), (75, 160), (100, 254)] {
            assert_eq!(range.ceiling(percent), level, "{percent} %");
            assert_eq!(range.percent(level), percent, "level {level}");
        }
        // Between two points, a straight line.
        assert_eq!(range.ceiling(40), 102);
        assert_eq!(range.percent(0), 0);
        assert_eq!(range.percent(1), 1);
        // From dark, never below what lights the lamp.
        assert_eq!(range.switch_level(40), 120);
        assert_eq!(range.switch_level(75), 160);
        // Brighter never means a lower level, and the ceiling holds.
        let levels: Vec<u8> = (1..=100).map(|percent| range.ceiling(percent)).collect();
        assert!(levels.windows(2).all(|pair| pair[0] <= pair[1]), "{levels:?}");
        for share in 0..=10 {
            assert!(range.level(share as f32 / 10.0, 40) <= range.ceiling(40));
        }
        // A curve below the floor is brought above it.
        let config = config_with(json!({ "min_level": 100, "curve": [10, 20, 160] }));
        assert_eq!(Range::of(None, None, &config).curve, Some([101, 101, 160]));
    }

    #[test]
    fn no_command_ever_exceeds_the_ceiling_of_its_program() {
        for cap in [1u8, 5, 10, 30, 50, 99, 100] {
            let config = config_with(json!({ "sunset_percent": cap, "breathing_percent": cap, "dawn_percent": cap }));
            let ceiling = Range::FULL.ceiling(cap);
            for body in [
                json!({ "program": "dawn", "duration_ms": 600_000 }),
                json!({ "program": "sunset", "duration_ms": 600_000 }),
                json!({ "program": "reading", "duration_ms": 300_000, "sunset_ms": 300_000 }),
                json!({ "program": "breathing", "cadence": "0-4-0-6", "duration_ms": 60_000 }),
            ] {
                let mut runner = Runner::default();
                runner.start(scene(body.clone()));
                let sent = play(&mut runner, START, START + 700_000, &config);
                assert!(!sent.is_empty(), "{body}");
                for level in levels(&sent) {
                    assert!(level <= ceiling, "{body} at {cap} %: level {level} above {ceiling}");
                }
            }
        }
    }

    #[test]
    fn a_sunset_starts_at_its_ceiling_falls_in_segments_and_ends_off() {
        let mut runner = Runner::default();
        runner.start(scene(json!({ "program": "sunset", "duration_ms": 600_000 })));
        let config = config();
        let sent = play(&mut runner, START, START + 700_000, &config);

        // At once at the ceiling, from wherever the lamp was.
        assert_eq!(sent[0], (0, LevelCommand::Move { level: Range::FULL.ceiling(30), transition_ds: 10 }));
        // Then one command per 30 s segment (a twentieth of the sunset).
        assert_eq!(sent[1].0, 1_000);
        assert!(matches!(sent[1].1, LevelCommand::Move { transition_ds: 300, .. }), "{:?}", sent[1]);
        let levels = levels(&sent);
        assert!(levels.windows(2).all(|pair| pair[1] < pair[0]), "only ever dimmer: {levels:?}");
        // The last segment goes down to the floor, then the lamp is off.
        assert_eq!(*levels.last().unwrap(), Range::FULL.floor);
        assert_eq!(sent.last().unwrap(), &(600_000, LevelCommand::Off));
        assert!(runner.scene().is_none());
        assert!(!runner.busy(START + 700_000));
    }

    #[test]
    fn a_dawn_rises_to_its_ceiling_and_is_held_until_turned_off() {
        let mut runner = Runner::default();
        runner.start(scene(json!({ "program": "dawn", "duration_ms": 1_200_000 })));
        let config = config_with(json!({ "dawn_percent": 80 }));
        let sent = play(&mut runner, START, START + 1_200_000, &config);

        let levels = levels(&sent);
        assert!(levels[0] <= 10, "a faint first glow: {levels:?}");
        assert!(levels.windows(2).all(|pair| pair[1] >= pair[0]), "only ever brighter: {levels:?}");
        assert_eq!(*levels.last().unwrap(), Range::FULL.ceiling(80));
        assert!(!sent.iter().any(|(_, command)| *command == LevelCommand::Off));
        // Held, and no longer keeping the radios up for it.
        assert!(runner.scene().is_some());
        assert!(!runner.busy(START + 1_200_000));

        // The alarm ends: `off` replaces the dawn.
        runner.start(None);
        assert!(runner.busy(START + 1_300_000));
        assert_eq!(runner.next(START + 1_300_000, true, Range::FULL, &config), (Some(LevelCommand::Off), None));
        assert!(!runner.busy(START + 1_300_000));
    }

    #[test]
    fn segments_whose_level_does_not_change_are_not_sent() {
        // 4 hours at a ceiling of 1 %: 5 levels for 120 segments.
        let mut runner = Runner::default();
        runner.start(scene(json!({ "program": "sunset", "duration_ms": 14_400_000 })));
        let config = config_with(json!({ "sunset_percent": 1 }));
        let sent = play(&mut runner, START, START + 14_400_000, &config);
        assert!(sent.len() <= 8, "{sent:?}");
        assert_eq!(sent.last().unwrap().1, LevelCommand::Off);
    }

    #[test]
    fn a_breath_is_two_commands_each_lasting_its_phase() {
        let mut runner = Runner::default();
        runner.start(scene(json!({ "program": "breathing", "cadence": "0-4-0-6", "duration_ms": 20_000 })));
        let config = config();
        let high = Range::FULL.ceiling(10);
        let sent = play(&mut runner, START, START + 30_000, &config);
        assert_eq!(
            sent,
            vec![
                (0, LevelCommand::Move { level: high, transition_ds: 40 }),
                (4_000, LevelCommand::Move { level: 2, transition_ds: 60 }),
                (10_000, LevelCommand::Move { level: high, transition_ds: 40 }),
                (14_000, LevelCommand::Move { level: 2, transition_ds: 60 }),
                (20_000, LevelCommand::Off),
            ]
        );
    }

    #[test]
    fn held_breaths_send_nothing_more() {
        let mut runner = Runner::default();
        runner.start(scene(json!({ "program": "breathing", "cadence": "2-4-3-6", "duration_ms": 15_000 })));
        let sent = play(&mut runner, START, START + 15_000, &config());
        let high = Range::FULL.ceiling(10);
        assert_eq!(
            sent,
            vec![
                // Empty lungs first: the dimmest glow.
                (0, LevelCommand::Move { level: 2, transition_ds: 10 }),
                (2_000, LevelCommand::Move { level: high, transition_ds: 40 }),
                (9_000, LevelCommand::Move { level: 2, transition_ds: 60 }),
                (15_000, LevelCommand::Off),
            ]
        );
    }

    #[test]
    fn a_steady_breathing_light_glows_then_fades_over_the_last_breath() {
        let mut runner = Runner::default();
        runner.start(scene(json!({ "program": "breathing", "cadence": "0-4-0-6", "duration_ms": 60_000 })));
        let config = config_with(json!({ "breathing_style": "steady" }));
        let sent = play(&mut runner, START, START + 60_000, &config);
        assert_eq!(
            sent,
            vec![
                (0, LevelCommand::Move { level: Range::FULL.ceiling(10), transition_ds: 30 }),
                (50_000, LevelCommand::Move { level: 2, transition_ds: 100 }),
                (60_000, LevelCommand::Off),
            ]
        );
    }

    #[test]
    fn a_program_catches_up_when_the_link_comes_back() {
        let mut runner = Runner::default();
        runner.start(scene(json!({ "program": "sunset", "duration_ms": 600_000 })));
        let config = config();
        assert!(matches!(runner.next(START, true, Range::FULL, &config).0, Some(LevelCommand::Move { .. })));

        // The dimmer is unplugged for five minutes: nothing is sent, the
        // runner keeps asking, the sunset goes on.
        for step in 0..300 {
            let now = START + 2_000 + step * 1_000;
            assert_eq!(runner.next(now, false, Range::FULL, &config), (None, Some(now + 1_000)));
        }
        assert!(runner.busy(START + 302_000));

        // Back: at once where the sunset is by now, not where it was.
        let now = START + 302_000;
        let (command, wake) = runner.next(now, true, Range::FULL, &config);
        let Some(LevelCommand::Move { level, transition_ds: 10 }) = command else { panic!("{command:?}") };
        assert!(level < Range::FULL.ceiling(30) / 2, "half way down: {level}");
        assert_eq!(wake, Some(now + 1_000));
    }

    #[test]
    fn a_new_program_replaces_the_one_in_progress() {
        let mut runner = Runner::default();
        runner.start(scene(json!({ "program": "sunset", "duration_ms": 600_000 })));
        let config = config();
        play(&mut runner, START, START + 100_000, &config);

        // The alarm's dawn, started later.
        let dawn = parse_program(json!({ "program": "dawn", "duration_ms": 60_000 }).as_object().unwrap(), START + 100_000);
        runner.start(dawn.unwrap());
        let (command, _) = runner.next(START + 100_000, true, Range::FULL, &config);
        let Some(LevelCommand::Move { level, transition_ds: 10 }) = command else { panic!("{command:?}") };
        assert!(level <= 10, "the dawn's first glow, not the sunset's level: {level}");
    }

    #[test]
    fn off_is_owed_until_the_link_can_take_it() {
        let mut runner = Runner::default();
        runner.start(None);
        let config = config();
        assert_eq!(runner.next(START, false, Range::FULL, &config), (None, Some(START + 1_000)));
        assert!(runner.busy(START));
        assert_eq!(runner.next(START + 1_000, true, Range::FULL, &config), (Some(LevelCommand::Off), None));
        assert_eq!(runner.next(START + 2_000, true, Range::FULL, &config), (None, None));
    }

    #[test]
    fn a_new_ceiling_applies_from_the_next_segment() {
        let mut runner = Runner::default();
        runner.start(scene(json!({ "program": "reading", "duration_ms": 3_600_000, "sunset_ms": 0 })));
        let sent = play(&mut runner, START, START + 600_000, &config());
        assert_eq!(*levels(&sent).last().unwrap(), Range::FULL.ceiling(30));

        let dimmer = config_with(json!({ "sunset_percent": 10 }));
        let sent = play(&mut runner, START + 600_001, START + 900_000, &dimmer);
        assert_eq!(levels(&sent), vec![Range::FULL.ceiling(10)]);
    }
}
