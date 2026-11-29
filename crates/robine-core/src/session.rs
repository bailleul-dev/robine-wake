//! Pure wake session state machine (ALM-002), port of `RobineWake.WakeSession`.
//!
//! Orchestrates an alarm occurrence from trigger to completion: gentle ramp
//! anchored on the pre-wake start, a plateau at the ceiling, escalation to the
//! strong sound, snooze, bed-exit confirmation, remote dismiss gate, audio
//! failure safe state, and a timeout after the maximum *audible* duration.
//!
//! Pure functional core: `(state, event, timestamp) -> Result<effects, SessionError>`.
//! The caller executes the effects in order and reports audio failures back
//! with [`SessionEvent::AudioFailed`] (the audio driver itself retries a start
//! with [`AUDIO_RETRY_DELAYS_MS`] before giving up).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::alarm::{Alarm, DismissPolicy, EndBehavior};

/// `gentle_plateau_ms`: time at the ceiling after the ramp before the strong sound.
pub const GENTLE_PLATEAU_MS: i64 = 300_000;
/// `max_session_ms`: audible time (snoozes excluded) after which the session times out.
pub const MAX_SESSION_MS: i64 = 5_400_000;
/// `catch_up_seconds`: a missed occurrence still rings within this delay.
pub const CATCH_UP_SECONDS: i64 = 300;
/// `audio_retry_delays_ms`: attempts of the audio driver to start a sound.
pub const AUDIO_RETRY_DELAYS_MS: [u64; 4] = [0, 250, 1_000, 3_000];
/// `exit_grace_ms`: vacancy is ignored this long after the session started.
pub const EXIT_GRACE_MS: i64 = 5_000;
/// `exit_confirmation_ms`: continuous vacancy needed to dismiss on bed exit.
pub const EXIT_CONFIRMATION_MS: i64 = 30_000;
/// `exit_confidence`: minimum confidence of a vacancy observation.
pub const EXIT_CONFIDENCE: f64 = 0.75;
/// Minimum confidence of an occupancy observation cancelling an exit candidate.
pub const OCCUPIED_CONFIDENCE: f64 = 0.75;
pub const DEFAULT_SNOOZE_MAX: i64 = 3;
pub const DEFAULT_SNOOZE_DURATION_SECONDS: i64 = 480; // 8 minutes

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Starting,
    Ringing,
    ExitCandidate,
    Snoozed,
    FailedSafe,
    Dismissed,
    TimedOut,
}

impl SessionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionStatus::Starting => "starting",
            SessionStatus::Ringing => "ringing",
            SessionStatus::ExitCandidate => "exit_candidate",
            SessionStatus::Snoozed => "snoozed",
            SessionStatus::FailedSafe => "failed_safe",
            SessionStatus::Dismissed => "dismissed",
            SessionStatus::TimedOut => "timed_out",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, SessionStatus::Dismissed | SessionStatus::TimedOut)
    }

    /// States in which the alarm sound is (supposed to be) playing.
    pub fn is_audible(self) -> bool {
        matches!(self, SessionStatus::Ringing | SessionStatus::ExitCandidate)
    }
}

/// `audio_phase`: the gentle sound (ramp and plateau) or the strong one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioPhase {
    #[default]
    Gentle,
    Strong,
}

impl AudioPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            AudioPhase::Gentle => "gentle",
            AudioPhase::Strong => "strong",
        }
    }
}

/// Who asks to dismiss: the reasons `WakeSession.dismiss/1` receives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DismissSource {
    Manual,
    Smartphone,
    Mcp,
    RemoteButton,
}

impl DismissSource {
    /// `remote_dismiss_reason?/1`: gated by the smartphone dismiss setting.
    pub fn is_remote(self) -> bool {
        matches!(self, DismissSource::Smartphone | DismissSource::Mcp)
    }
}

/// `terminal_reason` of an ended session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalReason {
    Manual,
    Smartphone,
    Mcp,
    RemoteButton,
    BedExit,
    TimedOut,
}

impl TerminalReason {
    pub fn as_str(self) -> &'static str {
        match self {
            TerminalReason::Manual => "manual",
            TerminalReason::Smartphone => "smartphone",
            TerminalReason::Mcp => "mcp",
            TerminalReason::RemoteButton => "remote_button",
            TerminalReason::BedExit => "bed_exit",
            TerminalReason::TimedOut => "timed_out",
        }
    }
}

impl From<DismissSource> for TerminalReason {
    fn from(source: DismissSource) -> Self {
        match source {
            DismissSource::Manual => TerminalReason::Manual,
            DismissSource::Smartphone => TerminalReason::Smartphone,
            DismissSource::Mcp => TerminalReason::Mcp,
            DismissSource::RemoteButton => TerminalReason::RemoteButton,
        }
    }
}

/// Bed occupancy reported by the camera.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Presence {
    Vacant,
    Occupied,
    Unknown,
}

/// Application settings of `config.exs` the session reads.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionTiming {
    pub gentle_plateau_ms: i64,
    pub max_session_ms: i64,
    pub exit_grace_ms: i64,
    pub exit_confirmation_ms: i64,
    pub exit_confidence: f64,
}

impl Default for SessionTiming {
    fn default() -> Self {
        Self {
            gentle_plateau_ms: GENTLE_PLATEAU_MS,
            max_session_ms: MAX_SESSION_MS,
            exit_grace_ms: EXIT_GRACE_MS,
            exit_confirmation_ms: EXIT_CONFIRMATION_MS,
            exit_confidence: EXIT_CONFIDENCE,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionConfig {
    pub alarm_id: String,
    pub correlation_id: String,
    /// The alarm time (`scheduled_for`): the gentle ramp starts
    /// `prewake_seconds` before it.
    pub target_time: DateTime<Utc>,
    pub prewake_seconds: i64,
    pub sound_id: String,
    pub strong_sound_id: String,
    pub start_gain: i64,
    pub ceiling_gain: i64,
    pub strong_gain: i64,
    pub snooze_enabled: bool,
    pub max_snoozes: i64,
    pub snooze_duration_seconds: i64,
    /// `smartphone_dismiss_allowed` captured at start, and the platform gate.
    pub remote_dismiss_enabled: bool,
    /// A test session: started by hand, bypasses the smartphone dismiss gate.
    pub test_mode: bool,
    /// `alarm.trigger_strong` starts directly in the strong phase.
    pub start_phase: AudioPhase,
    pub dismiss_policy: DismissPolicy,
    /// Dawn on the LED strip over the pre-wake.
    pub light_enabled: bool,
    pub light_end_behavior: EndBehavior,
    #[serde(default)]
    pub timing: SessionTiming,
}

impl SessionConfig {
    /// Configuration of a regular (non-test, gentle) session of `alarm`.
    pub fn from_alarm(
        alarm: &Alarm,
        correlation_id: impl Into<String>,
        scheduled_for: DateTime<Utc>,
    ) -> Self {
        Self {
            alarm_id: alarm.id.clone(),
            correlation_id: correlation_id.into(),
            target_time: scheduled_for,
            prewake_seconds: alarm.prewake_seconds,
            sound_id: alarm.sound_id.clone(),
            strong_sound_id: alarm.strong_sound_id.clone(),
            start_gain: alarm.volume_profile.start,
            ceiling_gain: alarm.volume_profile.ceiling,
            strong_gain: alarm.volume_profile.strong,
            snooze_enabled: alarm.snooze.enabled,
            max_snoozes: alarm.snooze.maximum,
            snooze_duration_seconds: alarm.snooze.duration_seconds,
            remote_dismiss_enabled: false,
            test_mode: false,
            start_phase: AudioPhase::Gentle,
            dismiss_policy: alarm.dismiss_policy,
            light_enabled: alarm.light_profile.enabled,
            light_end_behavior: alarm.light_profile.end_behavior,
            timing: SessionTiming::default(),
        }
    }
}

/// Audio command whose failure is still pending a report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum PendingAudio {
    Begin,
    /// Strong sound started on escalation; the gain to fall back to.
    Escalation {
        previous_gain: i64,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WakeSession {
    pub id: String,
    pub config: SessionConfig,
    pub status: SessionStatus,
    pub audio_phase: AudioPhase,
    pub current_gain: i64,
    pub current_sound_id: String,
    pub snooze_count: i64,
    pub scheduled_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    /// Origin of the gain ramp (the pre-wake start of the occurrence).
    pub ringing_since: Option<DateTime<Utc>>,
    pub last_tick_at: Option<DateTime<Utc>>,
    pub snoozed_until: Option<DateTime<Utc>>,
    pub exit_candidate_since: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub terminal_reason: Option<TerminalReason>,
    /// Time spent ringing, in an exit candidate or failed safe; snoozes excluded.
    pub audible_ms: i64,
    pub audio_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_audio: Option<PendingAudio>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SessionEvent {
    Start,
    Tick(DateTime<Utc>),
    Snooze,
    Dismiss {
        source: DismissSource,
    },
    Observation {
        presence: Presence,
        confidence: f64,
    },
    /// The last audio command failed (after the driver's retries), or the
    /// player died.
    AudioFailed {
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionEffect {
    PersistSession,
    /// Start `sound_id` (muted first), then set `gain`.
    AudioPlay {
        session_id: String,
        sound_id: String,
        gain: i64,
    },
    AudioSetGain {
        session_id: String,
        gain: i64,
    },
    AudioStop {
        session_id: String,
    },
    /// `light.program` "dawn" reaching daylight in `duration_ms`.
    LightDawn {
        duration_ms: i64,
    },
    /// `light.program` "off".
    LightOff,
    PublishEvent {
        event: String,
        data: serde_json::Value,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionError {
    AlreadyEnded,
    SnoozeDisabled,
    MaxSnoozesReached,
    RemoteDismissDisabled,
    InvalidTransition(String),
}

impl SessionError {
    /// Error atom of the Elixir application.
    pub fn code(&self) -> &'static str {
        match self {
            SessionError::AlreadyEnded => "no_active_session",
            SessionError::SnoozeDisabled => "snooze_disabled",
            SessionError::MaxSnoozesReached => "snooze_limit",
            SessionError::RemoteDismissDisabled => "smartphone_dismiss_disabled",
            SessionError::InvalidTransition(_) => "invalid_state",
        }
    }
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionError::AlreadyEnded => write!(f, "session already ended"),
            SessionError::SnoozeDisabled => write!(f, "snooze is disabled"),
            SessionError::MaxSnoozesReached => write!(f, "maximum snooze limit reached"),
            SessionError::RemoteDismissDisabled => write!(f, "remote dismissal is disabled"),
            SessionError::InvalidTransition(msg) => write!(f, "invalid transition: {msg}"),
        }
    }
}

impl core::error::Error for SessionError {}

impl WakeSession {
    pub fn new(id: impl Into<String>, config: SessionConfig, scheduled_at: DateTime<Utc>) -> Self {
        let sound_id = config.sound_id.clone();
        Self {
            id: id.into(),
            config,
            status: SessionStatus::Starting,
            audio_phase: AudioPhase::Gentle,
            current_gain: 0,
            current_sound_id: sound_id,
            snooze_count: 0,
            scheduled_at,
            started_at: None,
            ringing_since: None,
            last_tick_at: None,
            snoozed_until: None,
            exit_candidate_since: None,
            ended_at: None,
            terminal_reason: None,
            audible_ms: 0,
            audio_error: None,
            pending_audio: None,
        }
    }

    /// `WakeSession.restore/2` (`SessionRecovery`): resumes a session that was
    /// active when the device restarted, under its own id. `started_at`,
    /// `audible_ms` and `snooze_count` come from the persisted record; a
    /// snooze whose deadline is still ahead keeps the speaker silent until
    /// then, anything else rings again at once in the gentle phase, the ramp
    /// anchored on the occurrence (`begin_ringing/1`).
    #[allow(clippy::too_many_arguments)]
    pub fn restore(
        id: impl Into<String>,
        config: SessionConfig,
        scheduled_at: DateTime<Utc>,
        started_at: DateTime<Utc>,
        audible_ms: Option<i64>,
        snooze_count: i64,
        snoozed_until: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> (Self, Vec<SessionEffect>) {
        let mut session = Self::new(id, config, scheduled_at);
        // `restored_integer(restored, "audible_ms", elapsed_ms)`.
        let elapsed_ms = (now - started_at).num_milliseconds().max(0);
        session.audible_ms = audible_ms.filter(|ms| *ms >= 0).unwrap_or(elapsed_ms);
        session.snooze_count = snooze_count;
        session.started_at = Some(started_at);
        session.last_tick_at = Some(now);
        let mut effects = Vec::new();
        match snoozed_until.filter(|until| *until > now) {
            Some(until) => {
                session.status = SessionStatus::Snoozed;
                session.snoozed_until = Some(until);
            }
            None => session.begin_ringing(now, &mut effects),
        }
        (session, effects)
    }

    /// Pure step transition: updates the session and generates ordered side effects.
    pub fn step(
        &mut self,
        event: SessionEvent,
        now: DateTime<Utc>,
    ) -> Result<Vec<SessionEffect>, SessionError> {
        let mut effects = Vec::new();
        let pending = self.pending_audio.take();

        match event {
            SessionEvent::Start => {
                if self.status != SessionStatus::Starting || self.started_at.is_some() {
                    return Err(SessionError::InvalidTransition(format!(
                        "cannot start session in state {:?}",
                        self.status
                    )));
                }
                self.started_at = Some(now);
                self.last_tick_at = Some(now);

                // ALM-002.1: the session is recorded before any audio effect.
                effects.push(SessionEffect::PersistSession);
                effects.push(self.event(
                    "wake_session_started",
                    json!({ "scheduled_for": self.config.target_time.to_rfc3339() }),
                ));
                self.begin_ringing(now, &mut effects);
            }

            SessionEvent::Tick(tick_now) => self.advance(tick_now, &mut effects),

            SessionEvent::Snooze => self.snooze(now, &mut effects)?,

            SessionEvent::Dismiss { source } => {
                // ALM-002.2: dismissing an ended session is a no-op.
                if self.status.is_terminal() {
                    return Ok(effects);
                }
                // ALM-002.7: remote dismissal gate.
                if !self.config.test_mode
                    && source.is_remote()
                    && !self.config.remote_dismiss_enabled
                {
                    return Err(SessionError::RemoteDismissDisabled);
                }
                self.complete(source.into(), now, &mut effects);
            }

            SessionEvent::Observation {
                presence,
                confidence,
            } => self.observe(presence, confidence, now),

            SessionEvent::AudioFailed { reason } => {
                self.audio_failed(reason, pending, &mut effects)
            }
        }

        Ok(effects)
    }

    fn event(&self, event: &str, payload: serde_json::Value) -> SessionEffect {
        SessionEffect::PublishEvent {
            event: event.into(),
            data: json!({
                "session_id": self.id,
                "alarm_id": self.config.alarm_id,
                "correlation_id": self.config.correlation_id,
                "payload": payload,
            }),
        }
    }

    /// `begin_ringing/1`: dawn, sound and start gain of the requested phase.
    fn begin_ringing(&mut self, now: DateTime<Utc>, effects: &mut Vec<SessionEffect>) {
        let strong = self.config.start_phase == AudioPhase::Strong;
        let prewake = Duration::seconds(self.config.prewake_seconds);
        let (gain, sound_id) = if strong {
            (self.config.strong_gain, self.config.strong_sound_id.clone())
        } else {
            (self.config.start_gain, self.config.sound_id.clone())
        };
        // The ramp is anchored on the pre-wake start: started late (snooze,
        // restart), it picks up where the occurrence is. A strong start is
        // past the ramp already.
        let since = if strong {
            now - prewake
        } else {
            core::cmp::min(now, self.config.target_time - prewake)
        };

        if self.config.light_enabled {
            let elapsed_ms = (now - since).num_milliseconds();
            effects.push(SessionEffect::LightDawn {
                duration_ms: (self.config.prewake_seconds * 1_000 - elapsed_ms).max(1),
            });
        }
        effects.push(SessionEffect::AudioPlay {
            session_id: self.id.clone(),
            sound_id: sound_id.clone(),
            gain,
        });

        self.status = SessionStatus::Ringing;
        self.ringing_since = Some(since);
        self.last_tick_at = Some(now);
        self.current_gain = gain;
        self.current_sound_id = sound_id.clone();
        self.audio_phase = self.config.start_phase;
        self.audio_error = None;
        self.pending_audio = Some(PendingAudio::Begin);

        effects.push(SessionEffect::PersistSession);
        effects.push(self.event(
            "audio_started",
            json!({ "phase": self.audio_phase, "sound_id": sound_id, "gain": gain }),
        ));
    }

    /// `advance/2`, run on every tick.
    fn advance(&mut self, now: DateTime<Utc>, effects: &mut Vec<SessionEffect>) {
        match self.status {
            SessionStatus::Dismissed | SessionStatus::TimedOut => {}
            SessionStatus::Snoozed if self.snoozed_until.is_some_and(|until| now >= until) => {
                self.snoozed_until = None;
                self.last_tick_at = Some(now);
                self.begin_ringing(now, effects);
            }
            SessionStatus::ExitCandidate => {
                self.account_audible(now);
                let since = self.exit_candidate_since.unwrap_or(now);
                if (now - since).num_milliseconds() >= self.config.timing.exit_confirmation_ms {
                    self.complete(TerminalReason::BedExit, now, effects);
                } else {
                    self.update_gain(now, effects);
                }
            }
            _ => {
                self.account_audible(now);
                if self.audible_ms >= self.config.timing.max_session_ms {
                    self.complete(TerminalReason::TimedOut, now, effects);
                } else {
                    self.update_gain(now, effects);
                }
            }
        }
    }

    /// `account_audible/2`: snoozed time never counts towards the timeout.
    fn account_audible(&mut self, now: DateTime<Utc>) {
        if matches!(
            self.status,
            SessionStatus::Ringing | SessionStatus::ExitCandidate | SessionStatus::FailedSafe
        ) {
            if let Some(last) = self.last_tick_at {
                self.audible_ms += (now - last).num_milliseconds().max(0);
            }
        }
        self.last_tick_at = Some(now);
    }

    /// `update_gain/2`: linear ramp over the pre-wake, plateau at the
    /// ceiling, then the strong sound at its own gain.
    fn update_gain(&mut self, now: DateTime<Utc>, effects: &mut Vec<SessionEffect>) {
        if !self.status.is_audible() {
            return;
        }
        let ramp_ms = self.config.prewake_seconds * 1_000;
        let elapsed_ms = self
            .ringing_since
            .map_or(0, |since| (now - since).num_milliseconds().max(0));
        let progress = if ramp_ms == 0 {
            1.0
        } else {
            (elapsed_ms as f64 / ramp_ms as f64).min(1.0)
        };

        if elapsed_ms >= ramp_ms + self.config.timing.gentle_plateau_ms
            && self.audio_phase != AudioPhase::Strong
        {
            self.escalate(effects);
            return;
        }

        let gain = match self.audio_phase {
            AudioPhase::Strong => self.config.strong_gain,
            AudioPhase::Gentle => {
                let start = self.config.start_gain as f64;
                let ceiling = self.config.ceiling_gain as f64;
                round(start + (ceiling - start) * progress)
            }
        };
        if gain != self.current_gain {
            self.current_gain = gain;
            effects.push(SessionEffect::AudioSetGain {
                session_id: self.id.clone(),
                gain,
            });
        }
    }

    /// `escalate_audio/1`: the strong sound replaces the gentle one.
    fn escalate(&mut self, effects: &mut Vec<SessionEffect>) {
        self.pending_audio = Some(PendingAudio::Escalation {
            previous_gain: self.current_gain,
        });
        self.audio_phase = AudioPhase::Strong;
        self.current_sound_id = self.config.strong_sound_id.clone();
        self.current_gain = self.config.strong_gain;

        effects.push(SessionEffect::AudioPlay {
            session_id: self.id.clone(),
            sound_id: self.current_sound_id.clone(),
            gain: self.current_gain,
        });
        effects.push(self.event(
            "gentle_wake_escalated",
            json!({
                "gentle_sound_id": self.config.sound_id,
                "strong_sound_id": self.config.strong_sound_id,
            }),
        ));
        effects.push(SessionEffect::PersistSession);
    }

    fn snooze(
        &mut self,
        now: DateTime<Utc>,
        effects: &mut Vec<SessionEffect>,
    ) -> Result<(), SessionError> {
        if self.status.is_terminal() {
            return Err(SessionError::AlreadyEnded);
        }
        // Idempotent while snoozed.
        if self.status == SessionStatus::Snoozed {
            return Ok(());
        }
        if !self.config.snooze_enabled {
            return Err(SessionError::SnoozeDisabled);
        }
        // ALM-002.3: snooze limit.
        if self.snooze_count >= self.config.max_snoozes {
            return Err(SessionError::MaxSnoozesReached);
        }
        if !matches!(
            self.status,
            SessionStatus::Ringing | SessionStatus::ExitCandidate | SessionStatus::FailedSafe
        ) {
            return Err(SessionError::InvalidTransition(format!(
                "cannot snooze in state {:?}",
                self.status
            )));
        }

        effects.push(SessionEffect::AudioStop {
            session_id: self.id.clone(),
        });
        if self.config.light_enabled {
            effects.push(SessionEffect::LightOff);
        }

        self.status = SessionStatus::Snoozed;
        self.snoozed_until = Some(now + Duration::seconds(self.config.snooze_duration_seconds));
        self.snooze_count += 1;
        self.exit_candidate_since = None;
        self.current_gain = 0;
        self.audio_phase = AudioPhase::Gentle;

        effects.push(SessionEffect::PersistSession);
        effects.push(self.event(
            "session_snoozed",
            json!({
                "snooze_count": self.snooze_count,
                "duration_seconds": self.config.snooze_duration_seconds,
            }),
        ));
        Ok(())
    }

    /// `apply_observation/2`: confident vacancy after the grace period makes
    /// an exit candidate, confident occupancy cancels it.
    fn observe(&mut self, presence: Presence, confidence: f64, now: DateTime<Utc>) {
        let timing = &self.config.timing;
        match presence {
            Presence::Vacant if confidence >= 0.0 => {
                let grace_elapsed = self.started_at.is_some_and(|started| {
                    (now - started).num_milliseconds() >= timing.exit_grace_ms
                });
                if grace_elapsed
                    && confidence >= timing.exit_confidence
                    && matches!(
                        self.status,
                        SessionStatus::Ringing | SessionStatus::ExitCandidate
                    )
                    && matches!(
                        self.config.dismiss_policy,
                        DismissPolicy::BedExit | DismissPolicy::Either
                    )
                {
                    self.status = SessionStatus::ExitCandidate;
                    self.exit_candidate_since.get_or_insert(now);
                }
            }
            Presence::Occupied if confidence >= OCCUPIED_CONFIDENCE => {
                if self.status == SessionStatus::ExitCandidate {
                    self.status = SessionStatus::Ringing;
                    self.exit_candidate_since = None;
                }
            }
            _ => {}
        }
    }

    /// `fail_audio/2`, `escalate_audio/1` failure and the `audio_failed` cast.
    fn audio_failed(
        &mut self,
        reason: String,
        pending: Option<PendingAudio>,
        effects: &mut Vec<SessionEffect>,
    ) {
        if !matches!(
            self.status,
            SessionStatus::Ringing | SessionStatus::ExitCandidate | SessionStatus::FailedSafe
        ) {
            return;
        }
        if let Some(PendingAudio::Escalation { previous_gain }) = pending {
            // The gentle sound keeps its gain; nothing to stop.
            self.status = SessionStatus::FailedSafe;
            self.audio_phase = AudioPhase::Gentle;
            self.current_sound_id = self.config.sound_id.clone();
            self.current_gain = previous_gain;
            self.audio_error = Some(format!("strong_sound_failed: {reason}"));
            effects.push(SessionEffect::PersistSession);
            return;
        }
        if pending == Some(PendingAudio::Begin) {
            self.audio_phase = AudioPhase::Gentle;
        }
        effects.push(SessionEffect::AudioStop {
            session_id: self.id.clone(),
        });
        self.status = SessionStatus::FailedSafe;
        self.current_gain = 0;
        effects.push(SessionEffect::PersistSession);
        effects.push(self.event("audio_failed", json!({ "reason": reason })));
        self.audio_error = Some(reason);
    }

    /// `complete/2`: dismissed, or timed out, with its terminal reason.
    fn complete(
        &mut self,
        reason: TerminalReason,
        now: DateTime<Utc>,
        effects: &mut Vec<SessionEffect>,
    ) {
        effects.push(SessionEffect::AudioStop {
            session_id: self.id.clone(),
        });
        if self.config.light_enabled && self.config.light_end_behavior == EndBehavior::Off {
            effects.push(SessionEffect::LightOff);
        }

        self.status = if reason == TerminalReason::TimedOut {
            SessionStatus::TimedOut
        } else {
            SessionStatus::Dismissed
        };
        self.terminal_reason = Some(reason);
        self.exit_candidate_since = None;
        self.current_gain = 0;
        self.ended_at = Some(now);

        effects.push(SessionEffect::PersistSession);
        effects.push(self.event(
            "session_dismissed",
            json!({ "reason": reason, "snooze_count": self.snooze_count }),
        ));
    }
}

/// `Kernel.round/1` on a non-negative float (`f64::round` lives in `std`).
fn round(value: f64) -> i64 {
    (value + 0.5) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::rust_2021::*;

    fn at(start: DateTime<Utc>, ms: i64) -> DateTime<Utc> {
        start + Duration::milliseconds(ms)
    }

    /// The alarm of `wake_session_test.exs`: a 10 s ramp from 10 to 20, a
    /// 5 s plateau, one snooze of 60 s, dismiss policy `either`.
    fn test_config(start: DateTime<Utc>) -> SessionConfig {
        SessionConfig {
            alarm_id: "alarm-123".into(),
            correlation_id: "corr-456".into(),
            target_time: start + Duration::seconds(10),
            prewake_seconds: 10,
            sound_id: "default".into(),
            strong_sound_id: "wake_up_call".into(),
            start_gain: 10,
            ceiling_gain: 20,
            strong_gain: 20,
            snooze_enabled: true,
            max_snoozes: 1,
            snooze_duration_seconds: 60,
            remote_dismiss_enabled: false,
            test_mode: false,
            start_phase: AudioPhase::Gentle,
            dismiss_policy: DismissPolicy::Either,
            light_enabled: true,
            light_end_behavior: EndBehavior::Off,
            timing: SessionTiming {
                gentle_plateau_ms: 5_000,
                exit_grace_ms: 0,
                exit_confirmation_ms: 100,
                ..SessionTiming::default()
            },
        }
    }

    fn started(config: SessionConfig, start: DateTime<Utc>) -> (WakeSession, Vec<SessionEffect>) {
        let mut session = WakeSession::new("sess-1", config, start);
        let effects = session.step(SessionEvent::Start, start).unwrap();
        (session, effects)
    }

    fn tick(session: &mut WakeSession, now: DateTime<Utc>) -> Vec<SessionEffect> {
        session.step(SessionEvent::Tick(now), now).unwrap()
    }

    fn played(effects: &[SessionEffect]) -> Vec<&str> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                SessionEffect::AudioPlay { sound_id, .. } => Some(sound_id.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn persists_before_audio_ramps_volume_and_dismisses_manually() {
        let start = Utc::now();
        let (mut session, effects) = started(test_config(start), start);

        let persist = effects
            .iter()
            .position(|e| *e == SessionEffect::PersistSession)
            .unwrap();
        let audio = effects
            .iter()
            .position(|e| matches!(e, SessionEffect::AudioPlay { .. }))
            .unwrap();
        assert!(persist < audio, "ALM-002.1");
        assert_eq!(
            (session.status, session.current_gain),
            (SessionStatus::Ringing, 10)
        );

        tick(&mut session, at(start, 5_000));
        assert_eq!(session.current_gain, 15);

        let effects = session
            .step(
                SessionEvent::Dismiss {
                    source: DismissSource::Manual,
                },
                at(start, 5_000),
            )
            .unwrap();
        assert_eq!(session.status, SessionStatus::Dismissed);
        assert_eq!(session.terminal_reason, Some(TerminalReason::Manual));
        assert!(effects.contains(&SessionEffect::AudioStop {
            session_id: "sess-1".into()
        }));
    }

    #[test]
    fn raises_the_dawn_over_the_prewake_then_turns_it_off() {
        let start = Utc::now();
        let mut config = test_config(start);
        config.prewake_seconds = 100;
        config.target_time = start + Duration::seconds(100);
        let (mut session, effects) = started(config, start);
        assert!(effects.contains(&SessionEffect::LightDawn {
            duration_ms: 100_000
        }));

        let effects = session
            .step(
                SessionEvent::Dismiss {
                    source: DismissSource::Manual,
                },
                start,
            )
            .unwrap();
        assert!(effects.contains(&SessionEffect::LightOff));
    }

    #[test]
    fn a_late_start_runs_only_the_rest_of_the_dawn_and_the_strip_can_stay_on() {
        let start = Utc::now();
        let mut config = test_config(start);
        config.prewake_seconds = 100;
        // Restarted 40 s into the prewake: daylight still lands on time.
        config.target_time = start + Duration::seconds(60);
        config.light_end_behavior = EndBehavior::Leave;
        let (mut session, effects) = started(config, start);
        assert!(effects.contains(&SessionEffect::LightDawn {
            duration_ms: 60_000
        }));

        let effects = session
            .step(
                SessionEvent::Dismiss {
                    source: DismissSource::Manual,
                },
                start,
            )
            .unwrap();
        assert!(!effects.contains(&SessionEffect::LightOff));
    }

    #[test]
    fn leaves_the_strip_alone_when_the_alarm_has_no_dawn() {
        let start = Utc::now();
        let mut config = test_config(start);
        config.light_enabled = false;
        let (mut session, mut effects) = started(config, start);
        effects.extend(
            session
                .step(
                    SessionEvent::Dismiss {
                        source: DismissSource::Manual,
                    },
                    start,
                )
                .unwrap(),
        );
        assert!(!effects
            .iter()
            .any(|e| matches!(e, SessionEffect::LightDawn { .. } | SessionEffect::LightOff)));
    }

    #[test]
    fn switches_from_the_gentle_sound_to_the_strong_sound_after_the_ramp() {
        let start = Utc::now();
        let (mut session, _) = started(test_config(start), start);
        assert_eq!(session.audio_phase, AudioPhase::Gentle);

        tick(&mut session, at(start, 10_001));
        assert_eq!(
            (session.audio_phase, session.current_gain),
            (AudioPhase::Gentle, 20)
        );

        let effects = tick(&mut session, at(start, 15_001));
        assert_eq!(
            (session.audio_phase, session.current_gain),
            (AudioPhase::Strong, 20)
        );
        assert_eq!(played(&effects), ["wake_up_call"]);
        assert!(effects.iter().any(|e| matches!(
            e,
            SessionEffect::PublishEvent { event, .. } if event == "gentle_wake_escalated"
        )));
    }

    #[test]
    fn reapplies_the_ceiling_after_the_gentle_ramp_already_rounded_up_to_it() {
        let start = Utc::now();
        let (mut session, _) = started(test_config(start), start);

        tick(&mut session, at(start, 9_500));
        assert_eq!(
            (session.audio_phase, session.current_gain),
            (AudioPhase::Gentle, 20)
        );
        tick(&mut session, at(start, 10_001));
        assert_eq!(
            (session.audio_phase, session.current_gain),
            (AudioPhase::Gentle, 20)
        );

        let effects = tick(&mut session, at(start, 15_001));
        assert_eq!(session.audio_phase, AudioPhase::Strong);
        assert!(effects.contains(&SessionEffect::AudioPlay {
            session_id: "sess-1".into(),
            sound_id: "wake_up_call".into(),
            gain: 20,
        }));
    }

    #[test]
    fn plays_the_strong_sound_at_its_own_configured_volume() {
        let start = Utc::now();
        let mut config = test_config(start);
        config.strong_gain = 60;
        let (mut session, _) = started(config.clone(), start);
        tick(&mut session, at(start, 10_001));
        assert_eq!(session.current_gain, 20);
        tick(&mut session, at(start, 15_001));
        assert_eq!(
            (session.audio_phase, session.current_gain),
            (AudioPhase::Strong, 60)
        );

        config.start_phase = AudioPhase::Strong;
        config.test_mode = true;
        config.target_time = start;
        let (session, _) = started(config, start);
        assert_eq!(
            (session.audio_phase, session.current_gain),
            (AudioPhase::Strong, 60)
        );
    }

    #[test]
    fn starts_a_direct_strong_phase_test_at_the_configured_ceiling() {
        let start = Utc::now();
        let mut config = test_config(start);
        config.start_phase = AudioPhase::Strong;
        config.test_mode = true;
        config.target_time = start;
        let (mut session, effects) = started(config, start);

        assert_eq!(
            (session.status, session.audio_phase, session.current_gain),
            (SessionStatus::Ringing, AudioPhase::Strong, 20)
        );
        assert_eq!(played(&effects), ["wake_up_call"]);
        // Already past the ramp: the dawn is daylight at once.
        assert!(effects.contains(&SessionEffect::LightDawn { duration_ms: 1 }));
        tick(&mut session, at(start, 1_000));
        assert_eq!(session.current_gain, 20);
    }

    #[test]
    fn confirms_only_continuous_confident_vacancy() {
        let start = Utc::now();
        let (mut session, _) = started(test_config(start), start);
        let observe = |session: &mut WakeSession, presence, ms| {
            session
                .step(
                    SessionEvent::Observation {
                        presence,
                        confidence: 0.95,
                    },
                    at(start, ms),
                )
                .unwrap();
        };

        observe(&mut session, Presence::Vacant, 0);
        assert_eq!(session.status, SessionStatus::ExitCandidate);
        observe(&mut session, Presence::Occupied, 50);
        assert_eq!(session.status, SessionStatus::Ringing);
        assert_eq!(session.exit_candidate_since, None);

        observe(&mut session, Presence::Vacant, 50);
        assert_eq!(session.status, SessionStatus::ExitCandidate);
        tick(&mut session, at(start, 151));
        assert_eq!(session.status, SessionStatus::Dismissed);
        assert_eq!(session.terminal_reason, Some(TerminalReason::BedExit));
    }

    #[test]
    fn unknown_observations_never_dismiss() {
        let start = Utc::now();
        let (mut session, _) = started(test_config(start), start);
        session
            .step(
                SessionEvent::Observation {
                    presence: Presence::Unknown,
                    confidence: 1.0,
                },
                start,
            )
            .unwrap();
        tick(&mut session, at(start, 1_000));
        assert_eq!(session.status, SessionStatus::Ringing);
    }

    #[test]
    fn vacancy_needs_the_bed_exit_policy() {
        let start = Utc::now();
        let mut config = test_config(start);
        config.dismiss_policy = DismissPolicy::Manual;
        let (mut session, _) = started(config, start);
        session
            .step(
                SessionEvent::Observation {
                    presence: Presence::Vacant,
                    confidence: 1.0,
                },
                start,
            )
            .unwrap();
        assert_eq!(session.status, SessionStatus::Ringing);
    }

    #[test]
    fn ignores_vacancy_until_the_startup_grace_period_has_elapsed() {
        let start = Utc::now();
        let mut config = test_config(start);
        config.timing.exit_grace_ms = 5_000;
        let (mut session, _) = started(config, start);
        let vacant = SessionEvent::Observation {
            presence: Presence::Vacant,
            confidence: 0.95,
        };

        session.step(vacant.clone(), start).unwrap();
        assert_eq!(session.status, SessionStatus::Ringing);
        session.step(vacant, at(start, 5_000)).unwrap();
        assert_eq!(session.status, SessionStatus::ExitCandidate);
    }

    #[test]
    fn enforces_snooze_limit_and_resumes_after_the_snooze() {
        let start = Utc::now();
        let (mut session, _) = started(test_config(start), start);

        session.step(SessionEvent::Snooze, start).unwrap();
        assert_eq!(
            (session.status, session.snooze_count),
            (SessionStatus::Snoozed, 1)
        );
        assert_eq!(session.step(SessionEvent::Snooze, start), Ok(vec![]));
        assert_eq!(session.snooze_count, 1);

        tick(&mut session, at(start, 59_999));
        assert_eq!(session.status, SessionStatus::Snoozed);
        tick(&mut session, at(start, 60_000));
        assert_eq!(
            (session.status, session.snooze_count),
            (SessionStatus::Ringing, 1)
        );
        assert_eq!(
            session.step(SessionEvent::Snooze, at(start, 60_000)),
            Err(SessionError::MaxSnoozesReached)
        );
        assert_eq!(SessionError::MaxSnoozesReached.code(), "snooze_limit");
    }

    #[test]
    fn snooze_follows_the_alarm_setting_and_reset_the_phase() {
        let start = Utc::now();
        let mut config = test_config(start);
        config.snooze_enabled = false;
        let (mut session, _) = started(config, start);
        assert_eq!(
            session.step(SessionEvent::Snooze, start),
            Err(SessionError::SnoozeDisabled)
        );

        // Strong test: snoozed back to gentle, then strong again on resume.
        let mut config = test_config(start);
        config.start_phase = AudioPhase::Strong;
        config.target_time = start;
        let (mut session, _) = started(config, start);
        let effects = session.step(SessionEvent::Snooze, start).unwrap();
        assert_eq!(
            (session.current_gain, session.audio_phase),
            (0, AudioPhase::Gentle)
        );
        assert!(effects.contains(&SessionEffect::LightOff));
        let effects = tick(&mut session, at(start, 60_000));
        assert_eq!(played(&effects), ["wake_up_call"]);
        assert_eq!(session.audio_phase, AudioPhase::Strong);
    }

    #[test]
    fn resuming_late_after_a_snooze_picks_up_the_ramp_of_the_occurrence() {
        let start = Utc::now();
        let (mut session, _) = started(test_config(start), start);
        tick(&mut session, at(start, 2_000));
        session
            .step(SessionEvent::Snooze, at(start, 2_000))
            .unwrap();

        // 62 s after the pre-wake start: past the ramp and the plateau.
        let effects = tick(&mut session, at(start, 62_000));
        assert_eq!(played(&effects), ["default"]);
        assert_eq!(session.current_gain, 10);
        let effects = tick(&mut session, at(start, 63_000));
        assert_eq!(played(&effects), ["wake_up_call"]);
        assert_eq!(session.audio_phase, AudioPhase::Strong);
    }

    #[test]
    fn manual_dismissal_is_idempotent() {
        let start = Utc::now();
        let (mut session, _) = started(test_config(start), start);
        let dismiss = SessionEvent::Dismiss {
            source: DismissSource::Manual,
        };
        session.step(dismiss.clone(), start).unwrap();
        assert_eq!(session.step(dismiss, start), Ok(vec![]));
        assert_eq!(session.status, SessionStatus::Dismissed);
    }

    #[test]
    fn smartphone_dismissal_follows_the_gate_captured_at_start() {
        let start = Utc::now();
        let (mut session, _) = started(test_config(start), start);
        for source in [DismissSource::Smartphone, DismissSource::Mcp] {
            assert_eq!(
                session.step(SessionEvent::Dismiss { source }, start),
                Err(SessionError::RemoteDismissDisabled)
            );
        }
        assert_eq!(session.status, SessionStatus::Ringing);
        session
            .step(
                SessionEvent::Dismiss {
                    source: DismissSource::RemoteButton,
                },
                start,
            )
            .unwrap();
        assert_eq!(session.terminal_reason, Some(TerminalReason::RemoteButton));

        let mut config = test_config(start);
        config.remote_dismiss_enabled = true;
        let (mut session, _) = started(config, start);
        session
            .step(
                SessionEvent::Dismiss {
                    source: DismissSource::Smartphone,
                },
                start,
            )
            .unwrap();
        assert_eq!(session.terminal_reason, Some(TerminalReason::Smartphone));
    }

    #[test]
    fn a_test_bypasses_the_smartphone_gate() {
        let start = Utc::now();
        let mut config = test_config(start);
        config.test_mode = true;
        let (mut session, _) = started(config, start);
        session
            .step(
                SessionEvent::Dismiss {
                    source: DismissSource::Smartphone,
                },
                start,
            )
            .unwrap();
        assert_eq!(session.status, SessionStatus::Dismissed);
    }

    #[test]
    fn records_one_terminal_timeout_after_the_maximum_audible_duration() {
        let start = Utc::now();
        let mut config = test_config(start);
        config.timing.max_session_ms = 1_000;
        let (mut session, _) = started(config, start);

        tick(&mut session, at(start, 1_001));
        assert_eq!(session.status, SessionStatus::TimedOut);
        assert_eq!(session.terminal_reason, Some(TerminalReason::TimedOut));
        assert_eq!(tick(&mut session, at(start, 2_000)), vec![]);
    }

    #[test]
    fn times_out_after_ninety_audible_minutes_excluding_snoozes() {
        let start = Utc::now();
        let mut config = test_config(start);
        config.max_snoozes = 3;
        config.snooze_duration_seconds = 480;
        config.timing = SessionTiming::default();
        let (mut session, _) = started(config, start);

        let mut now = start;
        let mut step_ms = |session: &mut WakeSession, ms: i64| {
            now += Duration::milliseconds(ms);
            tick(session, now);
            now
        };
        // 30 min ringing (the old 30 min safety timeout must not apply).
        for _ in 0..1_800 {
            step_ms(&mut session, 1_000);
        }
        assert_eq!(session.status, SessionStatus::Ringing);
        let snoozed_at = step_ms(&mut session, 0);
        session.step(SessionEvent::Snooze, snoozed_at).unwrap();
        for _ in 0..480 {
            step_ms(&mut session, 1_000);
        }
        assert_eq!(session.status, SessionStatus::Ringing);
        assert_eq!(session.audible_ms, 1_800_000);
        for _ in 0..3_599 {
            step_ms(&mut session, 1_000);
        }
        assert_eq!(session.status, SessionStatus::Ringing);
        step_ms(&mut session, 1_000);
        assert_eq!(session.status, SessionStatus::TimedOut);
        assert_eq!(session.audible_ms, MAX_SESSION_MS);
    }

    #[test]
    fn an_audio_failure_reaches_failed_safe_which_still_times_out_and_snoozes() {
        let start = Utc::now();
        let mut config = test_config(start);
        config.timing.max_session_ms = 10_000;
        let (mut session, _) = started(config, start);

        let effects = session
            .step(
                SessionEvent::AudioFailed {
                    reason: "no_device".into(),
                },
                start,
            )
            .unwrap();
        assert_eq!(session.status, SessionStatus::FailedSafe);
        assert_eq!(session.audio_error.as_deref(), Some("no_device"));
        assert_eq!(session.current_gain, 0);
        assert!(effects.contains(&SessionEffect::AudioStop {
            session_id: "sess-1".into()
        }));
        assert!(effects.iter().any(|e| matches!(
            e,
            SessionEffect::PublishEvent { event, .. } if event == "audio_failed"
        )));

        // No gain change while failed safe, but the time counts.
        assert_eq!(tick(&mut session, at(start, 5_000)), vec![]);
        assert_eq!(session.audible_ms, 5_000);

        // Snoozing from failed safe retries the sound on resume.
        session
            .step(SessionEvent::Snooze, at(start, 5_000))
            .unwrap();
        let effects = tick(&mut session, at(start, 65_000));
        assert_eq!(session.status, SessionStatus::Ringing);
        assert_eq!(session.audio_error, None);
        assert_eq!(played(&effects), ["default"]);

        session
            .step(
                SessionEvent::AudioFailed {
                    reason: "no_device".into(),
                },
                at(start, 65_000),
            )
            .unwrap();
        tick(&mut session, at(start, 70_000));
        assert_eq!(session.status, SessionStatus::TimedOut);
    }

    #[test]
    fn a_failed_strong_sound_keeps_the_gentle_phase() {
        let start = Utc::now();
        let (mut session, _) = started(test_config(start), start);
        tick(&mut session, at(start, 10_001));
        tick(&mut session, at(start, 15_001));
        assert_eq!(session.audio_phase, AudioPhase::Strong);

        let effects = session
            .step(
                SessionEvent::AudioFailed {
                    reason: "enoent".into(),
                },
                at(start, 15_001),
            )
            .unwrap();
        assert_eq!(effects, vec![SessionEffect::PersistSession]);
        assert_eq!(session.status, SessionStatus::FailedSafe);
        assert_eq!(session.audio_phase, AudioPhase::Gentle);
        assert_eq!(session.current_gain, 20);
        assert_eq!(
            session.audio_error.as_deref(),
            Some("strong_sound_failed: enoent")
        );
    }

    #[test]
    fn status_and_reason_names_are_the_elixir_atoms() {
        assert_eq!(
            serde_json::to_value(SessionStatus::ExitCandidate).unwrap(),
            json!("exit_candidate")
        );
        assert_eq!(SessionStatus::FailedSafe.as_str(), "failed_safe");
        assert_eq!(
            serde_json::to_value(TerminalReason::BedExit).unwrap(),
            json!("bed_exit")
        );
        assert_eq!(
            TerminalReason::from(DismissSource::RemoteButton).as_str(),
            "remote_button"
        );
        assert_eq!(AudioPhase::Strong.as_str(), "strong");
    }
}
